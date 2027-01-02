# How to debug sozu

Sozu provides logs and metrics allowing detection of most production issues.

## Gathering information

### Dumping the state through sozu command line

It is useful to gather information on the configuration state in a production system.
Here are some commands you can use to take a snapshot of the current state:

```bash
sozu -c /etc/config.toml status
sozu -c /etc/config.toml metrics get
sozu -c /etc/config.toml cluster list
sozu -c /etc/config.toml state save -f "sozu-state-$(date -Iseconds).txt"
```

### Logging

There are three configuration options related to logging:

* `log_level`: sets logging verbosity. `sozu logging <filter>` changes it while Sōzu runs; a filter takes
  64 KiB at most and holds no NUL character, since the workers get it in their environment
* `log_target`: where logs are sent. It can have the following formats:
  * `stdout`
  * `udp://127.0.0.1:9876`
  * `tcp://127.0.0.1:9876`
  * `unix:///var/sozu/logs`
  * `file:///var/logs/sozu.log`
* `access_logs_target`: if activated, sends the access logs to a separate destination

### How many syscalls a log record costs

Each target batches differently, which matters when access logs are enabled on a busy proxy — one
record is one `log_access` call, but not one syscall:

| target     | writes per record | why |
| ---------- | ----------------- | --- |
| `file://`  | **fewer than one** | wrapped in a `MultiLineWriter`, which fills a 4096-byte buffer and flushes only whole lines, so one `write(2)` carries every record that fits. Measured at 0.10 writes per record with ~360-byte records. |
| `stdout`   | one                | the record is rendered into a reused buffer and written at once, however long it is. |
| `unix://`, `udp://` | one        | same reused buffer, sent as a single datagram, which is also what keeps a datagram framed. |
| `tcp://`   | one                | same reused buffer, written with `write_all` because a stream may accept fewer bytes than offered. The wait has a limit, see below. |

#### When a `tcp://` collector is slow or away

Sōzu serves its clients before it logs. A record waits 200 ms at most for the collector to make some
room, once the buffers of the kernel are full: megabytes of records. Past that, or when the connection
is lost, Sōzu closes the connection and drops the records until the collector takes another one:

- it connects again at once, then every ten seconds, and never waits for the answer;
- each process says on its standard output that it drops records, then that it is connected again and
  how many it dropped. A dropped access log also counts in `unsent-access-logs`;
- the log of `log_target` comes back as the access logs do.

A target that names its host asks the resolver at each of these connections, and the worker waits for
that answer: give an IP address if the resolver may be slow. When Sōzu starts, it waits five seconds at
most for each address of the collector.

#### Lines and records stay whole

Every process of a Sōzu writes to the same file or the same standard output, and a client chooses how
long some values of a line are. A write to either one therefore never ends in the middle of a line,
or of a protobuf record: the line of another worker would come there, and the rest of the first one
would read as a line of its own. On a pipe, the kernel keeps this promise up to 4096 bytes
(`PIPE_BUF`): it can cut a longer line when the pipe is full.

A message takes one line on every target: a line break in a value that it quotes is written `\n`, as
two characters ([observability.md](observability.md#a-message-is-one-line)). Only a `trace!` can take
several lines.

`file://` trades durability for those syscalls: a record sits in the buffer until a later record
fills it. A worker drains that buffer on its way out, before it closes its channel to the main
process — the main process answers that channel closing with `SIGKILL` (`Server::close_worker`) —
so no record is lost when a worker stops through `sozu shutdown`, `sozu shutdown --hard` or
`sozu upgrade --worker`: measured over five runs of 27 records on each of the three, 6 records were
missing on every run before that drain existed and none after. `SIGTERM` takes the same path:
`systemctl stop` sends it to every process of the unit when the unit declares no `ExecStop=`, a
worker ignores it, and the main process turns it into a soft stop of the workers
(`CommandHub::handle_sigterm`), a second `SIGTERM` into a hard stop. Measured the same way, with
`SIGTERM` sent to the main process then to the worker, 6 to 8 records were missing on every run
before and none after. Records still buffered are lost only when a worker does not reach the end of
its event loop: a crash, or a `SIGKILL`, including the one systemd sends once `TimeoutStopSec`
expires. Use `unix://` or `udp://` when even those records matter: they send each record as it is
logged.

`log_level` follows [env_logger's level directives](https://docs.rs/env_logger/0.5.13/env_logger/):
a level, or filters such as `error,sozu_lib::protocol::mux=debug`. The longest module name that a
line matches decides, whatever the order of the filters. Two things differ from env_logger: a name
alone is not a filter (write `sozu_lib=trace`, not `sozu_lib`), and what follows a `/` is not read.
The modules of `sozu_lib` are now in the crates `sozu_proto` and `sozu_runtime_mio`: a filter may use
either name, and one on `sozu_lib` covers both crates.
Moreover, the `RUST_LOG` environment variable can be used to override the log level.

If sozu is built in release mode, the `DEBUG` and `TRACE` log levels are not compiled in,
unless you set the compilation features `logs-debug` and `logs-trace`.

### Metrics

Various metrics are generated while sozu is running. They can be accessed in two ways:

* through `sozu metrics get`, which will display metrics for the main process and workers. Counters are refreshed between each call
* by UDP, following the statsd protocol (optionally with support for InfluxDB's tags)

Here is how you can set up metrics with statsd in the configuration file:

```toml
[metrics]
address = "127.0.0.1:8125"
# use InfluxDB's statsd protocol flavor to add tags (default: false)
tagged_metrics = true
# metrics key prefix (default: sozu)
# prefix = "sozu"
```

## Graphs and metrics to follow

(assuming we set `sozu` as metric prefix)

### Tracking valid traffic

#### Access logs

Access logs have the following format:

```txt
2018-09-21T14:01:51Z 821136800672570 71013 WRK-00 INFO  450b071a-53b8-4fd7-b2f2-1213f03ef032 MyCluster      127.0.0.1:52323 -> 127.0.0.1:1027       241ms 855μs 560 33084   200 OK lolcatho.st:8080 GET /
```

From left to right:

* date in ISO8601 format, UTC timezone
* monotonic clock (in case some messages appear in the wrong order)
* PID
* worker name ("MAIN" for the main process)
* log level
* request id (UUID, generated randomly for each request, changes on the same connection if doing multiple requests in keep-alive)
* cluster id
* client's source IP and port
* backend server's destination IP and port
* response time (from first byte received from the client, to last byte sent to the client)
* service time (time spent by sozu handling the session)
* uploaded bytes
* downloaded bytes

#### HTTP status metrics

The following metrics count the responses by status, those that Sōzu answers itself included:

* `sozu.http.status.1xx`: counts requests with 100 to 199 status
* `sozu.http.status.2xx`: counts requests with 200 to 299 status
* `sozu.http.status.3xx`: counts requests with 300 to 399 status
* `sozu.http.status.4xx`: counts requests with 400 to 499 status
* `sozu.http.status.5xx`: counts requests with 500 to 599 status
* `sozu.http.status.<code>`: per-code counters for an eighteen-code short-list
  (`200/201/204`, `301/302/304`, `400/401/403/404/408/413/429`,
  `500/502/503/504/507`); see `doc/configure.md` for the full list. Codes
  outside the list contribute only to their bucket so the metric keyspace
  stays bounded.
* `sozu.http.requests`: incremented at each request (sum of above counters)

#### data transmitted

There are global `sozu.bytes_in` and `sozu.bytes_out` metrics counting the front traffic
for sozu.
These metrics can also have a backend ID and cluster ID. They then count the traffic
with the backend server: `bytes_in` is what Sōzu received from it, and `bytes_out` what
Sōzu sent to it. A download is thus in the global `sozu.bytes_out`, and in the `bytes_in`
of its backend.

#### Response time

`sozu.request_time` is the whole time of a request, and `sozu.service_time` the part that
Sōzu spent on it. With a cluster ID and a backend ID, `backend_connection_time`,
`backend_header_time` and `backend_response_time` tell how long the backend server took to
accept the connection, to send the headers of its response, and to end it. The backends of
a TCP listener have only the first one, and `sozu.request_time` with their cluster ID tells
how long their sessions lasted. They are described in
[`configure.md`](./configure.md#timing--latency).

#### Protocols

Client sessions can be at various state of their network protocols. As an example, a connection
could go from "Expect proxy protocol" (assuming there's a TCP proxy in front) to TLS handshake,
to HTTPS, to WSS (websockets over TLS).

You can track the following gauges indicating the current protocol usage:

* `sozu.protocol.proxy.expect`
* `sozu.protocol.proxy.send`
* `sozu.protocol.proxy.relay`
* `sozu.protocol.tcp`
* `sozu.protocol.tls.handshake`
* `sozu.protocol.http`
* `sozu.protocol.https`
* `sozu.protocol.ws`
* `sozu.protocol.wss`

### Tracking failed requests

Sozu has a way of answering to invalid traffic with minimal resource usage, sending predefined answers.
It does that for invalid traffic (not standard compliant) and routing issues (unknown host and/or path,
unresponsive backend server).

These counters tell why a request failed:

* `sozu.http.frontend_parse_errors`: sozu received some invalid traffic
* `sozu.http.400.errors`: cannot parse hostname
* `sozu.http.404.errors`: unknown hostname and/or path
* `sozu.http.413.errors`: the head of the request does not fit in `buffer_size`
* `sozu.http.503.errors`: could not connect to backend server, or no backend server available for the corresponding cluster

`sozu.http.errors` is not their sum. It counts the requests that got no complete answer, for instance because
an HTTP/2 stream was reset by the client or by sozu. A request that sozu answers itself is counted under the status
of the answer only, and a backend's own error response is not counted as an error at all: follow `sozu.http.status.5xx`
for these.

Going further, backend connections issues are tracked by the following metrics:

* `sozu.backend.connections.error`: could not connect to a backend server
* `sozu.backend.down`: the retry policy triggered and marked the backend server as down

The `sozu.http.503.errors` metric is incremented after a request sent back a 503 error. A request may try
`max_connection_attempts` backend connections, the first included (5 by default, overridable per cluster, see
`doc/configure.md`); a connection that is refused, times out on `connect_timeout` or reports a socket error is
retried on another backend, and once the budget is spent the request is answered 503 and
`sozu.backend.connect.retries_exhausted` is incremented. A TCP session closes its client connection instead.

On a TCP listener, a failed backend connection logs at `DEBUG` level:

```txt
2018-09-21T14:36:08Z 823194694977734 71501 WRK-00 DEBUG 839f592b-a194-4c3b-848b-8ef024129969    MyCluster    error connecting to backend, trying again
```

a connect that fails at once, for want of a route or of a service on the backend's `unix_path`, logs its reason
at `WARN` level (`Error connecting to backend, trying again: ...`), and an exhausted budget logs at `WARN` level:

```txt
2018-09-21T14:36:57Z 823243245414405 71524 WRK-00 WARN 7029d66e-57a8-406e-ae61-e4bf9ff7b6b8    MyCluster    Max connection attempt reached (5)
```

The HTTP and HTTPS listeners log nothing at that point; follow `sozu.backend.connect.retries_exhausted` and the
503 in the access log instead.

### Scalability

Sozu handles its resource usage finely, and puts hard limits on the number of requests
or memory usage.

To track connections, follow these gauges:

* `sozu.client.connections` for frontend connections
* `sozu.backend.connections` for backend connections
* `sozu.backend.pool.idle` for those of them that wait for a request and serve nobody
* `sozu.http.active_requests` for currently active connections (a keep alive connection that's waiting
for the next request is marked as not active)

With HTTP/1.1 and TCP clients, client connections should be higher than backend connections in use
(`sozu.backend.connections` minus `sozu.backend.pool.idle`), since a client that keeps its connection and asks for nothing
holds none. An HTTP/2 client can use several at once. Connections at rest outlive their clients, for `back_timeout` at
most, so the total can be higher than the number of clients behind a burst. Why connections at rest close is in `sozu.backend.pool.evicted.<reason>`: many `hung_up` say that the
backends close their connections earlier than `back_timeout`, and many `pressure` that the worker lacks descriptors
(`max_connections`).

These metrics are closely linked to resource usage, which is tracked by the following:

* `sozu.slab.entries`: number of slots used in the slab allocator. Typically, there's one slot per listener socket,
one for the connection to the main process, one for the metrics socket, then one per frontend connection and
one per backend connection. So the number of connections should always be close to (but lower than) the slab count.
A listener holds its slot for its whole lifetime — from `add-listener` to `remove-listener`, whether it is currently
activated or not — so a deactivated listener still counts for one, and `remove-listener` is what gives the slot back.
`sozu.slab.listener_entries` counts those listener slots. A UDP flow holds a slot too, until it ends
(`sozu.udp.active_flows`), and so does a backend connection at rest (`sozu.backend.pool.idle`). None of them is charged
to the accept gate nor to the room sized for connections, so subtract the three from `sozu.slab.entries` before comparing
it with the connections in use: a worker holding thousands of listeners and no connection is idle, not full.
* `sozu.buffer.in_use` (renamed from `sozu.buffer.number`): number of buffers used in the buffer pool. Inactive sessions and requests for which we send
a default answer (400, 404, 413, 503 HTTP errors) do not use buffers. Active HTTP sessions use one buffer (except
in pipelining mode), WebSocket sessions use two buffers. So the number of buffers should always be lower than the
slab count, and lower than the number of connections.
* `sozu.zombies`: sozu integrates a zombie session checker. If some session did not do anything for a while, there's
probably a bug in the event loop or the protocol implementations, so its internal state is logged. This counter
is incremented for each zombie session that gets deleted.

New connections are put into a queue, and wait until the session is created (if we have available resources),
or until a configurable timeout has elapsed. A `remove-listener` closes the connections its listener left in the
queue; no counter below records those. The following metrics observe the accept queue usage:

* `sozu.accept_queue.connections`: number of sockets in the accept queue
* `sozu.accept_queue.timeout`: incremented every time a socket stayed too long in the queue and is closed
* `sozu.accept_queue.wait_time`: every time a session is created, this metric records how long the socket had to wait in the accept queue

### TLS specific information

TLS version counter:

* `sozu.tls.version.SSLv2`
* `sozu.tls.version.SSLv3`
* `sozu.tls.version.TLSv1_0`
* `sozu.tls.version.TLSv1_1`
* `sozu.tls.version.TLSv1_2`
* `sozu.tls.version.TLSv1_3`
* `sozu.tls.version.Unknown`

Rustls specific, negotiated ciphersuite:

* `sozu.tls.cipher.TLS_ECDHE_ECDSA_WITH_CHACHA20_POLY1305_SHA256`
* `sozu.tls.cipher.TLS_ECDHE_RSA_WITH_CHACHA20_POLY1305_SHA256`
* `sozu.tls.cipher.TLS_ECDHE_RSA_WITH_AES_128_GCM_SHA256`
* `sozu.tls.cipher.TLS_ECDHE_RSA_WITH_AES_256_GCM_SHA384`
* `sozu.tls.cipher.TLS_ECDHE_ECDSA_WITH_AES_128_GCM_SHA256`
* `sozu.tls.cipher.TLS_ECDHE_ECDSA_WITH_AES_256_GCM_SHA384`
* `sozu.tls.cipher.TLS13_CHACHA20_POLY1305_SHA256`
* `sozu.tls.cipher.TLS13_AES_256_GCM_SHA384`
* `sozu.tls.cipher.TLS13_AES_128_GCM_SHA256`
* `sozu.tls.cipher.Unsupported`

## Classic error scenarios

### Routing issues

Normal traffic (`sozu.http.requests`) drops while 404 (`sozu.http.404.errors`) and
503 (`sozu.http.503.errors`), that means sozu's configuration is probably invalid.
Check the configuration state with;

```bash
sozu -c /etc/config.toml cluster list
```

And, for the complete configuration for a specific cluster id:

```bash
sozu -c /etc/config.toml cluster list --id <cluster_id>
```

### Backend server unavailable

`sozu.http.503.errors` increases, lots of `sozu.backend.connections.error` and a
`sozu.backend.down` record: a backend server is down.
Check the logs for `error connecting to backend, trying again` and `no more available backends for cluster <cluster_id>`
to find out which cluster is affected

### Zombies

if the `sozu.zombies` metric triggers, this means there's an event loop or protocol implementation
bug. The logs should contain the internal state of the sessions that were killed. Please copy those
logs and open an issue to sozu.

It usually comes with the `sozu.slab.entries` increasing while the number of connections or active requests stays
the same. The slab count will then drop when the zombie checker activates.

### Invalid session close

if the slab count and active requests stay the same but `sozu.client.connections` and/or `sozu.backend.connections`
are increasing, it means sessions are not properly closed by sozu, please open an issue for this.
(if the slab count stays constant, sockets should still be closed properly, though)

### accept queue filling up

if `sozu.accept_queue.connections` is increasing, that means the accept queue is filling up because sozu is under
heavy load (in a healthy load, this queue is almost always empty). `sozu.accept_queue.wait_time` should increase
as well. If `sozu.accept_queue.timeout` is higher than zero, sozu cannot accept sessions fast enough and
is rejecting traffic.

### Slow kernel clocksource

Sozu reads the monotonic clock (`Instant::now()`) throughout the request path, for timeouts,
response times and metrics. On Linux that read stays in user space, through the vDSO, only when the
kernel clocksource supports it: `tsc`, `kvm-clock`, `xen`, `hyperv_clocksource_tsc_page`,
`arch_sys_counter` or `riscv_clocksource` (the two paravirtual ones only when the host reports a
stable TSC). With any other one, such as `hpet` or `acpi_pm`, every read is a `clock_gettime`
syscall, and a profile of a loaded proxy then shows a large share of its CPU time in `read_hpet` or
its equivalent ([#500](https://github.com/sozu-proxy/sozu/issues/500)).

The main process checks the clocksource once at startup (`warn_on_slow_clocksource` in
`crates/bin/src/util.rs`) and logs a warning when it is not one of those. To check and change it:

```bash
cat /sys/devices/system/clocksource/clocksource0/current_clocksource
cat /sys/devices/system/clocksource/clocksource0/available_clocksource
# x86 shown; pick a fast source from available_clocksource (arch_sys_counter on arm64)
echo tsc | sudo tee /sys/devices/system/clocksource/clocksource0/current_clocksource
```

Make the choice persistent with the `clocksource=` kernel parameter. The kernel may have
switched away from `tsc` because it found it unstable: check `dmesg | grep -i clocksource` before
forcing it back.

## During development

In the config.toml file:

- if the bug only affects one of the protocols (HTTP, HTTPS or TCP), deactivate the other ones
- set `worker_count` to 1 to avoid duplicates in the log
- to debug panics:
  - start sozu with `RUST_BACKTRACE=1`
  - set `worker_automatic_restart` to false (so sozu can stop immediately)

### Tracking metrics

The [grad metrics tool](https://github.com/geal/grad) was developed to easily aggregate statsd
metric and display them.
