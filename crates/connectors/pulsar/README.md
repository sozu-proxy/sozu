# Sōzu Pulsar Connector

This little library provides a connector between
[Pulsar](https://pulsar.apache.org/), a messaging platform,
and [Sōzu](https://github.com/sozu-proxy/sozu), a reverse proxy.

It subscribes to a pulsar topic, consumes Sōzu
[Request](https://docs.rs/sozu-command-lib/2.3.8/sozu_command_lib/proto/command/struct.Request.html)s,
batches them in a file, and send them to the Sōzu main process for execution.

The current branch targets Sōzu 2.3.8 with `sozu-command-lib` 2.3.8 and
`sozu-client` 0.7.2, and requires Rust 1.98.0 or newer.

### Batching requests

In order to prevent clogging of the Sōzu channel,
the pulsar connector stores incoming requests in a temporary file, and sends a
[`LoadState`](https://docs.rs/sozu-command-lib/latest/sozu_command_lib/proto/command/request/enum.RequestType.html#variant.LoadState)
request to Sōzu with the path of this file.

A batch is applied by Sōzu as a state file, and a state file carries
configuration: listeners, clusters, frontends, backends, certificates and
health checks. A message that is an order on running workers or a question to
them (`SoftStop`, `HardStop`, `ReturnListenSockets`, `CloseSessions`,
`Logging`, a connection limit, a metrics setting, `Status`, a query) is logged
and left out of the batch. Sōzu refuses such a record in a state file too;
releases up to 2.3.8 replayed it to every worker.

They are several configurable caps that trigger the sending of a batch:

- a maximum number of requests per file
- a maximum file size (should be under Sōzu's buffer size)
- a maximum time to wait for new incoming requests before sending a batch,
  in seconds

### Acknowledging messages

The connector acknowledges the messages of a batch once Sōzu has loaded it. The
broker keeps the others and sends them again when the connector starts, so a
batch survives a stop of the connector, and a Sōzu that restarts or cannot be
reached at that moment. A failed batch stops the connector with an error:
let your service manager restart it (`Restart=on-failure` with systemd).

- When workers refuse some requests of a batch, Sōzu has applied the others and
  would refuse the same ones again. The messages are acknowledged, and the
  connector still stops with the error that Sōzu answered.
- A request larger than what Sōzu reads in a state file
  (`max_command_buffer_size`, and at least 200 000 bytes) would block every
  message after it. It is logged and left out of the batch.
- A Sōzu that restarts without the state it had (no `saved_state`, or
  `automatic_state_save` off) does not get the batches of before its restart
  again: the broker forgot them.

### Losing the broker

When the connection to the broker is lost, the connector logs an error, keeps
running and connects again, as `[pulsar.retry]` says: it waits
`min-backoff-duration` before the first attempt, twice as long before each of
the next ones up to `max-backoff-duration`, and gives up after `max-retries`
attempts. With the values of `example.config.toml` it gives up within the hour.
Meanwhile the messages already received still go to Sōzu, and those it could
not acknowledge come again once it is connected.

The connector also follows a topic that the cluster moves to another broker.
While a connection is down, it asks the broker of `url` every `max-wait-time`
which one serves the topic, so that it does not wait for a broker that is gone
for good.

When it gives up, or at once with `max-retries = 0`, the connector stops with an
error and exit code 1, so that the service manager restarts it
(`Restart=on-failure` with systemd). It exits with code 0 after SIGTERM or
SIGINT, or once it has read a terminated topic to its end.

### Prometheus metrics

Accessible on the `/metrics` path, they offer insights on the requests transmitted to Sōzu,
for instance:

```text
# HELP proxy_manager_request_emitted Number of request emitted by the manager daemon
# TYPE proxy_manager_request_emitted counter
proxy_manager_request_emitted{kind="AddBackend"} 1340
proxy_manager_request_emitted{kind="AddCluster"} 670
proxy_manager_request_emitted{kind="AddHttpFrontend"} 670
proxy_manager_request_emitted{kind="AddHttpListener"} 1
proxy_manager_request_emitted{kind="LoadState"} 5
proxy_manager_request_emitted{kind="Status"} 14
```

`http_access_requests_count` and `http_access_requests_duration` are the number
of requests that this HTTP server answered and the time they took, in
microseconds, for each method and status.

Be sure to set the value of `metrics_address` in `config.toml`.

## Configure

Copy the `example.config.toml` to be a `config.toml`:

```
cp example.config.toml config.toml
```

Tune the values to match the credentials of your pulsar broker, and to link to your Sōzu instance.

### Broker TLS

Every request the connector consumes is applied to Sōzu's command socket, and
the connection carries the `token`, so the broker's certificate is verified on
a `pulsar+ssl://` URL: its chain against the system trust store and its name
against the host the connector dials: the host of `url`, and the advertised
address of every broker a lookup sends it to, so each broker's certificate must
match its advertised `pulsar+ssl://` address. A broker whose certificate a private CA signs
needs `tls-trust-certs`, the path of a PEM file of that CA's certificates,
which is trusted instead of the system store. An unreadable or empty file stops
the connector at startup.

`tls-allow-insecure-connection = true` turns verification off and logs a
warning when the connector starts. It is meant for a local broker with a
throwaway certificate only: with it, anyone on the path to the broker can read
the token and inject requests. It cannot be combined with `tls-trust-certs`.

A `pulsar://` URL is plaintext whatever these settings say; use
`pulsar+ssl://` whenever the broker is not on the same host.

The `check_request_redundancy` enables a feature of the Sōzu pulsar connector that is usefull when
receiving a lot of redundant requests. This feature recreates a
[Sōzu state](https://docs.rs/sozu-command-lib/latest/sozu_command_lib/state/struct.ConfigState.html)
by feeding it with the requests to forward. Thus, the pulsar connector keeps track of the proxy's state,
and can check wether incoming requests are redundant with it.

```toml
check_request_redundancy = true
```

## How to run

```
cargo run -- --config ../config.toml
```
