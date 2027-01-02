# Sōzu Pulsar Connector

This little library provides a connector between
[Pulsar](https://pulsar.apache.org/), a messaging platform,
and [Sōzu](https://github.com/sozu-proxy/sozu), a reverse proxy.

It subscribes to a pulsar topic, consumes Sōzu
[Request](https://docs.rs/sozu-command-lib/2.3.8/sozu_command_lib/proto/command/struct.Request.html)s,
batches them in a file, and send them to the Sōzu main process for execution.

The current branch targets Sōzu 2.3.8, with the `sozu-command-lib` and the
`sozu-client` of this repository, and requires Rust 1.98.0 or newer.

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
# HELP pulsar_connector_request_emitted Number of request emitted by the pulsar connector
# TYPE pulsar_connector_request_emitted counter
pulsar_connector_request_emitted{kind="AddBackend"} 1340
pulsar_connector_request_emitted{kind="AddCluster"} 670
pulsar_connector_request_emitted{kind="AddHttpFrontend"} 670
pulsar_connector_request_emitted{kind="AddHttpListener"} 1
pulsar_connector_request_emitted{kind="LoadState"} 5
```

`http_access_requests_count` and `http_access_requests_duration` are the number
of requests that this HTTP server answered and the time they took, in
microseconds, for each method and status.

The address of this server is `listening-address` in `config.toml`.

## Configure

Copy the `example.config.toml` to be a `config.toml`:

```
cp example.config.toml config.toml
```

Tune the values to match the credentials of your pulsar broker, and to link to your Sōzu instance.

Without `--config`, the connector looks for a file named `config.toml` in these
directories: `/usr/share/sozu-pulsar-connector`, `/etc/sozu-pulsar-connector`,
`$HOME/.config/sozu-pulsar-connector`, `$HOME/.local/share/sozu-pulsar-connector`
and the working directory. It reads every one that exists, in this order, and
merges them: a key of a later file replaces the same key of an earlier one. With
`--config`, it reads that file only.

### Redundant requests

`deduplicate`, in the section `[sozu]`, is required:

```toml
[sozu]
deduplicate = true
```

With `true`, the connector applies each request to a
[Sōzu state](https://docs.rs/sozu-command-lib/latest/sozu_command_lib/state/struct.ConfigState.html)
of its own, and leaves out of the batch the ones that add a frontend or a
listener that this state already holds. The state starts empty with the connector,
and again when Sōzu restarts: it knows the requests received since then, and not
what Sōzu had before. So a removal, or a change to something that the state does
not know, always goes to Sōzu. The state does not know either what another client
of the command socket changes: when one removes a frontend that the connector had
sent, a message that adds it again is left out. With `false`, every request goes
to Sōzu.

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

## How to run

```
cargo run -- --config config.toml
```

A `sozu` binary with the feature `connector-pulsar` runs the same connector. A
default build from source has it, and so do the published packages of Sōzu with
aws-lc-rs, the Docker image for example:

```
sozu -c /etc/sozu/config.toml connector pulsar -n /etc/sozu/connector/pulsar.toml
```

There, `-c` is the configuration of Sōzu. It says where the connector logs and
from which level, with `log_target` and `log_level`. The command socket still
comes from `configuration`, in the section `[sozu]` of the connector's file: name
the same configuration of Sōzu in both.
See [`doc/configure_cli.md`](../../../doc/configure_cli.md#apply-requests-from-a-topic).
