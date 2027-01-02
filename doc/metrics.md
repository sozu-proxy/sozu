# Key Metrics to Monitor

Sōzu exposes the following metrics for monitoring:

| Metric | Type | Description |
|--------|------|-------------|
| `sozu.http.requests` | counter | Total HTTP request count |
| `sozu.http.errors` | counter | Requests that got no complete answer, such as a reset HTTP/2 stream. The answers Sōzu makes itself count in `sozu.http.<status>.errors`, and every response in `sozu.http.status.<n>xx` |
| `sozu.client.connections` | gauge | Active frontend connections |
| `sozu.backend.connections` | gauge | Open backend connections, those at rest included |
| `sozu.backend.pool.idle` | gauge | Backend connections at rest: open, and waiting for the request of any client. Subtract it from `sozu.backend.connections` to have those in use |
| `sozu.buffer.in_use` | gauge | Buffers in use from the buffer pool |
| `sozu.slab.entries` | gauge | Slab allocator usage (session slots), the slots of listeners, of UDP flows and of backend connections at rest included |
| `sozu.slab.listener_entries` | gauge | Slab slots held by listeners; not charged to the accept gate, no more than the UDP flows (`sozu.udp.active_flows`) and the backend connections at rest (`sozu.backend.pool.idle`), so subtract the three from `sozu.slab.entries` before comparing it with connections |
| `sozu.zombies` | counter | Zombie sessions detected and removed (indicates bugs: should not grow) |
| `health_check.success` | counter | Passed health-check probes: an accepted HTTP status, or an established connection in `TCP` mode, with its TLS handshake when `tls = true`. Not labelled by cluster or backend. |
| `health_check.failure` | counter | Failed health-check probes (connect error, timeout, HTTP status not accepted, TLS handshake or certificate refused). |
| `health_check.missing_secret` | counter | Check cycles that sent no probe because the worker does not hold the values of the [custom headers](health_checks.md#custom-request-headers). Neither a success nor a failure. |
| `health_check.tls_client_error` | counter | Check cycles that sent no probe because the worker cannot build the TLS client of the health check. Neither a success nor a failure. |
| `health_check.up` | counter | Backend transitions to healthy after `healthy_threshold` consecutive successes. |
| `health_check.down` | counter | Backend transitions to unhealthy after `unhealthy_threshold` consecutive failures. |
| `health_check.healthy_backends` | gauge | Healthy-backend count per cluster, emitted on every health-check result update for clusters with at least one configured backend — including `0` when all backends are unhealthy. Pair with `backends.fail_open` to detect universal-outage / fail-open routing on dashboards. |
| `backends.fail_open` | counter | Incremented per routing decision that landed on the fail-open path, i.e., when no backend passed the regular `can_open()` gate and the load balancer fell back to backends in `Normal` status with retry policy `OKAY`. The companion `warn!` log fires only on regime entry/exit, so this counter is the operator-visible per-request signal. |
| `backends.fail_closed` | counter | Incremented per routing decision refused because the cluster sets `fail_open = false`: no backend passed the regular `can_open()` gate (every backend marked down by its health check) and the fail-open path would have routed to a backend in `Normal` status with retry policy `OKAY`. HTTP answers 503, TCP closes, a new UDP flow is not admitted. The companion `warn!` log fires once per episode (#1986). |
| `backend.shard.spillover` | counter | Shuffle sharding `FALLBACK`, per cluster: a selection whose client shard had no backend able to take a connection went to a backend outside the shard (a fail-open pick that lands back inside the shard is not counted). A sustained rate means some shards are down. |
| `backend.shard.exhausted` | counter | Shuffle sharding `STRICT`, per cluster: a selection whose client shard had no backend able to take a connection selected none (HTTP 503, TCP close, UDP flow not admitted). |
| `backend.max_connections.skipped` | counter | Per-backend connection caps (`max_connections`, `max_connections_per_backend`), per cluster: a selection left out at least one backend at its cap and selected another. A sustained rate means some backends run at their cap. |
| `backend.max_connections.exhausted` | counter | Per-backend connection caps, per cluster: every backend able to take a connection was at its cap and the selection chose none (HTTP 503, TCP close). Not a health event: the cluster does not fail open and no backend is marked down. |

## Retrieving Metrics

```bash
sozu -c /etc/config.toml metrics get
```

Three options filter the answer, and hold together when several are given. Each
takes a list of values, separated by commas:

| Option | What is shown |
|--------|---------------|
| `--names` | only the metrics of these names, for the main process, the workers, the clusters and the backends |
| `--clusters` | only these clusters, each with all its backends |
| `--backends` | only these backends, under every cluster that has one of this id. With `--clusters`, only in these clusters |

`--refresh N` asks again every N seconds. On a terminal, each answer takes the
place of the one before, on a clean screen; in a file or in a pipe, they follow
each other. With `sozu --json metrics get`, an answer is one JSON document and
nothing else.

A cluster has metrics from its first request on, and so does a backend with
`detail = "backend"` in `[metrics]`. The answer names the ids that no worker has
a metric for, and says how many workers gave their metrics when some did not.
