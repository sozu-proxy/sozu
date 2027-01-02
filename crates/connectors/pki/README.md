# Sōzu pki connector

> This application retrieves pki (public key infrastructure) in a directory and loads them into Sōzu

## Status

The connector is ready for production. [Updates](#updates) says what it does not
catch up on when it starts.

Building from source requires Rust 1.98.0 and `protoc`. The connector uses the Sōzu 2.3.8 command protocol.

## Configuration

We suggest you rename [`example.config.toml`](./example.config.toml)
to `pki.toml` and put it in `/etc/sozu/connector/`:

```
mkdir /etc/sozu
mkdir /etc/sozu/connector/
cp example.config.toml /etc/sozu/connector/pki.toml
```

Set the values. You can set these things:

- watching the pki directory:
    - its path
    - the interval between two checks, in milliseconds, at least 1
- the metrics server's address
- the path to Sōzu's configuration
- the address of the HTTPS listener where Sōzu will load it's certificates
- the `[sentry]` section, which is optional: fill in its `dsn` or remove it, the
  connector does not start with the `https://...` of the example

Without `--config`, the connector looks for a file named `config.toml` in these
directories: `/usr/share/sozu-pki-connector`, `/etc/sozu-pki-connector`,
`$HOME/.config/sozu-pki-connector`, `$HOME/.local/share/sozu-pki-connector` and
the working directory. It reads every one that exists, in this order, and merges
them: a key of a later file replaces the same key of an earlier one. With
`--config`, it reads that file only.

## Updates

At each `interval`, the connector sends Sōzu the certificates that were added,
renewed or deleted in the pki directory since the last check, and those whose
chain or `options.json` changed. A request that Sōzu refuses is sent again at the
next one. When Sōzu refuses to replace a renewed certificate, for example because
another client removed the last certificate of the listener, the connector adds the
new one at once and tries the replacement again at the next check.

A certificate is deleted when its directory is removed, or holds neither the
`.crt` nor the `.key` any more. A directory that has one of them and cannot be
loaded, because a file is missing, cannot be read or is not a certificate, keeps
in Sōzu the certificate it had: a renewal may be writing it. The connector logs
an error with the path and the cause at each check until it can load it, and
goes on with the other directories.

An empty pki directory means that no certificate is wanted: if it becomes empty
while the connector runs, the connector removes from Sōzu every certificate that
it sent. The mount point of a volume that is no longer mounted is empty too. Name
as `pki` a directory inside the volume, not its mount point: when the volume is
not mounted, that directory does not exist, and the connector logs an error and
changes nothing until it is back. A link in the pki directory whose target is gone
counts as a removed directory: its certificate is removed.

The connector forgets what it sent when it stops. Changes made while it is stopped
are not all applied:

- a certificate whose directory was removed stays in Sōzu;
- a renewed certificate is added and the old one stays. Sōzu serves the one that
  expires last;
- a chain that changed under the same certificate is not loaded.

To remove a certificate that stayed, find its fingerprint with
`sozu --config <file> certificate list`, then run
`sozu --config <file> certificate remove --address <listener> --fingerprint <hex>`.

When Sōzu restarted since the last check, the connector sends it every
certificate again, because a Sōzu without a saved state has lost them, and
removes the ones deleted from the directory in the meantime. Until that check,
HTTPS clients are served the default certificate of Sōzu. To avoid it, have
Sōzu save its state (`saved_state` and `automatic_state_save`). With a saved
state, a chain that changed under the same certificate since the last check before
the restart is not loaded.

An `options.json` beside a certificate, a list of TLS versions, has no effect:
the TLS versions are those of the HTTPS listener (`tls_versions` in the
configuration of Sōzu). The connector sends the list with the certificate, and
again when it changes alone, and warns of it each time. If the file cannot be
parsed, the connector logs an error and leaves the list Sōzu was given.

## Metrics

The connector serves `/metrics`, in the Prometheus format, on `listening-address`.
`http_access_requests_count` and `http_access_requests_duration` are the number of
requests that this HTTP server answered and the time they took, in microseconds,
for each method and status.

## Usage

Once you have installed the `sozu-pki-connector` and followed the configuration indication,
you can start it with the following command.

```
sozu-pki-connector -vvv -c /etc/sozu/connector/pki.toml
```

A `sozu` binary with the feature `connector-pki` runs the same connector. A default
build from source has it, and so do the published packages of Sōzu with aws-lc-rs,
the Docker image for example:

```
sozu -c /etc/sozu/config.toml connector pki -n /etc/sozu/connector/pki.toml
```

There, `-c` is the configuration of Sōzu. It says where the connector logs and
from which level, with `log_target` and `log_level`: there is no `-v`, and debug and
trace lines are never written, whatever `log_level` is. The command socket still
comes from `configuration`, in the section `[sozu]` of the connector's file: name
the same configuration of Sōzu in both.
See [`doc/configure_cli.md`](../../../doc/configure_cli.md#run-a-companion-connector).

## License

See the [`LICENSE`](./LICENSE) file

## Getting in touch

- Twitter: [`@FlorentinDUBOIS`](https://twitter.com/FlorentinDUBOIS)
