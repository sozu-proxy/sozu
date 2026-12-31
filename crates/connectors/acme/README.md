# Sōzu acme connector

> This application obtains certificates from an ACME server, renews them and loads them into Sōzu

## Status

The connector is new, and its first version does the following only:

- it proves that you control a domain with a DNS record (the DNS-01 challenge). This is
  the only challenge that gives wildcard certificates, and the ACME server does not have
  to reach Sōzu;
- it adds and removes this record with dynamic updates (RFC 2136) signed with a TSIG key
  (RFC 8945), which BIND, Knot DNS and PowerDNS take.

[Limits](#limits) says what it does not do. Try it with the staging server of Let's
Encrypt first: the example names it.

Building from source requires Rust 1.98.0 and `protoc`. The connector uses the Sōzu 2.3.8 command protocol.

## Configuration

We suggest you rename [`example.config.toml`](./example.config.toml)
to `acme.toml` and put it in `/etc/sozu/connector/`:

```
mkdir -p /etc/sozu/connector/
cp example.config.toml /etc/sozu/connector/acme.toml
```

| Key | Value |
|---|---|
| `listening-address` | address of the metrics server |
| `interval` | time between two checks, which send Sōzu what it lost with a restart or refused, in milliseconds, at least 1 |
| `state-directory` | directory of the private keys and of the certificates, see [Files](#files) |
| `sozu.configuration` | path to the configuration of Sōzu, which gives its command socket |
| `sozu.listener` | address of the HTTPS listener that serves the certificates |
| `acme.directory-url` | URL of the ACME server. There is no default |
| `acme.accept-terms-of-service` | `true` once you have read the terms of service of the ACME server. The connector does not start with `false` |
| `acme.contacts` | optional, how the ACME server can reach you, as `mailto:` URLs. It is sent when the account is created |
| `acme.profile` | optional, the profile of the certificates, `shortlived` for the certificates of six days of Let's Encrypt |
| `acme.ca-file` | optional, the authorities of the HTTPS certificate of the ACME server, in PEM. The default is those of the system |
| `dns.propagation-delay` | time that a change takes to reach every name server of the zone, in seconds, 30 by default and 3600 at most |
| `dns.rfc2136.server` | address and port of the primary name server |
| `dns.rfc2136.zones` | the zones that the key can update. Each domain is in one of them |
| `dns.rfc2136.key-name` | name of the TSIG key |
| `dns.rfc2136.key-algorithm` | `hmac-sha256` by default, or `hmac-sha384` or `hmac-sha512` |
| `dns.rfc2136.secret-file` | path to a file that holds the secret of the key in base64, and nothing else |
| `[[certificates]]` | one section for each certificate: its `name`, for the log and for its file, and its `domains`, in lower case |
| `[sentry]` | optional: fill in its `dsn` or remove it, the connector does not start with the `https://...` of the example |

An error in this file stops the connector. It names the file and the key or the line,
and does not quote the value.

Without `--config`, the connector looks for a file named `config.toml` in these
directories: `/usr/share/sozu-acme-connector`, `/etc/sozu-acme-connector`,
`$HOME/.config/sozu-acme-connector`, `$HOME/.local/share/sozu-acme-connector` and
the working directory. It reads every one that exists, in this order, and merges
them: a key of a later file replaces the same key of an earlier one. With
`--config`, it reads that file only.

### The name server

For BIND, create a key, and let it change the TXT records of the challenges and nothing
else:

```
tsig-keygen -a hmac-sha256 sozu-acme
```

```
key "sozu-acme" {
    algorithm hmac-sha256;
    secret "<the secret>";
};

zone "example.com" {
    type primary;
    file "/var/lib/bind/example.com.zone";
    update-policy {
        grant sozu-acme name _acme-challenge.example.com. TXT;
    };
};
```

Add a `grant` line for each other name: the record of `www.example.com` is
`_acme-challenge.www.example.com`. A wildcard uses the name of its parent: the record of
`*.example.com` is `_acme-challenge.example.com`.

Then write the secret, without the quotes, in the file that `secret-file` names. The
connector refuses a file that every account can read:

```
install -m 600 /dev/null /etc/sozu/connector/acme-tsig.secret
editor /etc/sozu/connector/acme-tsig.secret
```

The updates go over TCP. The clocks of both machines have to agree within five minutes.

`propagation-delay` is a fixed wait between the update and the check of the ACME server,
which asks any name server of the zone. Set it to more than the time that your secondary
servers take to get a change. The connector does not ask them.

## Files

`state-directory` holds one directory for each ACME server, because an account and a
certificate of the staging server are worth nothing in production:

```
/var/lib/sozu-acme/
└── acme-v02.api.letsencrypt.org_directory/
    ├── account.json          the private key of the ACME account
    ├── certificates/
    │   └── example.pem       the last certificate that Sōzu accepted
    └── obtained/
        └── example.pem       a new certificate, until Sōzu accepts it
```

The file of a certificate holds its private key, then its chain.

The connector creates the directories with the mode 0700 and the files with the mode
0600. It writes a file whole under another name, then renames it. When the mode of one of
them gives a right to the group or to the other accounts, the connector does not start,
and the error says which one to change. It looks at those of every ACME server, the ones
that it does not use any more too.

A certificate that cannot be read, whatever is in its file, is ordered again. The log has
an error with the path. With an `account.json` that cannot be read, the connector still
loads the certificates, but each order fails until you repair the file or remove it. The
connector creates another account when there is none.

Back this directory up if you want to keep the account. Without it, the connector creates
another account and orders every certificate again, which the limits of the ACME server
count.

## What it does

- When it starts, the connector loads into Sōzu the certificates of the state directory
  that are still valid. It orders those that are missing, that are over, or that do not
  have every domain of the configuration.
- It renews a certificate when two thirds of its lifetime are over: 30 days before the
  end of a certificate of 90 days, 2 days before the end of one of 6 days.
- It orders the certificates one at a time. `example.com` and `*.example.com` can be in
  the same one.
- It gives Sōzu a new certificate as soon as it has it, in place of the former one, with
  the same orders as [`sozu-pki-connector`](../pki/). When Sōzu refuses to replace the
  former one, for example because another client removed the last certificate of the
  listener, the connector adds the new one at once, then removes the former one.
- It keeps the former certificate on disk until Sōzu accepts the new one. While Sōzu
  refuses the new one, the connector sends three orders at each check: replace the former
  one, add the new one, add the former one. It logs an error for each of the first two.
  The third changes nothing when Sōzu still has the former one. The first check after a
  start, of Sōzu or of the connector, has nothing to replace, and without a former one the
  only order is to add the new one. If Sōzu does not answer, the new one waits for it.
- It removes the DNS records of an order when the order ends, whatever its end, and
  before it stops. If a removal fails, it logs an error with the name of the record,
  which you can then remove by hand. A connector that is killed leaves the records of its
  order.
- When Sōzu restarts, it loads every certificate again at the next check. Until then,
  HTTPS clients are served the default certificate of Sōzu. To avoid it, have Sōzu save
  its state (`saved_state` and `automatic_state_save`).
- It does not see that another client of the command socket removed a certificate. Sōzu
  has one again after the renewal, or when Sōzu or the connector restarts.

When an order fails, the certificate that Sōzu has stays there. The connector logs an
error with the domains, the cause and the time before the next order. This time is drawn
at random between half of a limit and this limit, which is ten minutes after the first
failure and doubles at each one, up to six hours. When the ACME server asks for a longer
time (`Retry-After`), the connector waits for that time, one day at most.

A certificate that you remove from the configuration stays in Sōzu until Sōzu restarts,
and so does the one of the former ACME server when you change `directory-url`. Sōzu
serves the certificate of a domain that expires last. To remove one, find its fingerprint
with `sozu --config <file> certificate list`, then run
`sozu --config <file> certificate remove --address <listener> --fingerprint <hex>`.

## Metrics

The connector serves `/metrics`, in the Prometheus format, on `listening-address`.

| Metric | Meaning |
|---|---|
| `proxy_manager_acme_orders{outcome}` | orders that ended, by `outcome`: `success` or `failure` |
| `proxy_manager_acme_certificate_not_after{name}` | when the last certificate obtained ends, in seconds since the Unix epoch |
| `proxy_manager_certificate_request_emitted{kind}` | orders that Sōzu accepted |
| `proxy_manager_certificate_request_emitted_error{kind}` | orders that Sōzu refused |

Set an alert on `proxy_manager_acme_certificate_not_after - time()`: with a value under a
quarter of the lifetime of your certificates, a renewal has failed for some time. Set
another one on the increase of `proxy_manager_certificate_request_emitted_error`: Sōzu
does not serve a certificate that it refuses.

`/healthz`, `/livez`, `/readyz` and `/status` answer `200` while the connector runs. They
say nothing of the certificates.

## Usage

A `sozu` binary with the feature `connector-acme` runs the connector. This feature is not
in a default build, nor in the published packages of Sōzu:

```
cargo build -p sozu --release --locked --features connector-acme
sozu -c /etc/sozu/config.toml connector acme -n /etc/sozu/connector/acme.toml
```

There, `-c` is the configuration of Sōzu. It says where the connector logs and
from which level, with `log_target` and `log_level`: there is no `-v`, and debug and
trace lines are never written, whatever `log_level` is. The command socket still
comes from `configuration`, in the section `[sozu]` of the connector's file: name
the same configuration of Sōzu in both.
See [`doc/configure_cli.md`](../../../doc/configure_cli.md#run-a-companion-connector).

The crate has a program of its own too, which logs to its standard output:

```
cargo build -p sozu-acme-connector --release --locked
sozu-acme-connector -vv -c /etc/sozu/connector/acme.toml
```

## Limits

- DNS-01 is the only challenge, and RFC 2136 the only way to change a zone. For another
  DNS service, implement the trait `Provider` (`src/svc/provider/mod.rs`).
- A `CNAME` at `_acme-challenge`, which delegates the challenge to another zone, is not
  followed: the connector always updates the name of the domain itself.
- `propagation-delay` is a fixed time. The connector does not ask the name servers
  whether they have the record.
- An ACME server that asks for an external account (`externalAccountBinding`), as ZeroSSL
  and Google Trust Services do, is not supported.
- The date of a renewal comes from the certificate alone. The connector does not read the
  one that the ACME server can suggest (RFC 9773), so it does not learn that a certificate
  is about to be revoked.
- The connector does not go through an HTTP proxy to reach the ACME server.
- One connector runs for one state directory. Two of them would order every certificate
  twice, and nothing prevents it.
- The connector does not revoke certificates, and does not replace the key of its account.

## License

See the [`LICENSE`](./LICENSE) file

## Getting in touch

- Twitter: [`@FlorentinDUBOIS`](https://twitter.com/FlorentinDUBOIS)
