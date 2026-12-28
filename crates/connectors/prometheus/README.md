# Sōzu Prometheus connector

Receives HTTP GET requests on a `/metrics` route, forwards the request to Sōzu,
packages the responses in a Prometheus format and sends them back in a HTTP response.

## Compatibility

The current branch targets Sōzu 2.3.8, with the `sozu-command-lib` and the
`sozu-client` of this repository, and requires Rust 1.98.0 or newer. Upgrade the
connector together with the Sōzu runtime so the command protocol types stay
aligned. The exporter passes through every metric Sōzu
reports generically, without a connector-side allow-list.

## Configure

The connector is configured through a TOML file (see [`example.config.toml`](./example.config.toml)).

Without `--config`, the connector looks for a file named `config.toml` in these
directories: `/usr/share/sozu-prometheus-connector`,
`/etc/sozu-prometheus-connector`, `$HOME/.config/sozu-prometheus-connector`,
`$HOME/.local/share/sozu-prometheus-connector` and the working directory. It reads
every one that exists, in this order, and merges them: a key of a later file
replaces the same key of an earlier one. With `--config`, it reads that file only.

```toml
# Socket address on which to listen. Must be parsable to a SocketAddr.
# The routes are served without authentication, see "Exposure" below.
listening-address = "127.0.0.1:3000"

# How long, in seconds, the outcome of a metrics query to Sōzu answers the
# `/metrics` requests that follow it. Optional, defaults to 5; 0 keeps nothing
# (see "Scrape cache" below).
# metrics-cache-ttl-seconds = 5

# Emit per-worker metric series (labelled with `worker_id`) in addition to the
# aggregated ones. Optional, defaults to false (see "Per-worker metrics" below).
# per-worker-metrics = false

[sozu]
# Path to Sōzu's configuration file. It is parsed to find the unix command
# socket on which to query Sōzu.
configuration = "/path/to/sozu/on/the/machine/config.toml"

# Optional: forward errors to a Sentry/GlitchTip endpoint.
# [sentry]
# dsn = "https://..."
# env = "production"
```

## Exposure

The connector serves `/metrics` and its health routes over plain HTTP, without
authentication, to whoever can reach `listening-address`. What it exposes is
the name of every cluster and backend of the proxy with its traffic counters,
and each query it sends costs Sōzu's workers time on the thread that also
proxies traffic. Listen on `127.0.0.1` when Prometheus runs on the same host;
otherwise listen on an address that only your Prometheus servers can reach
and enforce that with a firewall rule. Do not expose the port on a public
interface.

## Scrape cache

A metrics query is not free for Sōzu: every worker builds its answer between
two turns of its event loop, and the answer grows with the number of clusters
and backends (about 1.5 MB on the command socket and 40 ms of a worker's
thread for 2 000 clusters, on the machine that measured it). The connector
therefore never lets HTTP requests decide how many queries Sōzu receives:

- **One query at a time.** `/metrics` requests that arrive while a query is in
  flight wait for it and share its outcome. This holds when their clients hang
  up before the answer, which neither cancels the query nor starts another.
- **One query per `metrics-cache-ttl-seconds`** (default 5). A request that
  arrives less than that after a query completed is answered with its outcome,
  a failure included. The connector's own metrics (`http_access_requests_count`,
  `http_access_requests_duration` in microseconds, `sozu_metrics_queries_count`)
  are read at each request and are never cached.

A Prometheus server that scrapes less often than the time to live, which is
the case of every usual scrape interval, always gets metrics queried for it.
Two scrapers closer to each other than the time to live share one query, and
the second reads metrics up to that old. Set the key below your scrape
interval; `0` keeps nothing, so that every request that finds no query in
flight sends one.

`sozu_metrics_queries_count{outcome="ok"|"invalid"|"error"}` counts the
queries actually sent to Sōzu. Beside `http_access_requests_count`, it shows
how many requests were answered from an outcome already there.

## Per-worker metrics

By default the connector exports only the metrics Sōzu aggregates across all of
its workers (the `main`, `proxying`, and per-`cluster_id`/`backend_id` series),
which keeps cardinality low and the output stable across releases. Most are the
sum of the workers. A percentage is that of the fullest worker, the availability
of the backends that of the worker that finds the fewest, and a date the
earliest: `doc/configure.md`, "Merged value of a gauge", has the list.

Setting `per-worker-metrics = true` additionally requests the per-worker
breakdown from Sōzu and exports it. The aggregate and worker breakdown come
from two consecutive Sōzu queries, so a scrape does not represent one atomic
snapshot when metrics change between those queries:

- worker proxy metrics are emitted under a distinct `_worker`-suffixed family,
  labelled with `worker_id` (e.g. `bytes_in_worker{worker_id="0"}`), so they
  never share a metric name with the aggregated `_total` series;
- per-worker cluster and backend metrics keep the aggregated metric name and
  gain a `worker_id` label on top of `cluster_id` (and `backend_id`):

```
# aggregated (always present): no worker_id label
requests{cluster_id="MyCluster"} 1000
requests{cluster_id="MyCluster",backend_id="the-backend"} 500

# per-worker (only when per-worker-metrics = true): worker_id label present
requests{worker_id="0",cluster_id="MyCluster"} 600
requests{worker_id="0",cluster_id="MyCluster",backend_id="the-backend"} 300
```

Because the aggregated and per-worker cluster/backend series share a metric name
and differ only by the presence of the `worker_id` label, select one or the
other in PromQL to avoid double-counting:

```promql
# aggregated only (across all workers)
sum(requests{worker_id=""})

# per-worker only
sum by (worker_id) (requests{worker_id!=""})
```

## Run it from the `sozu` binary

A `sozu` binary with the feature `exporter-prometheus` runs the same program. A
default build from source has it, and so do the published packages of Sōzu with
aws-lc-rs, the Docker image for example:

```
sozu -c /etc/sozu/config.toml exporter prometheus -e /etc/sozu/connector/prometheus.toml
```

There, `-c` is the configuration of Sōzu. It says where the exporter logs and from
which level, with `log_target` and `log_level`: there is no `-v`, and debug and
trace lines are never written, whatever `log_level` is. The command socket still
comes from `configuration`, in the section `[sozu]` of the exporter's file: name the
same configuration of Sōzu in both.
See [`doc/configure_cli.md`](../../../doc/configure_cli.md#serve-the-metrics-to-prometheus).

## How to test

1. Run Sōzu on your machine
2. Run `sozu-prometheus-connector` with `cargo run -- --config config.toml`
3. Query the URL `http://127.0.0.1:3000/metrics` (e.g. with `curl` or a browser)

The prometheus-formatted metrics should appear in the response.
