# Sōzu — Operational Reconfiguration Guide

This document covers the runtime knobs operators reach for during
incidents and maintenance, as worked examples driven from the `sozu` CLI.
It is the operational counterpart to [`configure.md`](configure.md): that
file is the per-field reference; this one walks through the verbs in the
shape an operator runs them, including the per-field "preserved on omit"
semantics introduced with the `Update*Listener` verbs.

For data-plane internals see
[`../crates/proto/src/protocol/mux/LIFECYCLE.md`](../crates/proto/src/protocol/mux/LIFECYCLE.md);
for the supervisor side see
[`../crates/bin/src/command/LIFECYCLE.md`](../crates/bin/src/command/LIFECYCLE.md).

---

## 1. Patchable Listener Fields

Every `sozu listener {http,https,tcp,udp} update` invocation produces an
`Update*Listener` request type
(`UpdateHttpListenerConfig` / `UpdateHttpsListenerConfig` /
`UpdateTcpListenerConfig` / `UpdateUdpListenerConfig` — the payloads of
`RequestType::UpdateHttpListener`, `RequestType::UpdateHttpsListener`,
`RequestType::UpdateTcpListener` and `RequestType::UpdateUdpListener`, dispatched in
`crates/bin/src/command/requests.rs`). The semantic is
**preserve on omit**: every CLI flag you do not pass keeps its current
value on the worker side, so an update is a true patch rather than a full
replacement.

A condensed table — see [`configure.md`](configure.md) for the full per-field
reference, including defaults, mutability class, and metric impact:

| Field                                  | Listener kinds | Preserved on omit | Notes                                                      |
|----------------------------------------|----------------|-------------------|-------------------------------------------------------------|
| `front_timeout` / `back_timeout`       | http, https, tcp | yes              | Seconds; only affects sessions accepted after the patch     |
| `connect_timeout`                      | http, https, tcp | yes              | Seconds                                                     |
| `request_timeout`                      | http, https     | yes              |                                                              |
| `disable_http11`                       | https          | yes               | Affects new handshakes only                                 |
| `h2c_prior_knowledge`                  | http           | yes               | Cleartext HTTP/2 by prior knowledge; new connections only   |
| `alpn_protocols`                       | https          | yes               | Use `--reset-alpn` to restore `["h2", "http/1.1"]` default  |
| `strict_sni_binding`                   | https          | yes               | `:authority` covered by served cert SANs (CWE-346 / CWE-444) |
| `sozu_id_header`                       | http, https    | yes               | Rebranding the per-request correlation header               |
| H2 flood thresholds (`h2_max_*`)       | http, https    | yes               | Per-connection setup; new connections only                  |
| `h2_stream_idle_timeout_seconds`       | http, https    | yes               | Slow-multiplex Slowloris defence. New connections only; cannot be unset again |
| `h2_stream_read_grace_seconds`         | http, https    | yes               | Read before a late stream is reset, `0` = at once. At most the idle timeout. New connections only |
| `h2_max_header_table_size`             | http, https    | yes               | HPACK dynamic-table cap                                     |
| `h2_stream_shrink_ratio`               | http, https    | yes               | Per-connection scratch-Vec shrink threshold                 |
| `expect_proxy`                         | http, https, tcp | yes             | PROXY-v2 ingress; new connections only                      |
| `proxy_protocol_trusted_sources`       | http, https, tcp | yes             | Who may send the PROXY-v2 header; new connections only. `--clear-proxy-protocol-trusted-sources` lets any peer in again |

CLI-level flag-to-field mapping lives in
`crates/bin/src/cli.rs` and `crates/bin/src/ctl/request_builder.rs`.

### 1.1 When a patch takes effect on traffic already in flight

A patch lands on a worker that is serving requests, so "applied" needs a
boundary. There are three, and which one a field gets depends on what the
field controls:

- **From the next request.** The per-request knobs — `sticky_name`,
  `sozu_id_header`, `strict_sni_binding`, `elide_x_real_ip`, `send_x_real_ip`,
  `forwarded_headers`, `elide_client_forwarding_headers`, and the custom error pages of `--answer` / `http_answers` — are captured by
  each request when it arrives and held until that request finishes. A request
  already in flight when you run the update completes under the configuration
  it started with, including any error page it ends up serving; the next
  request on the same connection uses the patched values. On an HTTP/2
  connection, where "the next request" is the next stream, the window is one
  request. An HTTP/1.1 keep-alive connection captures once when it is accepted,
  so there the window is the connection: to move an established H1 connection
  onto new values, it has to be re-established.
- **From the next connection.** Anything that configures a connection rather
  than a request: the H2 flood thresholds and tuning knobs, `disable_http11`,
  `h2c_prior_knowledge`, `alpn_protocols`, `h2_stream_shrink_ratio`, and the front/back/connect
  timeouts. Connections already open keep what they negotiated.
- **Immediately.** Routing: a frontend added, replaced or removed by
  `sozu frontend …` is visible to the very next request to be routed,
  on any connection, because routing is resolved against the live listener
  rather than against a per-request capture.

The data-plane statement of the same boundary, with the code that enforces it,
is `crates/proto/src/protocol/mux/LIFECYCLE.md` §2.5.

---

## 2. Worked Example — Tighten H2 Flood Thresholds Under Attack

When a Rapid Reset (CVE-2023-44487) signature shows up in the metrics
dashboard, halve the per-window cap on RST_STREAM and the lifetime
abusive cap without restarting any worker:

```bash
# Inspect current per-listener thresholds first.
sozu listener list

# Halve the Rapid Reset budget on the HTTPS listener.
sozu listener https update -a 0.0.0.0:8443 \
    --h2-max-rst-stream-per-window 1000 \
    --h2-max-rst-stream-abusive-lifetime 500

# Confirm the patch landed.
sozu listener list
```

Existing H2 connections keep the thresholds they were accepted with —
flood detectors are wired at connection setup and never re-read. New
connections opened after the patch acknowledge see the tighter limits.

The CONTINUATION-flood cap (CVE-2024-27316) and the server-emitted
RST_STREAM cap (CVE-2025-8671) follow the same pattern with their own
`--h2-max-continuation-frames` and `--h2-max-rst-stream-emitted-lifetime`
flags. See `doc/configure.md#h2-flood-detection-thresholds` for the
catalogue.

The relevant counters to watch on the receiving side are
`h2.flood.violation.<kind>` (per CVE), `h2.flood.stream_refused` (new
streams refused once a connection passes `h2_stream_refusal_percent` of the
pre-response cap's floor, so lowering that floor also refuses earlier) and
`h2.{goaway,rst_stream}.{sent,received}.<code>` (for error attribution
of the GOAWAY / RST_STREAM emitted in response).

---

## 3. Worked Example — Toggle `disable_http11` Per Listener

`disable_http11` is the per-listener kill switch for HTTP/1.1
connections. When `true`, the rustls handshake refuses any client whose
ALPN offer does not include `h2` (or who omits ALPN entirely). The
metrics fired on the refusal path are documented in §5 below.

```bash
# Force every new client on the HTTPS listener to negotiate h2.
sozu listener https update -a 0.0.0.0:8443 --disable-http11

# Revert — allow HTTP/1.1 fallback again.
sozu listener https update -a 0.0.0.0:8443 --enable-http11
```

In-flight HTTPS handshakes complete on the rustls config they started
with; the new policy applies to fresh handshakes only. Existing HTTP/1.1
sessions on this listener continue until they close.

---

## 4. Worked Example — `cluster h2 enable|disable`

The `sozu cluster h2 enable | disable` verb sets `Cluster::http2`, the
protocol Sōzu speaks to the backends of the cluster: cleartext HTTP/2 (h2c,
by prior knowledge) when it is on, HTTP/1.1 when it is off, the default. It
applies to the backend connections opened from then on, and the HTTP health
checks of the cluster follow it too. Every backend of the cluster must speak
h2c before you enable it: one that speaks HTTP/1.1 only fails the requests
it is sent. See
[HTTP/2 backend connections (h2c)](configure.md#http2-backend-connections-h2c).

The setting does not decide what clients speak. An HTTPS listener offers
HTTP/2 through ALPN (`alpn_protocols`), and an HTTP listener accepts it with
`h2c_prior_knowledge = true`.

```bash
# Speak HTTP/2 to the backends of a cluster.
sozu cluster h2 enable --id my-cluster

# Revert.
sozu cluster h2 disable --id my-cluster
```

Behaviourally this is a **query-then-resubmit** dance, not a partial
patch. See `CommandManager::cluster_h2_command`
(`crates/bin/src/ctl/request_builder.rs`):

1. The CLI emits a `QueryClusterById(my-cluster)` request and waits
   synchronously for the master's response.
2. It locates the matching `ClusterInformation` in the response and
   extracts the current `ClusterConfiguration`.
3. It rewrites the `http2` field on the extracted configuration and
   re-submits as a full `AddCluster(updated)`. The supervisor treats `AddCluster`
   as upsert, so this acts as a targeted edit even though no dedicated
   "patch cluster" verb exists.

The implication for operators: an `AddCluster` configuration that did
not originate from this query-then-resubmit dance — for example one
loaded from a state file — replaces the cluster entirely. To apply a
partial cluster change without writing a custom client, follow the same
two-step query-then-resubmit pattern.

---

## 5. Behaviours That Came with HTTP/2

These items came with HTTP/2 support and are documented here as
**operational mechanism** — what they do, when they
fire, what to monitor — rather than re-stating the per-field reference
already in `configure.md`.

### 5.1 Per-connection H2 stream-Vec shrink

Commit: `e478cf8b`. Reference: the `h2_stream_shrink_ratio` row under "H2
connection tuning" in `doc/configure.md`.

Each `ConnectionH2` keeps a `Vec<Stream>` of per-stream slots in the
mux `Context`. Recycled slots accumulate over the connection's lifetime;
without bounded shrink-back the Vec stays at peak watermark even after
the workload drops to a handful of in-flight streams.

`h2_stream_shrink_ratio` (default `2`, minimum `2`) controls the
shrink-back threshold: the Vec is shrunk when
`total_slots > active_streams * ratio`. The test runs when a stream is
created and at the end of every pass over the connection, so a connection
whose streams have all ended is back to `ratio` slots at once, not when it
next opens a stream. Each slot holds two buffers of the worker's pool
(`max_buffers`), which is what the shrink-back gives back: before it ran at
the end of a pass, a few connections that had each opened
`h2_max_concurrent_streams` streams could hold the whole pool while idle.
Tighten the ratio under memory-pressure investigations; loosen it on bursty
topologies that prefer to keep the slots warm.

What to monitor: the Vec's effective size is not yet a public metric —
the symptom is RSS growth on long-lived connections proportional to
peak stream concurrency. If an operator suspects the shrink-back is
mis-sized, capture an RSS sample, force a reduction in client
concurrency, and re-sample after one second.

### 5.2 Channel `message_len` upper bound

Commit: `18c251f1`. Reference: `crates/command/src/channel.rs`.

The supervisor↔worker `Channel` framing carries a `usize`-prefixed
message length. The upper bound rejects any peer-sent length that
exceeds the configured `max_command_buffer_size` — **not**
`command_buffer_size` — so a malformed worker cannot trick the
supervisor into allocating a multi-gigabyte read buffer.
`Channel::try_read_delimited_message` compares the declared
`message_len` against the channel's private `max_buffer_size` field,
and `Channel::write_delimited_message` (reached from `write_message`)
bounds an outgoing frame against that same field. Every *production*
construction site populates it from `max_command_buffer_size`:
`crates/bin/src/command/server.rs`, `crates/bin/src/worker.rs`, `crates/bin/src/ctl/mod.rs`
and `crates/bin/src/upgrade.rs`. No other construction site says anything
about the shipped bound: the unit tests in `crates/command/src/channel.rs`,
`crates/proto/src/http.rs`, `crates/proto/src/server.rs` and `crates/proto/src/tcp.rs`, and all
three example programs under `crates/lib/examples/` — `http.rs`, `https.rs`
and `tcp.rs` — pass literal sizes, while the end-to-end harness
(`Worker::create_server` and `Worker::spawn_worker` in
`crates/testing/e2e/src/sozu/worker.rs`) does build its channels from
`command_buffer_size` and `max_command_buffer_size`, but from a
configuration the test run assembles rather than a deployed one.

The two keys are distinct, default independently, and are not
interchangeable:

| key | role | default |
| --- | --- | --- |
| `command_buffer_size` | initial capacity a channel buffer is allocated at, and the capacity it shrinks back to once drained — on the supervisor↔worker channels (`crates/bin/src/worker.rs`, `crates/bin/src/upgrade.rs`, `CommandHub::prepare_with_system`) and on the CLI's own channel (`crates/bin/src/ctl/mod.rs`). It does **not** size the command-socket client channel: `CommandHub::register_client` allocates that one at `CLIENT_CHANNEL_INITIAL_BUFFER_SIZE` (4096 bytes, which `Channel::new` clamps down to `max_command_buffer_size` should that be set lower — sozu-proxy/sozu#1416) and only its ceiling comes from configuration. That constant is where the argument for the exception is written out, with the address-space and resident measurements behind it | `DEFAULT_COMMAND_BUFFER_SIZE`, `1_000_000` bytes |
| `max_command_buffer_size` | ceiling the buffers may grow to by doubling, **and** the bound a peer-declared `message_len` is rejected against | `DEFAULT_MAX_COMMAND_BUFFER_SIZE`, `2_000_000` bytes |

`command_buffer_size` must never exceed `max_command_buffer_size`: the
first is the capacity a channel buffer is configured to start at and to
shrink back to once drained, the second is the ceiling that buffer may
never grow past, so a pair in the other order asks for a starting
buffer larger than the bound that must contain it. You do not have to
check that yourself: `ConfigBuilder::into_config` rejects such a pair at
config load with `ConfigError::CommandBufferSizeExceedsMax`, naming both
keys and both values, before any channel is built
(sozu-proxy/sozu#1416).

So raise `max_command_buffer_size` (in tandem on both ends) if you
introduce a verb whose payload genuinely exceeds the cap. Lowering
`command_buffer_size` tightens nothing — it only makes the channel
start smaller and grow more often. Note also that all four
configuration files shipped in this repository — `crates/bin/config.toml`,
`os-build/config.toml`, `crates/command/assets/config.toml` and
`ci/bench/bench.toml` — set both keys explicitly and below
these defaults, so read the values actually in force rather than
assuming the built-in ones.

A declared length above the cap is fatal for the peer that sent it, not a
skipped frame. That length can never be satisfied — the frame would not fit
a buffer bounded by the cap however much more is read — and the bytes
behind the header cannot be assumed to begin a fresh frame, so re-framing
on them would decode peer-chosen bytes as a command. The supervisor
therefore logs the rejection and closes the errored command link.

Read that log line as a configuration report, not as an attack report. The
two ends of a channel take their ceiling from their own configuration, so a
peer built with a larger `max_command_buffer_size` emits frames this end
refuses while conforming perfectly, and the two `max_command_buffer_size`
values must therefore be raised in tandem on both ends. The two
configurations shipped in this repository already disagree tenfold —
`crates/bin/config.toml` sets `163_840`, `os-build/config.toml` `1_638_400` — so a
`sozu --config` command pointed at one while the supervisor was started from the
other overruns it on a large `LoadState`. Two binaries built with different
`SOZU_CONFIG` defaults diverge the same way: without `--config`, a command
uses the configuration path baked in at build time, and fails outright when
none was. Closing is still the only correct exit for the end that can
neither complete nor re-sync the frame, but the repair is to reconcile the
two values, and the log line names both keys so an operator can.

When the peer is a worker, the supervisor also removes it from command
routing. The supervisor attempts `SIGKILL` for a child it owns. With
`worker_automatic_restart` enabled, the slot becomes available for
replacement after the supervisor observes exit. Sending SIGKILL or closing
the command channel keeps the slot occupied until a terminal wait status or
pidfd readiness confirms exit. If exit cannot be observed, recover through
the service supervisor.

A worker that receives such a frame from the main process cannot read any
further order either. It logs an error that gives both sizes and names
`max_command_buffer_size`, sends the answers to the orders that came before as far
as the channel has room, then leaves its event loop, as when its command channel
closes. **Its connections are cut, not drained**: an HTTP request in
flight gets no answer or half of one, an HTTP/2 connection ends without a
`GOAWAY`, a TCP or WebSocket session ends, a UDP flow is forgotten, and a
connection that the worker had not accepted yet is reset. A worker that did not
get the frame keeps its connections and takes the new ones.

With `worker_automatic_restart`, the default, the main process then starts another
worker on the same listeners. If that was the only worker, connections are refused
until the new one is ready, and for longer if it is not ready within
`worker_timeout`, since it is then stopped and started again after a pause.
Without `worker_automatic_restart`, Sōzu has one worker less until it is
restarted, and with `worker_count = 1` nothing listens any more.

The main process refuses an order that is too long for a worker before it writes
any of it, and reports a failure to the client. So this needs a frame that no
version of the main process is known to write, and the order is not sent to the
replacement either. If each replacement got such a frame once it is ready, each
would be replaced at once, without a pause or a limit.

If a shutdown reply would exceed the command-channel ceiling, the
supervisor keeps its status and sends a compact message. Even when multiple
shutdown requests share one connection, each accepted request gets its own
terminal frame through the bounded reply queue. Read the supervisor log for
worker IDs and exit diagnostics that did not fit in the reply.

Before sozu-proxy/sozu#1428 none of that happened: the oversized header was
left at the head of the read buffer, the error was discarded without a log,
and the session stayed open and wedged.

Do not confuse that ceiling with the read buffer's momentary shape. A frame
whose declared length is *within* the cap but larger than the free tail of the
read buffer is not rejected at all: the buffer is compacted, and the supervisor's
own drain loop performs the read that completes the frame, in the same tick. The
channel's read buffer reports its free space as the room after the last byte
written, so once a decoded frame leaves the read cursor part-way in, a full
buffer can report no space while still holding reusable room at its head. Before
sozu-proxy/sozu#1436 that state was reported as a full buffer and the session
wedged on it exactly as an oversized header used to — reached by a peer whose
every frame was correctly formed and under the shared cap, so there is nothing
for an operator to reconcile in that case and nothing is logged. Only a length
above the cap closes the peer.

Completing it in the same tick is load-bearing, not an optimisation. A peer that
writes its request and then waits for the response owes no further byte, and the
supervisor's event loop is edge-triggered: a session that is merely readable is
not re-scheduled, since that decision keys on queued output, hangup and error
only. A drain that stopped one read short of the compacted frame would therefore
never resume, which is the same operator symptom as the defect above.

A third class of frame is neither rejected for its size nor merely awkward to
buffer: one this end can parse past. A declared length *below* the eight-byte
prefix is a value no writer emits for any payload, so the supervisor skips
exactly those eight bytes; a frame whose length is honest but whose payload does
not decode is consumed whole, on the reasoning that the decode-success path
already re-frames on whatever follows that same peer-supplied length. Either way
the cost is that one frame, not the peer: the connection stays open and the
frames behind the bad one are delivered on the same tick.

"On the same tick" is again load-bearing rather than incidental, and until
sozu-proxy/sozu#1445 it did not hold. Skipping the bad bytes re-framed what was
already in the read buffer, but the buffer may hold only part of what the peer
wrote, and the supervisor had stopped treating that channel as readable — so the
rest stayed in the socket on a session that, being merely readable, is never
re-scheduled. The symptom is the one described twice above, reached this time
only by a peer that emitted a malformed frame.

Note what is and is not logged here, because the volume of the log is not a
measure of the damage. An undecodable payload logs one `error!` naming the
frame's length; an under-delimiter length prefix logs nothing at all. A silent
command channel is therefore not evidence that every frame on it was well
formed. If you are chasing a CLI or worker whose requests seem to go missing in
pairs, that silence is the case to rule out — and unlike the size ceiling above
there is no configuration to reconcile, because no conforming writer produces
either shape.

The same ceiling bounds what a worker writes back, and a worker does not take
the bound down with it. A response whose frame is larger than
`max_command_buffer_size` can never be written, however much of the channel is
drained: `Channel::write_delimited_message` refuses it with `MessageTooLarge`
before buffering a byte, and the refusal is final. An unfiltered
`QueryMetrics` on a worker with many clusters and backends is the realistic
way to produce one. `Worker::send_queue` (`crates/proto/src/server.rs`) logs the
refusal and drops that response. If it was a terminal answer (`Ok` or
`Failure`), the worker answers the same request id with a short `Failure`
whose message gives the size of the frame and names `max_command_buffer_size`;
the supervisor's gatherer counts it as that worker's failed answer, so the
request finishes instead of waiting for a frame that cannot arrive, and the
worker's event loop goes on to its next turn. A `Processing` report or an event
that is too large is dropped with the log alone, since the real answer is still
to come. A frame that fits under the ceiling but not in the room a backlog
leaves is not this case: it stays queued and goes out once the socket has
drained. If the ceiling is so low that not even the `Failure` fits, it is
dropped as well with an error log, and the supervisor gets no answer to that
request from this worker. Either way the fix is the one above: raise
`max_command_buffer_size` on both ends, or narrow the query.

The main process does the same towards the client of its command socket, with
the answer that it composes itself: the answers of every worker put together, or
the listeners, the frontends and the certificates of its own state.
`ClientSession::queue_response` (`crates/bin/src/command/sessions.rs`) sends a
`Failure` that gives the size of the frame and names `max_command_buffer_size`,
and the connection stays open. It closes the connection only when that `Failure`
does not fit either.

### 5.3 Drop-on-register-fail for the unix command socket

Commit: `b8c8fc61`. Reference:
[`../crates/bin/src/command/LIFECYCLE.md`](../crates/bin/src/command/LIFECYCLE.md) §2.5.

If `mio::Registry::register` fails for a freshly accepted command-socket
client (slab exhaustion, FD invalid), the supervisor now treats the
failure as terminal: log with the token + error, drop the
`UnixStream`, send RST/EOF to the peer. Previously the failure was
swallowed and the unwired session sat in the client map until manual
cleanup, leaking a slab token per occurrence.

What to monitor: a sudden burst of "register failure" warnings in the
supervisor log usually indicates either slab exhaustion (raise the
slab budget) or an FD leak elsewhere; the dropped clients are now
observable as RST close events on the peer side.

### 5.4 SNI trailing-dot normalisation

Commit: `c5fe3655`.

The TLS handshake path normalises a trailing dot on the
client-supplied SNI before it is matched against the configured
certificate map. Without this, a client sending
`SNI = host.example.com.` (a fully-qualified DNS form) would miss the
`host.example.com` certificate and trigger an ALPN-or-cert mismatch
that closes the handshake. The fix strips a single trailing dot before
the match.

The new counter `https.alpn.rejected.unsupported` (see §5.5 below)
makes the previously-untracked "unknown ALPN protocol" refusal path
observable; it is documented here so the operator's "ALPN refusal"
ratebar matches the sum of the labelled buckets.

### 5.5 `https.alpn.rejected.unsupported` counter

Source: `HttpsSession::upgrade_handshake` (`crates/proto/src/https.rs`), its branch for an
ALPN value other than `h2` and `http/1.1`.
Documented in `doc/configure.md`, in the `https.alpn.rejected.unsupported` row of the ALPN metrics table.

Fires on the rustls accept path when the negotiated ALPN protocol is
not one of the explicitly handled values (`h2`, `http/1.1`, or absent).
This branch was previously silent — any operator dashboard graphing
`https.alpn.rejected.*` missed unknown-protocol refusals (e.g. an `h3`
mistake bleeding through some misconfiguration). Add the counter to
the same alerting bucket as `https.alpn.rejected.http11_disabled`.

### 5.6 `ensure_frame_size!` macro

Source: `crates/kawa/src/protocol/h2/parser.rs`.

Internal hardening note: the H2 frame parser previously open-coded the
"is this fixed-size frame the right length?" check at every fixed-size
frame site. The macro consolidates the check so a future fixed-size
frame addition cannot regress against the length-confusion family of
CVEs that motivated the consolidation. Operators see no behavioural
change; the practical effect is that
[`fuzz_frame_parser`](../crates/testing/fuzz/README.md#21-fuzz_frame_parser) has a
single chokepoint to assert against.

---

## 6. Cross-References

- [`configure.md`](configure.md) — per-field reference for every
  configurable knob (defaults, mutability, validators, metric impact).
- [`../crates/proto/src/protocol/mux/LIFECYCLE.md`](../crates/proto/src/protocol/mux/LIFECYCLE.md)
  — H2 session and stream lifecycle internals.
- [`../crates/bin/src/command/LIFECYCLE.md`](../crates/bin/src/command/LIFECYCLE.md)
  — supervisor / command-socket lifecycle.
- [`observability.md`](observability.md) — log envelopes, audit log
  fields, metric reference.
- [`../crates/testing/fuzz/README.md`](../crates/testing/fuzz/README.md) — H2 framing + HPACK
  fuzzing harnesses.
