# Health Checks

Sōzu supports active health checks for backend servers. When configured on a
cluster, Sōzu periodically probes each backend and tracks whether it passes.
Backends that fail consecutive checks are marked as unhealthy and excluded from
load balancing. Once they pass again, they are marked healthy and traffic
resumes.

Two probe modes exist (`mode`):

- **`HTTP`** (the default): an HTTP `GET <uri>`, or `HEAD <uri>` when `method`
  is `HEAD`; the backend passes when the response status is accepted
  (`accepted_statuses`, or `expected_status` when that list is empty).
- **`TCP`**: a TCP connect; the backend passes when the TCP connection is
  established within `timeout`. Nothing is sent and the connection is closed as
  soon as it is established. `uri` is ignored; a non-zero `expected_status` or
  a non-empty `accepted_statuses` is refused, since a TCP probe judges no
  status, and so is a `method`, since it sends no request. Use it when the
  only question is whether the backend accepts connections — for example to
  take blackholed backends out of rotation on a platform where an
  application answering 3xx, 401, 404 or even 500 on a fixed path is still
  serving.

With `tls = true`, either probe runs inside TLS: `HTTP` becomes an HTTPS request, and
`TCP` also needs the TLS handshake to complete. The certificate of the backend is
verified; see [Probes inside TLS](#probes-inside-tls).

Both modes dial each backend's address, unless `port` is set: the probe then
connects to the backend's IP address on that port, for a backend whose health
endpoint or companion listener lives beside its data port. `port` is refused in a
cluster with a backend carrying `unix_path`, in either order and on every ingress (file,
CLI, command socket, worker): a UNIX socket has no IP address, so the probe endpoint
would be ambiguous. Without `port`, a `unix_path` backend is probed through its socket.

> **Before enabling `TCP` mode or `accepted_statuses`, upgrade the main process
> and every worker, and use the new `sozu` CLI.** Both are new protocol fields
> (`HealthCheckConfig` fields 7 and 8) that an older Sōzu ignores, so it
> silently runs the default probe instead — `GET <uri>` (`/` when the TOML or
> CLI left `uri` unset) accepting only 2xx — and marks down every backend that
> answers 3xx, 404 or 500. That happens with an older worker still running
> while `sozu upgrade` replaces the workers; with an older `sozu` CLI that
> patches a cluster by read-modify-write (`QueryClusterById` → `AddCluster`, as
> `sozu cluster h2 enable|disable` does), which re-sends the health check
> without the two fields and so switches it back to that default on every
> worker; and with an older binary loading a saved state written by a newer
> one. Downgrading while a cluster uses either field is not supported.

> **Before setting `port`, upgrade the main process and every worker to 2.3.2,
> and use the new `sozu` CLI.** `port` is `HealthCheckConfig` field 9, an
> additive field on the existing `AddCluster` and `SetHealthCheck` messages, so
> it is **not** fail-closed: an older worker decodes the message, ignores the
> unknown field and probes the backend's data port instead — and in `TCP` mode
> passes every backend that accepts connections there, whatever the probe port
> would have answered. An older worker refuses only what has a request verb of
> its own that it does not know, such as `unix_path`, header routing,
> `silent_close`, a frontend `answer_status` or a `priority`.

> **Before setting `method`, upgrade the main process and every worker, and use
> the new `sozu` CLI.** `method` is `HealthCheckConfig` field 12, which an older
> Sōzu ignores: it sends a `GET`. A backend that answers `GET` and `HEAD` with
> different statuses can then be marked down, or kept up, by mistake. An older
> `sozu` CLI that patches a cluster (`sozu cluster h2 enable|disable`) drops the
> field, and so does an older binary that loads the saved state. An older binary
> refuses a configuration file that has the key: remove `method` from the file
> before a downgrade.

> **Before setting `tls = true`, upgrade the main process and every worker, and
> use the new `sozu` CLI.** The probes inside TLS are two new modes, `HTTPS` and
> `TLS`, which an older main process or worker refuses in an order. A refused
> order changes nothing: the health check that was there stays. An older binary
> that loads a saved state with such a check refuses the cluster that has it, and
> refuses a configuration file that has one of the keys. Remove the check, or set
> it again without TLS, before a downgrade.

> **Custom request headers** (`headers`, 2.3.2) carry credentials and follow
> their own rules: values come from files or standard input, never from the
> configuration, and they stay in memory. Read
> [Custom request headers](#custom-request-headers) before using them.

## How it works

Health checks run inside the main mio event loop using non-blocking TCP
connections. There is no separate thread or process — checks are interleaved
with normal request processing.

For each cluster with a health check configured, Sōzu performs the following on
every check cycle:

1. Opens a non-blocking TCP connection to each backend in the cluster: to its
   address, or to its IP address on `port` when that is set. In `TCP`
   mode the check ends here: it passes once the connection is established
   (the socket becomes writable with no pending error) and fails on a
   connection error or when `timeout` elapses first. With `tls = true`, it goes
   on to the TLS handshake, which verifies the backend; in `TCP` mode the check
   ends there
2. Sends a probe whose wire format follows the cluster's `http2` flag: HTTP/1.1
   (`<method> <uri> HTTP/1.1` with `Connection: close`) when `cluster.http2 = false`
   (the default), or HTTP/2 prior-knowledge (connection preface + empty
   SETTINGS + HEADERS frame on stream 1 carrying `<method> <uri>`) when
   `cluster.http2 = true`. The method is `GET` unless `method` says `HEAD`.
   Its `Host` (h2c `:authority`) is the `ip:port` dialed, so it names the
   probe port when `port` is set; inside TLS it is `sni`, when that is set. The custom
   [request headers](#custom-request-headers) of the health check, if any, follow
   in their declared order
3. Reads the response: HTTP/1.1 status line for the default path, or HTTP/2
   frames until a HEADERS frame on stream 1 yields `:status` for h2c
4. Compares the HTTP status code against the accepted statuses
5. Updates the backend's health state based on success or failure

A probe is bound to the backend it was launched for, identified by its backend
id and address: two backends of a cluster may share an address under distinct
ids, and each probe updates only its own. When `RemoveBackend` removes a
backend while one of its probes is in flight, the probe's result is discarded
on completion, even if a backend with the same id and address was added in the
meantime: the re-added backend is a new one, starts healthy, and is probed on
the next check cycle without waiting for the old probe to end.

### Health state machine

Each backend maintains a `HealthState` with counters for consecutive successes
and failures:

- **Healthy → Unhealthy**: After `unhealthy_threshold` consecutive failed
  checks, the backend is marked DOWN. Sōzu logs a warning that gives the reason
  of the last failure (`connection failed`, `timeout during the TLS handshake`,
  `certificate not trusted`, `response not accepted`…), increments the
  `health_check.down` metric, and emits a `HealthCheckUnhealthy` event.
- **Unhealthy → Healthy**: After `healthy_threshold` consecutive successful
  checks, the backend is marked UP. Sōzu logs an info message, increments the
  `health_check.up` metric, and emits a `HealthCheckHealthy` event.

In `HTTP` mode, a check is considered successful when the response status code
is accepted:

- when `accepted_statuses` is set, the status must fall in one of its entries;
- otherwise, if `expected_status` is `0` (the default), any 2xx status code
  (200–299) is accepted, and any other value accepts exactly that status.

The status judged is the final one: interim `1xx` responses (`100 Continue`,
`103 Early Hints`, RFC 9110 §15.2) are skipped, on HTTP/1.1 and h2c alike, so
accepting `1xx` or `any` never lets an interim response stand in for a final
500. `101 Switching Protocols` is final. The probe reads everything the backend
has already sent on each readiness event (the socket is edge-triggered, so
bytes left unread would raise no further event) and buffers at most 4096 bytes
of response before reaching its verdict, interim responses included: a backend
that sends, say, a `103 Early Hints` with more than about 4 KB of headers
before its final status fails the probe. A final status that ends within these
4096 bytes is judged, however the response is cut into packets.

The body is never judged. A backend answers a `HEAD` without one, and may still
announce its length in `Content-Length` (RFC 9110 §9.3.2): the probe does not
wait for it.

Setting both a non-zero `expected_status` and `accepted_statuses` is refused
when the configuration is loaded or sent, so one never silently overrides the
other.

A check fails when:

- The TCP connection cannot be established
- The check times out (`TCP` mode: the connection is not established within
  `timeout` seconds; `HTTP` mode: no response within `timeout` seconds)
- With `tls = true`: the TLS handshake fails, or the certificate of the backend is
  not valid for the authorities, the name or the address of the check. `timeout`
  covers the connection, the handshake and the response together
- `HTTP` mode only: the response status code is not accepted
- `HTTP` mode only: the status line of an HTTP/1.1 response is not valid UTF-8,
  because its reason phrase is in Latin-1 for instance. The proxy refuses such a
  response as well, and answers `502`. Built with the `tolerant-http1-parser`
  feature, Sōzu accepts it in both cases

In every mode, Sōzu reads the connection once more before it judges a check that is
out of time: when the worker itself was held up, on a machine short of CPU for
instance, an answer that already waits there counts, even if it came after `timeout`:
Sōzu cannot tell when it arrived. It asks for nothing then: a check whose request had
not left fails.

### Effect on load balancing

Unhealthy backends are skipped during backend selection. They remain registered
in the cluster — Sōzu continues to health-check them, and they are automatically
reintroduced into the pool once they recover.

## Passive failure detection

Active probes ask a backend whether it is up; passive detection reads the
traffic Sōzu sends it. Every HTTP, HTTPS and TCP cluster has it, health check
or not, and three cluster keys tune it
([#1985](https://github.com/sozu-proxy/sozu/issues/1985)):

| Key           | Values                              | Default     |
| ------------- | ----------------------------------- | ----------- |
| `error_limit` | `1`-`1000`                          | `6`         |
| `on_error`    | `"backoff"`, `"mark_down"`          | `"backoff"` |
| `observe`     | `"connect"`, `"layer4"`, `"layer7"` | `"connect"` |

Without them a cluster behaves exactly as every release before them: six
failed connections take a backend down, it gets trial traffic each time its
back-off window ends, and one successful connection brings it back. UDP flows
feed none of this.

### What counts: `observe`

- **`connect`**: failed connections only — refused, timed out on
  `connect_timeout`, or reporting a socket error. An established connection
  resets the count.
- **`layer4`**: failed connections, plus failures of an established backend
  connection: a reset or socket error, and on an HTTP cluster a backend
  connection that dies while a request on it still waits for its response,
  or the rest of it. On an HTTP cluster a response read to its last byte
  resets the count; on a TCP cluster a connection that delivered data and
  closed without error does. Sōzu judges the connection of a TCP session
  once, when the session ends.
- **`layer7`**: everything `layer4` counts, plus every 5xx response the backend
  sends, from an HTTP/1.1 or an HTTP/2 backend. Any final response below 500,
  4xx included, resets the count: the backend answered. A 5xx Sōzu answers
  itself — a 502 for a backend it could not reach or could not parse, a 503,
  a 504 on `back_timeout` — is never counted as one, and an interim 1xx is
  skipped.

The count is of **consecutive** failures: a success at the observed level
starts it again, and under `layer4` and `layer7` a connection that merely
opened is not such a success. A failure observed on an established connection
opens no back-off window of its own — only the one that reaches `error_limit`
does — so a single bad response never takes a backend out of rotation and a
run of them does. A failed connection opens a window each time, as before.

Not counted today: a backend that times out (`back_timeout`, answered 504), a
backend response Sōzu cannot parse (502), an HTTP/2 backend resetting one
stream with `RST_STREAM`, and, on a TCP cluster, a reset by a backend behind a
Unix socket when Sōzu meets it in a read or a write before the kernel reports
it. A request replayed after a pooled keep-alive
connection turned out stale (see "Stale-upstream retry" in
[configure.md](./configure.md)) may count one `layer4` failure against the
stale backend.

`layer7` is refused on a `protocol = "tcp"` cluster in the configuration file,
since the TCP proxy reads no HTTP response. A cluster sent over the command
socket carries no protocol, so nothing refuses it there: its TCP connections
are then observed as under `layer4`.

### What happens at the limit: `on_error`

- **`backoff`**: the backend is reported down (`backend.down`, a `BackendDown`
  event, `backend.available = 0`) and leaves selection for a back-off window
  drawn at random from `1` to `2^n - 1` seconds, `n` counting the failures
  before the last, capped at 6 so that no window passes 63 s whatever the
  limit. When it ends, the backend gets trial traffic: a success at the
  observed level brings it back (`backend.up`, a `BackendUp` event), another
  failure opens the next window.
- **`mark_down`**: the backend is reported down and **marked**: it leaves
  selection with no trial traffic, and no success on the data path lifts the
  mark. Only the cluster's active health check does, once it has passed
  `healthy_threshold` times in a row **after** the mark — probes that passed
  while the backend was failing requests prove nothing, so the mark restarts
  the streak, as HAProxy's `on-error mark-down` does. Lifting the mark restarts
  the failure count and publishes `backend.up` and a `BackendUp` event. A
  failing probe restarts the streak; a marked backend the probes have also
  marked DOWN comes back with the streak that marks it UP.

  `mark_down` therefore requires a `health_check` on the cluster: the
  configuration loader, the main process and every worker refuse it without
  one, and `sozu cluster health-check remove` is refused on a `mark_down`
  cluster — switch `on_error` back to `backoff` first. The CLI refuses
  `sozu cluster add --on-error mark_down`, because that command sends no
  health check and an `AddCluster` without one removes the cluster's: set
  `mark_down` in the configuration file, beside the `health_check`. Should a
  health check go away anyway, its backends' marks are released with it.

**Fail-open.** A marked backend is still a fail-open candidate: when no
backend of the cluster can take a request, the fail-open regime (see
[Design considerations](#design-considerations)) routes to the `Normal`
backends whose retry policy allows a try, marked ones included, rather than
answer 503. A cluster with `fail_open = false`
([#1986](https://github.com/sozu-proxy/sozu/issues/1986)) refuses in that
regime instead, marked backends with the rest.

**Changing the settings.** An `AddCluster` — a configuration reload or a
command — applies to the backends the cluster already has, keeping the
failures they counted: a lowered `error_limit` can take a backend down at
once, a raised one bring it back, a switch to `mark_down` marks a backend
already down, and a switch to `backoff` releases a mark, the backend staying
down under trial traffic. A new `observe` reaches the HTTP backend connections
opened after it; one already open keeps the mode it was opened under.

```toml
[clusters.my-cluster]
protocol = "http"
error_limit = 3
on_error = "mark_down"
observe = "layer7"
frontends = [
    { address = "0.0.0.0:8080", hostname = "example.com" }
]
backends = [
    { address = "127.0.0.1:3000" },
    { address = "127.0.0.1:3001" },
]

[clusters.my-cluster.health_check]
uri = "/health"
healthy_threshold = 2
```

| Metric                           | Type    | Description |
| -------------------------------- | ------- | ----------- |
| `backend.passive.errors.connect` | counter | Failed connections counted toward `error_limit` (one inside an open window is not). |
| `backend.passive.errors.layer4`  | counter | Layer-4 failures counted (`observe = layer4` or `layer7`). |
| `backend.passive.errors.layer7`  | counter | Backend 5xx responses counted (`observe = layer7`). |
| `backend.passive.marked_down`    | counter | Backends `mark_down` took out of selection. |

All four carry the cluster and backend labels, beside the `backend.down`,
`backend.up` and `backend.available` signals the transitions publish; see
[configure.md](./configure.md). The three keys are `Cluster` fields 26-28,
which an older worker ignores: upgrade the main process, every worker and the
`sozu` CLI before setting them.

## Configuration

### Configuration file (TOML)

Add a `health_check` section to any cluster definition:

```toml
[clusters.my-cluster]
protocol = "http"
frontends = [
    { address = "0.0.0.0:8080", hostname = "example.com" }
]
backends = [
    { address = "127.0.0.1:3000" },
    { address = "127.0.0.1:3001" },
]

[clusters.my-cluster.health_check]
uri = "/health"
interval = 10
timeout = 5
healthy_threshold = 3
unhealthy_threshold = 3
expected_status = 0
```

A TCP connect probe needs no `uri`:

```toml
[clusters.my-cluster.health_check]
mode = "TCP"
interval = 10
timeout = 5
```

An HTTP probe on a dedicated endpoint that counts every non-5xx answer as
healthy:

```toml
[clusters.my-cluster.health_check]
uri = "/livez"
accepted_statuses = ["200-499"]
```

A probe on a port other than the backends' data port, here an HTTP health
endpoint on port 9090 of each backend:

```toml
[clusters.my-cluster.health_check]
uri = "/health"
port = 9090
```

A `HEAD` probe, for a health endpoint whose `GET` has a large body:

```toml
[clusters.my-cluster.health_check]
uri = "/status"
method = "HEAD"
```

An HTTPS probe, whose certificate must be valid for `app.internal`:

```toml
[clusters.my-cluster.health_check]
uri = "/health"
tls = true
sni = "app.internal"
ca_file = "/etc/sozu/backends-ca.pem"
```

A probe that sends an `Authorization` header whose value is read from a file
(see [Custom request headers](#custom-request-headers)):

```toml
[clusters.my-cluster.health_check]
uri = "/health"

[[clusters.my-cluster.health_check.headers]]
name = "Authorization"
value_file = "/run/secrets/sozu-probe-authorization"
```

### Configuration parameters

| Parameter             | Type     | Default  | Description                                                                                                     |
| --------------------- | -------- | -------- | --------------------------------------------------------------------------------------------------------------- |
| `mode`                | string   | `"HTTP"` | `"HTTP"` probes `uri` and judges the status; `"TCP"` only checks that the TCP connection is established.        |
| `uri`                 | string   | `"/"`    | `HTTP` mode: the path to request (e.g. `/livez`, `/healthz`, `/readyz`). Must start with `/`. Ignored in `TCP`. |
| `method`              | string   | `"GET"`  | `HTTP` mode: the method of the request, `"GET"` or `"HEAD"`. Refused in `TCP` mode, even as `"GET"`. |
| `interval`            | u32      | `10`     | Seconds between check cycles for this cluster. Sōzu adds a fixed offset to it, less than a fifth of the interval and different for each cluster, so that clusters are not all probed at once. |
| `timeout`             | u32      | `5`      | Seconds to wait for the connection (`TCP`) or the response (`HTTP`) before marking the check as failed.         |
| `healthy_threshold`   | u32      | `3`      | Consecutive successes required to transition from unhealthy to healthy.                                         |
| `unhealthy_threshold` | u32      | `3`      | Consecutive failures required to transition from healthy to unhealthy.                                          |
| `expected_status`     | u32      | `0`      | `HTTP` mode, when `accepted_statuses` is empty: `0` accepts any 2xx, any other value exactly that status. Must stay `0` in `TCP` mode. |
| `accepted_statuses`   | [string] | `[]`     | `HTTP` mode: the accepted statuses (see below). Exclusive with a non-zero `expected_status`; refused in `TCP` mode. |
| `port`                | u32      | —        | Port the probe dials on the backend's IP address, in `1-65535`, in both modes. Unset = the backend's data port. Refused with a `unix_path` backend in the cluster. |
| `tls`                 | bool     | `false`  | Probe inside TLS: an HTTPS request in `HTTP` mode, a TLS handshake in `TCP` mode (see [Probes inside TLS](#probes-inside-tls)). The four keys below are refused without it. |
| `sni`                 | string   | —        | The DNS name the certificate must be valid for, also sent as SNI and as `Host` (`:authority`). Not an IP address, and no wildcard. Unset = the certificate must be valid for the IP address of each backend. |
| `ca_file`             | string   | —        | PEM file of the certificate authorities to trust in place of the ones of the system, at most 64 KiB. Refused with `verify = "none"`. Unset = [the roots of the system](#the-roots-of-the-system). |
| `verify`              | string   | `"required"` | `"required"` or `"none"`, which accepts any certificate and is refused with `headers`. |
| `alpn`                | string   | —        | `HTTP` mode: `"http/1.1"` or `"h2"`, the HTTP version of the probe. Unset = the one that the `http2` flag of the cluster gives. |
| `headers`             | [table]  | `[]`     | `HTTP` mode: extra request headers, each `{ name, value_file }`, sent in order (see [Custom request headers](#custom-request-headers)). Refused in `TCP` mode. |

Each `accepted_statuses` entry is one of:

| Entry       | Accepts                                                       |
| ----------- | ------------------------------------------------------------- |
| `"404"`     | exactly that status                                           |
| `"200-399"` | the inclusive range                                           |
| `"2xx"`     | the class, `1xx` to `5xx`                                     |
| `"any"`     | every valid status, `100-599`: any well-formed HTTP response  |

Every bound must lie in `100-599` (RFC 9110 §15). In the protocol
(`HealthCheckConfig`), `mode` is field 7 (`HealthCheckMode`) and
`accepted_statuses` field 8, a list of inclusive `HttpStatusRange { start, end }`;
`port` is the optional field 9, absent when unset;
`uri` stays a required field on the wire and may be empty in `TCP` mode. A
message without field 7 decodes as `HTTP`, so configurations written before
the modes existed keep their meaning. `headers` is field 10, a list of
`HealthCheckHeader { name, fingerprint }`: names and fingerprints only, never a
value. `method` is the optional field 12 (`HealthCheckMethod`), absent when
unset, which means `GET`; a number that names no method is refused. `tls` is not a
field of its own: `mode` is then `HTTPS` or `TLS`, `tls` (field 11,
`BackendTlsConfig`) holds the name, the kind of verification and the certificates of
the authorities, and `alpn` is the optional field 13.

In TOML, `mode` is written in upper case, `"HTTP"` or `"TCP"`, and the
spelling is case-sensitive like every other protocol enum key (`shard_mode`,
`udp.health.mode`). The CLI takes `--mode http|tcp`. `method` is `"GET"` or
`"HEAD"` in TOML, and `--method GET|HEAD` on the command line, in upper case in
both, as HTTP writes it. A UDP cluster can use
`[clusters.<id>.health_check]` to probe a companion HTTP endpoint over TCP.
For the example and the effect on UDP flows, see
[UDP clusters](./configure.md#udp-clusters). The `[clusters.<id>.udp.health]`
block takes `"TCP_PROBE"`, `"UDP_PROBE"` or `"HEALTH_OFF"` for its `mode`.

In `HTTP` mode the probe wire format follows the cluster's `http2` flag, unless
`alpn` says otherwise for a probe inside TLS. Setting
`[clusters.<id>] http2 = true` switches both the data-plane backend connection
and the health-check probe to HTTP/2 prior-knowledge in lockstep, so an h2c-only
backend is never probed with HTTP/1.1 (and vice versa).

### Probes inside TLS

`tls = true` runs the probe of either mode inside TLS 1.2 or 1.3, for a backend, or a
health endpoint on `port`, that accepts nothing else. It changes the health check
only: Sōzu still sends the traffic of an HTTP cluster to its backends in cleartext.

| `mode`   | The backend passes when |
| -------- | ----------------------- |
| `"HTTP"` | its certificate is verified, it agrees on the HTTP version, and the status of its response is accepted |
| `"TCP"`  | its certificate is verified and the handshake is over; no request is sent, and no protocol offered with ALPN |

**Which name is verified.** With `sni`, the certificate must be valid for that DNS
name. The probe sends it as SNI, and as `Host` with the port that it dials, unless that
is 443. Without `sni`, the certificate of each backend must have the IP address that
the probe dials among its subject alternative names, as an `iPAddress` entry: a
`dNSName` or a common name that spells the address does not count. No SNI is sent then,
and `Host` is `ip:port`. Sōzu logs a warning when it loads such a check, because few
certificates name an address. A `unix_path` backend has none, so a check that verifies
one needs an `sni`: the two are refused together, in either order.

**Whom to trust.** Without `ca_file`, the authorities that the system trusts (see
[below](#the-roots-of-the-system)). `ca_file` replaces them, it does not add to them. It
holds the certificates of the authorities, in PEM. Only
these are kept, without the comments around them, and a file that has another PEM block,
such as a private key, is refused. The intermediate certificates must come from the
backend. For a self-signed backend, give its own certificate, which must not be marked
as an authority: `openssl req -x509` marks it `CA:TRUE` by default, and the probe
refuses it. The file is read when the configuration is loaded or the command is run, and only its certificates go to the
workers, which never open it. Write an absolute path: a relative one starts from the
working directory of the process that reads it, not from the directory of the
configuration file. Every `sozu` command that loads the configuration file reads it too.
Run `sozu reload`, or `health-check set` again, after you replaced it.

> A systemd unit with `ProtectHome=yes` hides `/home`, `/root` and `/run/user` from
> Sōzu: put the `ca_file` of the configuration file elsewhere, such as in `/etc/sozu`.
> The `--ca-file` of the command line is read by the `sozu` command itself.

**`verify = "none"`** accepts any certificate, valid or not. Anyone who can answer in
place of the backend passes the probe, so Sōzu logs a warning, and refuses it beside
custom request headers.

**What leaves before the backend is verified.** The ClientHello, with the SNI. The
request, with its path and its headers, leaves once the certificate is verified and the
HTTP version agreed on, and only encrypted. Each probe makes a whole handshake: no
session is resumed, so that a certificate that expired or was replaced is seen by the
next probe.

**HTTP/2.** The probe offers one protocol with ALPN: `h2` when `alpn = "h2"`, or when
`alpn` is unset and the cluster has `http2 = true`, and `http/1.1` otherwise. A backend
that does not select `h2` when it is offered fails the probe. One that selects nothing
passes over HTTP/1.1.

**What such a probe does not tell:**

- **Client certificates.** A probe presents none. With TLS 1.3, a backend that requires
  one refuses the connection after the probe saw the end of the handshake: with
  `mode = "TCP"` it passes all the same. Use `mode = "HTTP"`, which fails, or a `port`
  that asks for no certificate.
- **PROXY protocol.** A probe never sends a PROXY header. A backend that waits for one
  in front of the ClientHello fails: probe a `port` that expects none.
- **Whether traffic stops.** When every backend of a cluster fails its checks, because of
  a wrong `ca_file` for instance, Sōzu still sends traffic to them unless the cluster has
  `fail_open = false` (see [Design considerations](#design-considerations)).

#### The roots of the system

A check without `ca_file` accepts a backend whose certificate comes from any public
authority. That suits a backend with a public certificate and an `sni`. For an internal
authority, a `ca_file` that holds it alone trusts fewer people. Sōzu logs a warning when
such a check has no `sni`, since any public authority can then vouch for the address, and
when a check that had a `ca_file` loses it.

Every worker reads the store of the platform once, before it serves, and shares it
between its health checks. On Linux, that is `/etc/ssl/certs`,
`/etc/pki/tls/certs` and `/etc/security/certificates`, each when it exists, and the
bundle file of the distribution.
Every certificate of the PEM files in these directories is trusted, whatever the name of
the file and even when the certificate is not marked as an authority: keep the
certificates of servers out of them. Two environment variables of the main process, which
the workers inherit, replace this store: `SSL_CERT_FILE`, a PEM file, and `SSL_CERT_DIR`,
a list of directories. Unlike OpenSSL, where each replaces only its own default, one of
them alone replaces both the file and the directories of the platform. A worker logs how many certificates it loaded and from where, and warns when
some of them cannot be read or used, without naming them.

- **After a root was added or removed**, run `sozu upgrade`, which replaces the main
  process and the workers, or restart Sōzu. `sozu reload` does not read the store again.
- **Without any root**, as in a container without the `ca-certificates` package, the main
  process refuses `sozu cluster health-check set`: install the package, then run
  `sozu upgrade` or restart Sōzu, or give a `--ca-file`. A configuration file, a saved
  state or another change of the cluster is
  accepted with a warning, so that the traffic is served. The workers send no probe for
  this check, log an error, count `health_check.tls_client_error`, and leave the health
  of the backends as it was. The image built by the [Dockerfile](../Dockerfile) has the
  package.

#### What a handshake costs

A handshake costs a worker a fraction of a millisecond (0.3 to 0.9 ms with an RSA
certificate of 2048 bits, measured on a busy machine by
`crates/lib/benches/health_check_turn.rs`), on the same thread as the traffic. A worker
begins 32 of them at most in a turn of its event loop, and the rest in the following
ones. Only the beginnings are limited: backends that answer at the same moment are all
verified in the same turn.

### Command line

Health checks can be managed at runtime using `sozu cluster health-check`:

#### Set or update a health check

```bash
sozu cluster health-check set \
    --id my-cluster \
    --uri /health \
    --interval 10 \
    --probe-timeout 5 \
    --healthy-threshold 3 \
    --unhealthy-threshold 3 \
    --expected-status 0

# TCP connect probe
sozu cluster health-check set --id my-cluster --mode tcp

# HTTP probe accepting every non-5xx answer
sozu cluster health-check set --id my-cluster --uri /livez --accepted-statuses 200-499

# TCP connect probe on port 9090 of each backend instead of its data port
sozu cluster health-check set --id my-cluster --mode tcp --port 9090

# HTTP probe sending HEAD instead of GET
sozu cluster health-check set --id my-cluster --uri /status --method HEAD

# HTTPS probe of a certificate valid for app.internal
sozu cluster health-check set --id my-cluster --uri /health \
    --tls --sni app.internal --ca-file /etc/sozu/backends-ca.pem

# TLS handshake alone, with a certificate valid for the IP address of each backend
sozu cluster health-check set --id my-cluster --mode tcp \
    --tls --ca-file /etc/sozu/backends-ca.pem

# HTTP probe sending an Authorization header whose value is read from a file
sozu cluster health-check set --id my-cluster --uri /health \
    --header-file Authorization=/run/secrets/sozu-probe-authorization
```

Creates or replaces the health check configuration for the given cluster. Only
`--id` is required — all other flags have sensible defaults (shown above).

Each probe snapshots its policy when it is launched. `SetHealthCheck` validates
and stores the replacement policy, then acknowledges the command without
cancelling or rewriting probes already in flight. Those probes keep their old
mode and request, timeout, accepted-status rule, and healthy/unhealthy thresholds
through completion; their result can still update the backend's health after the
new policy has been acknowledged. Only probes launched afterwards use the new
policy. The acknowledgement is therefore a draining policy boundary, not an
atomic cutover of work already in flight.

Updating a policy does not itself launch a probe or reset the last launch time.
The new interval controls when the next probe becomes eligible relative to that
existing launch time. Removing a health check has the stronger cancellation and
reset semantics described in [Remove a health check](#remove-a-health-check).
Removing a backend discards the result of its probes still in flight, as
described in [How it works](#how-it-works).

The probe timeout is `--probe-timeout`, in seconds. `--timeout` (`-t`) is the
global `sozu` command timeout, in milliseconds, on this subcommand as on every
other: `sozu cluster health-check set --timeout 5 …` waits 5 ms for the answer
and leaves the probe timeout at its default. Before `--probe-timeout` existed
the two flags collided and every `health-check set` invocation panicked.

| Flag                    | Required | Default | Description                                                                                |
| ----------------------- | -------- | ------- | ------------------------------------------------------------------------------------------ |
| `--id`, `-i`            | yes      | —       | Cluster ID to configure.                                                                   |
| `--mode`                | no       | `http`  | `http` or `tcp` (see [Configuration parameters](#configuration-parameters)).               |
| `--uri`, `-u`           | no       | `/`     | HTTP path to request (e.g. `/health`). Ignored in `tcp` mode.                              |
| `--method`              | no       | `GET`   | `GET` or `HEAD`, in upper case. Refused in `tcp` mode.                                     |
| `--interval`            | no       | `10`    | Seconds between check cycles.                                                              |
| `--probe-timeout`       | no       | `5`     | Seconds before a check is considered failed.                                               |
| `--healthy-threshold`   | no       | `3`     | Consecutive successes to mark a backend UP.                                                |
| `--unhealthy-threshold` | no       | `3`     | Consecutive failures to mark a backend DOWN.                                               |
| `--expected-status`     | no       | `0`     | Expected HTTP status code (`0` = any 2xx). Exclusive with `--accepted-statuses`.           |
| `--accepted-statuses`   | no       | —       | Comma-separated accepted statuses: codes, ranges, classes or `any` (e.g. `200-399,404`).   |
| `--port`                | no       | —       | Port the probe dials on the backend's IP address, `1-65535`. Unset = the data port. Refused with `unix_path`. |
| `--tls`                 | no       | —       | Probe inside TLS, in either mode. See [Probes inside TLS](#probes-inside-tls). The four flags below need it. |
| `--sni`                 | no       | —       | The DNS name the certificate must be valid for, also sent as SNI and `Host`. Unset = the IP address of each backend. |
| `--ca-file`             | no       | —       | PEM file of the certificate authorities to trust in place of the ones of the system, at most 64 KiB. Refused with `--verify none`. Unset = [the roots of the system](#the-roots-of-the-system). With `--header-file` it is read twice, so it cannot be a pipe. |
| `--verify`              | no       | `required` | `required`, or `none` to accept any certificate. |
| `--alpn`                | no       | —       | `http/1.1` or `h2`. Unset = as the backends of the cluster. Refused in `tcp` mode. |
| `--header-file`         | no       | —       | `NAME=PATH`: send the header `NAME` on every HTTP probe, its value read from the file `PATH` (`-` reads standard input, at most once). Repeatable, up to 32. See [Custom request headers](#custom-request-headers). |

#### List health check configurations

```bash
# List all configured health checks
sozu cluster health-check list

# Filter by cluster ID
sozu cluster health-check list --id my-cluster
```

Example output:

```
┌────────────┬───────┬──────┬────────┬─────────┬──────────┬─────────┬───────────────────┬─────────────────────┬───────────────────┬───────────────────────────────────────────────────┬────────────────────────────────────┐
│ cluster    │ mode  │ port │ method │ uri     │ interval │ timeout │ healthy threshold │ unhealthy threshold │ accepted statuses │ headers                                           │ tls                                │
├────────────┼───────┼──────┼────────┼─────────┼──────────┼─────────┼───────────────────┼─────────────────────┼───────────────────┼───────────────────────────────────────────────────┼────────────────────────────────────┤
│ api        │ http  │ data │ GET    │ /ready  │ 5s       │ 3s      │ 2                 │ 5                   │ 200               │ Authorization: sozu-hc-hmac-sha256:v1:3f9a…:c41e… │ -                                  │
│            │       │      │        │         │          │         │                   │                     │                   │ X-Probe-Token: sozu-hc-hmac-sha256:v1:3f9a…:08d7… │                                    │
│ apps       │ tcp   │ 9090 │ -      │ -       │ 10s      │ 5s      │ 3                 │ 3                   │ -                 │ -                                                 │ -                                  │
│ my-cluster │ http  │ data │ GET    │ /health │ 10s      │ 5s      │ 3                 │ 3                   │ 2xx               │ -                                                 │ -                                  │
│ web        │ https │ data │ HEAD   │ /livez  │ 10s      │ 5s      │ 3                 │ 3                   │ 200-399,404       │ -                                                 │ app.internal, 1 CA certificate(s)  │
└────────────┴───────┴──────┴────────┴─────────┴──────────┴─────────┴───────────────────┴─────────────────────┴───────────────────┴───────────────────────────────────────────────────┴────────────────────────────────────┘
```

The `port` column shows the probe `port`, or `data` when the probe dials each
backend's data port. The `method` column shows `-` in `tcp` mode, which sends no
request. The `accepted statuses` column uses the
`--accepted-statuses` syntax; a legacy `expected_status` shows as `2xx` (for
`0`) or as its code. The `headers` column lists, in sending order, each custom
header name with the fingerprint of its value, or `-` when there is none; a
header named without any fingerprint, for example by the configuration file
before its value was provided, shows as `<name>: (no fingerprint)`. It never
shows a value (see
[Custom request headers](#custom-request-headers)). The `mode` column shows `https` or
`tls` for a probe inside TLS, and the `tls` column what it verifies: the `sni`, or
`backend ip`, with the number of certificates of `ca_file`, `system roots`, or
`not verified`, followed by the `alpn` when it is set. The answer never holds these
certificates, not even in JSON.

When `--id` is provided, only the health check for that cluster is shown. When
omitted, all clusters with a health check are listed. Clusters without a health
check configured do not appear.

The output is also available as JSON when using
`sozu --json cluster health-check list`.

#### Remove a health check

```bash
sozu cluster health-check remove --id my-cluster
```

Stops health checking for the given cluster. All backends in the cluster are
reset to healthy and resume receiving traffic immediately, including those a
probe had marked DOWN; probes still in flight are dropped, so none can mark a
backend DOWN after the reset. The `backend.available` gauge of such a backend
returns to `1` with it, unless its retry policy still holds it down, and
`health_check.healthy_backends` counts all the backends again. Adding the
cluster again without a health check
(`sozu cluster add` on the existing id) has the same effect. The protected
header values held for the cluster are dropped with the health check. The
removal is refused on a cluster whose passive detection is
`on_error = mark_down`, which only a passing health check undoes (see
[Passive failure detection](#passive-failure-detection)).

A UDP cluster with an active `[clusters.<id>.udp.health]` block keeps the same
backend health state when its HTTP/TCP health check is removed. The
`udp.health` prober continues updating that state, so a backend marked DOWN
stays DOWN until `rise` successful probes mark it UP again. If `udp.health` is
absent or its `mode` is `HEALTH_OFF`, removing the HTTP/TCP check resets
backend health.

## Custom request headers

An `HTTP` health check can send extra request headers on every probe, typically
an `Authorization` header for a health endpoint that requires one. They apply to
the HTTP/1.1 probe and to the HTTP/2 probe alike, inside TLS or not. `TCP` mode sends
nothing, so a header is refused there, and so it is with `verify = "none"`: a value
only goes to a backend that proved who it is.

A header value is a credential. It is never written in the configuration, the
saved state, a query result or a log: the configuration names the header and
points at a file (`value_file`) or standard input, and Sōzu keeps the value in
memory only. What you can see of a header is its name and a keyed fingerprint of
its value.

### Declare the headers

In the configuration file, one `[[clusters.<id>.health_check.headers]]` table
per header, in the order they must be sent:

```toml
[clusters.my-cluster.health_check]
uri = "/health"

[[clusters.my-cluster.health_check.headers]]
name = "Authorization"
value_file = "/run/secrets/sozu-probe-authorization"

[[clusters.my-cluster.health_check.headers]]
name = "X-Probe-Token"
value_file = "/run/secrets/sozu-probe-token"
```

Each table takes exactly `name` and `value_file`; there is no inline `value`
key, and an unknown key is refused. The configuration stores the `value_file`
reference as written: parsing it validates the header names and performs no I/O
on the file, and the diagnostics for a bad table are static, so they never echo
a value or the content of a file. Write absolute paths: a relative
`value_file` starts from the directory of the configuration file, a relative
`ca_file` from the working directory. The file is opened only when the
protected activation reads the value, and then with the operating system's
ordinary behaviour (permissions, symbolic links). For `sozu cluster
health-check set --header-file`, that is after the CLI's support and validation
gates described below. For a `value_file` declared in the configuration, the
hardened main process may read it into protected memory before it forks or
launches the workers, and the activation then goes through the same
acknowledged exchange with them; the main process does not run the typed
capability query first.

On the command line, repeat `--header-file NAME=PATH`:

```bash
sozu cluster health-check set --id my-cluster --uri /health \
    --header-file Authorization=/run/secrets/sozu-probe-authorization \
    --header-file X-Probe-Token=/run/secrets/sozu-probe-token

# the value of one header from standard input: `-` as the path, at most once
generate-probe-credential | sozu cluster health-check set --id my-cluster \
    --header-file Authorization=-
```

`NAME=PATH` is split at the first `=`, so a path may contain one. `PATH=-`
reads standard input, which can be the source of one header only. Opening a
file follows the operating system's ordinary behaviour (permissions,
symbolic links): Sōzu adds no restriction on the file type, owner or mode, so
keep each file readable only by the account that runs the command.

### What is accepted

| Rule | Detail |
| ---- | ------ |
| Order | Headers are sent in declaration order: the order of the TOML tables, or of the `--header-file` flags. The order is kept in the state and in queries. |
| Count | At most 32 headers. |
| Names | A non-empty RFC 9110 token. Names are unique, compared case-insensitively. Refused: names that begin with `:` and `Host`, `Connection`, `Keep-Alive`, `Proxy-Connection`, `Transfer-Encoding`, `Content-Length`, `TE`, `Trailer`, `Upgrade`, `Expect`, which the probe owns or which change the framing. |
| Mode | `HTTP` only, with or without `tls`. Headers in a `TCP` health check are refused, and beside `verify = "none"`. |
| Values | Valid UTF-8, with no control byte (a horizontal tab inside the value is allowed), and no leading or trailing space or tab. |
| Line ending | The reader removes one final `LF` and the `CR` right before it, when present, as an editor or `echo` adds them. It trims nothing else, and a lone final `CR` is not a line ending. A value that then starts or ends with a space or a tab, or holds a control byte, is refused, not rewritten. |

Two size limits apply, and they are not interchangeable:

- **Header size, 8192 bytes.** Every header counts its name, its value and 4
  bytes (the `: ` and the line end of an HTTP/1.1 header line); the sum over all
  headers must not exceed 8192. A single value is read up to that same
  bound and refused beyond it.
- **HTTP/2 header block, 16384 bytes.** The h2c probe sends its request in one
  HEADERS frame, which is never split. The encoded block, made of the four
  pseudo-headers (counted with the longest possible `:authority`), the URI and
  the custom headers, must fit in 16384 bytes. It is checked whatever the
  cluster's `http2` flag, so a configuration that is valid for HTTP/1.1 cannot
  become invalid when `http2` is enabled later.

A request that breaks a rule is refused as a whole, with a static message that
never names a value. The CLI checks the names, their number and their order
before it connects, and checks the values once it has read them; the main
process and each worker check the whole request again.

### Capability check before any value is read

The typed capability query before any header file or standard-input I/O is a
guarantee of the CLI, not of the main process. `sozu cluster health-check set` with at
least one `--header-file` is a two-step operation implemented by the CLI:

1. It asks the main process whether protected health-check headers are
   supported by the main process and by every worker. This query carries no
   header and no cluster. The CLI waits for the positive answer for a fixed 5
   seconds, even when the global `--timeout` is `0`; progress messages and
   unrelated replies do not extend that deadline.
2. Only after a positive answer does it open the header files or read standard
   input, validate the values, and send them in one request.

A missing, malformed, negative or late answer means the CLI reads no header file,
reads no standard input and sends no value. This is what protects a rolling
upgrade: a main process or worker older than 2.3.2 cannot answer, so no
credential is ever sent to it. The `--ca-file`, which holds no secret, is read
before the query. Without `--header-file`, the command is the ordinary `set` described
above, with no capability query.

The main process then applies the change on every worker as an acknowledged
Prepare, Commit, Abort or Release exchange; a worker's acknowledgement gates
each step. When a worker refuses, fails or goes silent before every Commit is
acknowledged, the protected change is aborted, every worker is rolled back, and
the previous health check, with the configuration and state it came from, is
retained or restored. Several workers may refuse the same order: the first
refusal starts the abort, the others are asked to roll back like any other
worker, and only a worker whose rollback fails or goes silent is stopped.
When the cluster had no health check before the change,
the abort removes the one it installed as
[Remove a health check](#remove-a-health-check) does: every backend its probes
marked DOWN is reset to healthy and its probes still in flight are dropped, since
no prober would ever mark them UP again. When the previous health check is
restored, probes of the aborted one still in flight drain as for any change of
policy. Once every Commit is acknowledged, Release only makes the
workers forget the state the commit replaced: a Release that is refused or
times out is a retention or cleanup failure, reported as such, and it cannot roll
back a before-image that the workers already destroyed. A worker that is
replaced, or respawned automatically, receives the protected values and
acknowledges them before it is marked Running and before it sends any probe.
While a protected change is in flight, other changes to the same cluster's
health check are fenced off and refused. If rollback cannot be confirmed,
the cluster stays fenced until the main observes exit of every affected
worker. If the main has lost track of a worker, it requires a controlled
restart to clear that fence. This
transaction covers the protected health-check change only; it is not a global
transaction and it does not make Sōzu commands in general transactional.

Applications that talk to the command socket through `sozu-command-lib` instead
of the CLI must run the same capability query before they read or send a value:
the library types do not add that orchestration automatically (see
[crates/command/README.md](../crates/command/README.md#protected-health-check-headers)).

A plain `set` never carries a value. To change or renew protected headers, run
`set` again with the complete `--header-file` list.

A value is held for the backend it was given for. A change of the cluster or of its
health check keeps it, as long as the names, the fingerprints, `mode`, `tls`, `sni`,
`ca_file` and `verify` are the same: another interval, for instance. A change of any of
these, or a `uri` so long that the request no longer fits in one HTTP/2 frame, drops the
values from the main process and from the workers, and the check sends no probe until
they are given again. A value given for an HTTPS probe is so never sent in cleartext, nor
to a backend that an authority outside `ca_file` vouches for. Without `ca_file`, the value
goes to any backend that one of [the roots of the system](#the-roots-of-the-system)
vouches for, for the `sni` or the address that the check verifies.

### What is stored, shown and logged

| Where | What it holds |
| ----- | ------------- |
| Configuration file | The ordered header name and `value_file` reference: the source of a value, never a literal value. |
| Orders sent to the workers | The header names and fingerprints. The `value_file` references never reach a worker; the values reach it only in the protected change described above. |
| Saved state, `sozu cluster health-check list`, other queries | The ordered header names and, for each, the fingerprint `sozu-hc-hmac-sha256:v1:<epoch>:<tag>`: the full HMAC-SHA256 of the header name and value under a key that only the main process holds, and the epoch (key identifier) it was made under. Never a value, never a source path. |
| Logs, `Debug` output, error messages | Static text. A diagnostic can name a header, never a value or what a file contained. |
| Memory of the main process, of the workers and of the CLI while it reads | The value, in carriers and buffers that refuse to be serialized or printed and that Sōzu zeroes when it releases them. |
| The wire | The value, on the probe request itself: in clear, unless the probe runs inside TLS. |

The fingerprint lets you check that two health checks hold the same value, or
that a value changed, without revealing it. Zeroing covers the buffers Sōzu owns;
it cannot reach copies the allocator, the kernel, a socket buffer or swap may
have made. In transit, a value crosses the command socket and the main-to-worker
channels as part of a command message: restrict them with `command_socket_mode`
and `command_allowed_uids`.

Every `sozu` process (main, workers and CLI) sets `RLIMIT_CORE` to 0, soft and
hard, and on Linux marks itself non-dumpable, before it reads any header value,
so a crash leaves no core dump and a same-user `ptrace` or `/proc/<pid>/mem`
access is refused without `CAP_SYS_PTRACE`. These are per-process hardenings,
not host-wide isolation: root, swap and the hypervisor stay outside what Sōzu
can promise.

**The probe is not encrypted by default.** Protecting the control plane and the
state does not protect the request that carries the header: without `tls = true`,
the health check speaks plain HTTP/1.1 or h2c to the backend. Use
[TLS](#probes-inside-tls), or keep the probe on a private or otherwise protected
network path to the backend. In both cases, use a dedicated, least-privilege
credential that is valid for the health endpoint only.

### After a cold restart

The values are not saved, and a cold `SaveState` never restores clear values. A
cold start of the main process generates a fresh key and a fresh epoch kept in
memory only, so no fingerprint made before the restart can be verified by the
new process; the saved state holds names and fingerprints, never a value.

A saved state is authoritative for startup, for a reload and for `LoadState`,
including `RemoveCluster`. For every cluster it adds, removes or rewrites the
health check of, the same-name `value_file` intent of the configuration is
dropped: a foreign or stale epoch cannot activate a value by carrying the same
cluster name, and a configuration entry for the same name cannot resurrect a
health check that the saved state removed.

When the new TOML supplies `value_file` headers for an existing protected
cluster, the generic `AddCluster` of the reload temporarily carries the existing
complete health check A; only the acknowledged protected transaction publishes
the new health check B. An authoritative reload whose health check has no
headers or `value_file` is not that transition: it removes the old protected
headers and aligns the in-memory journal with the resulting main and worker
state. An explicit `RemoveHealthCheck` or `RemoveCluster` keeps its removal
semantics. This is not a global transaction.

When a saved state is restored and is authoritative for a health check, its
header names and order are kept. If it carries fingerprints of a foreign epoch,
a name alone never activates a value. While the exact ordered metadata lacks its
values, the health check sends no probe, and the complete ordered header list
must match the restored metadata, name for name and fingerprint for fingerprint,
before it does. Each skipped cycle is counted once by
`health_check.missing_secret`; it is neither a success nor a failure, and the
backend routing is not changed by it. In `health-check list`, the epoch (the
third colon-separated field of a fingerprint) of such a header differs from the
one of headers provided since the start.

There are two ways to provide the values again. An operator or controller can
explicitly re-inject the exact ordered headers with
`sozu cluster health-check set ... --header-file ...`; a value is applied
together with the complete health check it belongs to, never because a name
happens to match, and that creates the key and epoch the fingerprints are made
under. When the configuration file declares the headers, `sozu reload` does it for
every cluster of the file: at the start, their `value_file` only applies to a
cluster the saved state leaves alone, as described above, and the reload that
follows reads them again. That reload applies the values only once the rest of the file
is applied: one order that fails, such as the replacement of a changed frontend, leaves
them out. It also gives the frontends of the file the settings they have there (see
[Frontends on a reload](configure.md#frontends-on-a-reload)). Neither way writes a value
to the saved state.

With `automatic_state_save = true`, the saved state exists as soon as something
changed, so this step belongs to every restart of an instance whose health checks
send such headers.

### Upgrades and rollback

**Hot main upgrade (`sozu upgrade`).** A supported protocol v3 handoff between
peers that transfer and acknowledge Linux worker pidfds preserves the
protected health-check key, epoch and in-memory values. The fingerprints stay
valid and probes continue with their headers. The replacement uses the
transferred values directly. The snapshot crosses a dedicated Unix socket in a
bounded frame and stays in memory.

Published 2.3.2–2.3.7 releases use v3 without worker pidfd transfer. To move a
running fleet from those releases, 2.3.1 or 2.2.1 to a release that requires
worker pidfds, use a controlled service restart or rolling instance replacement.
For health checks restored from saved state, explicitly reprovision the exact
ordered values as described in [After a cold restart](#after-a-cold-restart)
before returning the instance to service. See
[Hot upgrade protocols and compatibility](how_to_use.md#hot-upgrade-protocols-and-compatibility).

An in-flight protected health-check change, or a change fence or version still
unresolved, makes the main refuse `sozu upgrade`: let it finish first, and check
the result of the upgrade before you change protected headers again.

**Mixed fleet.** The main process and every worker need the protected-header
capability introduced in 2.3.2 before you use `--header-file`. The capability
check refuses the change while any worker cannot take part, and no value leaves
the CLI. A health check that only names headers (loaded from a saved state or
set without values) probes nothing until the values are provided.

**Rollback to 2.3.1.** A 2.3.1 main cannot read a v3 handoff. Use a controlled
restart and prepare both the health checks and the configuration:

- An older peer that decodes the protobuf state or a message ignores the unknown
  `headers` field (10): it probes without the headers and drops them when it
  writes the state back, so a backend that requires the credential may mark its
  probes DOWN.
- The 2.3.1 TOML parser does not understand the new
  `[[clusters.<id>.health_check.headers]]` tables: its health-check table rejects
  unknown keys, so a configuration that still holds them fails to load.

Before going back, set the affected health checks again without `--header-file`
(or remove them), delete the `[[clusters.<id>.health_check.headers]]` tables from
the configuration file, then stop the service and start it on 2.3.1 from that
configuration and its saved state. Provide the protected headers again when you
return to a version that supports them.

## Metrics

Sōzu exposes the following health check metrics:

| Metric                          | Type    | Description                                                                                                                                                                                                                                                                                                                                         |
| ------------------------------- | ------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `health_check.success`          | counter | Total number of successful health check responses.                                                                                                                                                                                                                                                                                                  |
| `health_check.failure`          | counter | Total number of failed health check attempts.                                                                                                                                                                                                                                                                                                       |
| `health_check.missing_secret`   | counter | Check cycles that sent no probe because the health check names [custom headers](#custom-request-headers) whose values this worker does not hold. Neither a success nor a failure.                                                                                                                                                                   |
| `health_check.tls_client_error` | counter | Check cycles that sent no probe because this worker cannot build the TLS client of the health check. The worker logs an error, and the health of the backends does not change. The main process refuses such a check first, so this counts a worker that differs from it, or a system without [roots](#the-roots-of-the-system) for a check that a configuration file, a saved state or another change of the cluster brought. |
| `health_check.up`               | counter | Number of healthy transitions (unhealthy → healthy).                                                                                                                                                                                                                                                                                                |
| `health_check.down`             | counter | Number of unhealthy transitions (healthy → unhealthy).                                                                                                                                                                                                                                                                                              |
| `health_check.healthy_backends` | gauge   | Healthy backends per cluster — labelled with `cluster_id`. Updated after every probe-result update for clusters with at least one configured backend (including `0` when all backends are unhealthy, so dashboards can detect universal-outage / fail-open), and once more when the health check is removed. The label was missing in earlier releases and per-cluster values overwrote each other. |

The cross-cluster availability story (`cluster.available_backends`,
`cluster.total_backends`, `cluster.no_available_backends`,
`cluster.available_recovered`, `backend.available`) lives in
[`configure.md` § Cluster availability](configure.md#cluster-availability)
because those signals are not driven exclusively by health checks — they also
fold in retry-policy state observed on the data path. As a consequence the
`cluster.*` surface and the per-backend `backend.available` gauge work
**without** a configured health check: each TCP connect failure on the data path
arms `Backend::retry_policy` — on the HTTP/HTTPS mux and on the raw TCP proxy
alike, including a connect refused after `EINPROGRESS` — and once every backend reaches
`retry_policy.is_down()` the next routing call flips the cluster to `AllDown`
and emits the matching event + log line. Adding an active health check on top is
useful when a cluster is idle (no requests means no passive observations) but is
not required for the surface to function.

## Events

Health state transitions emit events that can be consumed by subscribers (via
`sozu events`):

- `HealthCheckHealthy` — a backend transitioned to healthy
- `HealthCheckUnhealthy` — a backend transitioned to unhealthy
- `NoAvailableBackends` — a cluster transitioned to `Available → AllDown` (every
  backend fails the availability predicate; not exclusive to health-check
  failure — retry-policy backoff also counts)
- `ClusterRecovered` — a cluster transitioned back to `AllDown → Available`
  (proto tag 29). Pairs with `NoAvailableBackends` so subscribers track all-down
  and recovery without polling

The probes of `[clusters.<id>.udp.health]` emit the first two as well.

The first two events include the `cluster_id`, `backend_id`, and backend
`address`. The cluster-availability events carry only `cluster_id` (backend
identity is moot — the event is about the cluster as a whole).

### The dedicated events socket

`SubscribeEvents` has three drawbacks for a consumer that only wants backend
health: it mixes those transitions with the whole control-plane audit trail
(`CLUSTER_ADDED` through `EVENTS_SUBSCRIBED`), it requires a command-socket
connection, which can also *change* the configuration, and its `Event` carries
no tags. Its `worker_id` is that of a worker that died or was started, never that
of the worker that saw a backend change.

Setting [`events_socket`](configure.md) makes the main process publish the six
backend-health transitions above — and only those — on a dedicated read-only
socket, as a richer `BackendEvent` (`crates/command/src/command.proto`) carrying:

- the cluster, the backend and its address, as `Event` does;
- **the cluster's tags, folded from its frontends** — the same view
  `sozu cluster tags` prints (#1322). Tags live on frontends, never on
  clusters, so a key keeps every distinct value it takes across the frontends
  routing to the cluster, which keeps a disagreement between two of them
  visible instead of silently collapsing it. `frontend_count` says how many
  were folded, so "no frontend routes here" stays distinguishable from
  "frontends route here but carry no tag";
- the **reporting worker id**. There is no cross-worker deduplication: each
  worker runs its own detection, so a cluster-scoped transition arrives once
  per worker that saw it;
- a `sequence`, which goes up by one for each event, `counted_since`, the time at which
  that count began, and a `timestamp`.

`SubscribeEvents` is unaffected and still delivers the plain `Event`.

**The consumer contract**, which the Pulsar exporter (#2004) follows. `sozu top`
(#2005) only shows the events as they come, and does not look at `sequence`. For a
program in Rust, the module `events` of
[`sozu-client`](../crates/client/README.md#events) reads the socket this way:

- *At-most-once.* A reader that stops draining loses events rather than
  stalling the main process; the loss is counted in `events_socket.dropped`.
  A gap shows as a jump in `sequence`.
- *What happens while nobody reads is lost, and counted.* The main process keeps no
  event for later, but gives each its number. So the first event of a reader that
  connects again tells how many it missed: `sequence` minus the last one it read, minus
  one.
- *Nothing tells of a loss before the next event*, which can take hours. Sōzu writes
  nothing to a reader that connects, and a reader that was too slow does not know that
  the last events of a burst were dropped for it. A program that keeps a copy of the state
  of the backends reads the whole state again on the command socket each time that it is
  connected, without waiting for an event.
- *Reconnect on EOF.* A main upgrade drops every reader at COMMIT — their
  queues are not carried over — so a reader sees EOF and must reconnect. The
  listener itself **is** inherited by the replacement main, so the socket path
  does not disappear and the reconnect succeeds immediately; a reader only
  needs to retry if it is racing a cold start. A partial trailing frame
  followed by EOF is a clean reconnect signal, not a protocol error: a short
  write at COMMIT can truncate mid-frame.
- *Another `counted_since` means the publisher restarted*, as opposed to a gap. The
  count then begins again at 1, and the events that the former one had after the last
  read are unknown. A `sequence` that goes backwards means the same, but a restart does
  not always show there: the new count may already be further than the old one. A main
  upgrade keeps both.

Metrics: `events_socket.published`, `events_socket.dropped`,
`events_socket.readers`, `events_socket.refused`.

How a transition travels from the worker that detects it to these consumers —
including the main-process fan-out and why the socket carries fewer kinds than
the bus — is diagrammed in [architecture.md](architecture.md#events).

## Design considerations

- **Non-blocking**: Health checks share the mio event loop with normal proxy
  operations. There are no additional threads, and checks never block request
  processing. A turn of that loop only looks at the clusters that are due and at the
  probes in flight, however many clusters have a check.
- **Per-cluster configuration**: Each cluster can have its own probe mode, port,
  URI, interval, thresholds, and accepted statuses. Clusters without a `health_check`
  section are not checked.
- **Fail-open routing when ALL backends are unhealthy (the default)**: when
  every backend in a cluster, primary and backup, has been marked DOWN by the
  threshold state machine, Sōzu falls back to routing across the `Normal`
  backends whose retry policy allows a try instead of returning 503 — see
  `BackendList::select_tiers` in `crates/proto/src/backends.rs`. The Amazon health-check
  paper's reasoning (returning 503 is rarely the right answer when health-check
  signal itself may be wrong) drives this. A `warn!("fail-open: ...")` is logged
  once when fail-open kicks in, each such decision counts `backends.fail_open`,
  and the `health_check.healthy_backends` gauge drops to 0. Use conservative
  thresholds and the `health_check.down` counter to alert on sustained outages.
- **Fail-closed with `fail_open = false`**
  ([#1986](https://github.com/sozu-proxy/sozu/issues/1986)): when the health
  check is authoritative — a sealed Vault, a database primary in recovery, a
  backend drained for maintenance — forwarding produces slow or misleading
  failures, and an immediate refusal lets clients fail over. A cluster with
  `fail_open = false` selects nothing in that regime: an HTTP request is
  answered `503`, a TCP connection is closed and a new UDP flow is not
  admitted, without contacting any backend. Each refusal counts
  `backends.fail_closed`, and a `warn!("fail-closed: ...")` is logged once per
  episode. Traffic resumes from the first selection after a probe marks one
  backend UP again. A healthy backup still serves, since that is not the
  regime; with `shard_mode = "STRICT"` the fail-open inside the client's shard
  is skipped too. Each HTTP request is a new selection, also on a client
  connection that stays open. What has its backend already keeps it: a request in
  flight, a WebSocket or TCP session, an admitted UDP flow, and a client that
  authenticated its backend connection with NTLM or Negotiate.

  ```toml
  [clusters.vault]
  protocol  = "http"
  fail_open = false               # default true

  [clusters.vault.health_check]
  uri = "/v1/sys/health"
  ```

  Also `sozu cluster add … --no-fail-open`. On a UDP cluster the legacy
  `[clusters.<id>.udp.health] fail_open` is honoured while the cluster key is
  unset (earlier releases ignored it); the cluster key is preferred and wins.
  See "Fail-open and fail-closed" in [configure.md](./configure.md).
- **Health checks and request failover are complementary**: without a health
  check, a backend is taken out of rotation only by the requests that fail to
  connect to it — refused, timed out on `connect_timeout`, or reporting a
  socket error. Each such request is retried on another backend within its
  `max_connection_attempts` (5 by default), and the failure puts the backend
  in its retry policy's back-off, but every return from back-off costs one
  request a connect attempt, and a blackholed backend a full `connect_timeout`.
  A health check finds it without spending requests. See "Backend connection
  failover" in [configure.md](./configure.md)
  ([#1800](https://github.com/sozu-proxy/sozu/issues/1800)).
- **`TCP` mode sends nothing**: the connect-only probe never writes or reads,
  so it works for any TCP backend, HTTP or not, and cannot be confused by the
  application's answer. It proves only that the backend accepts connections:
  an application that accepts and then answers errors stays healthy.
- **Wire format follows `cluster.http2`** (`HTTP` mode): when `cluster.http2 = false` (the
  default) the probe sends a plain-text HTTP/1.1 request. When
  `cluster.http2 = true` the probe sends the HTTP/2 connection preface, an empty
  client SETTINGS frame, and a single HEADERS frame on stream 1 carrying
  `<method> <uri>` with `END_STREAM | END_HEADERS`. The response parser walks the H2
  frames looking for a HEADERS frame on stream 1 and decodes the `:status`
  pseudo-header to determine probe outcome; a GOAWAY frame on the connection is
  treated as a probe failure. The probe and the data-plane backend connection
  share the same `cluster.http2` switch so they cannot diverge. Only a probe inside TLS
  can have its own version, with `alpn`, because its endpoint may be another server
  than the one that takes the traffic.
- **No persistent state**: Health check state is held in memory. On worker
  restart, all backends start as healthy and must fail enough consecutive checks
  to be marked down. Protected header values are never saved either; see
  [After a cold restart](#after-a-cold-restart).
