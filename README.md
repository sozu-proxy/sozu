# [Sōzu](https://www.sozu.io/)

**Sōzu** is a lightweight, fast, always-up reverse proxy server.

## Why use Sōzu?

- **Hot configurable:** Sōzu can receive configuration changes at runtime, through secure unix sockets, without having to reload.
- **Upgrades without restarting:** Sōzu is always-up, meaning it upgrades itself *while still processing requests*.
- **Handles SSL:** Sōzu works as a TLS endpoint, so your backend servers can focus on what they do best. Multiple cryptographic backends are supported at compile time: [AWS-LC](https://github.com/aws/aws-lc-rs) (default, with post-quantum hybrid key exchange, X25519MLKEM768 and SecP384r1MLKEM1024, and a FIPS 140-3 option), [ring](https://github.com/briansmith/ring), and [OpenSSL](https://www.openssl.org/).
- **Protects your network:** Sōzu protect backends by shielding them behind the reverse proxy, limiting direct network access. Sōzu uses Rust, a language primed for memory safety. And even if a worker is exploited, Sōzu workers are sandboxed.
- **Optimize performance:** Sōzu makes the most of Rust's capacity to avoid useless copying and memory usage.
   Two key dependencies have been optimized in this way:
   - [Kawa](./crates/kawa/README.md) is a generic HTTP representation library that parses and translates HTTP messages with zero copy
   - [Rustls](https://github.com/rustls/rustls) is a TLS library that encrypts/decrypts TLS traffic with as little intermediate memory usage as it gets
- **Live operator TUI:** `sozu top` (build with `--features tui`) is a btop/htop-style live dashboard over the existing command socket — sparklines, sortable cluster + backend tables, H2 flood-mitigation counters, and a colour-coded event tail in a single screen. See [`doc/sozu-top.md`](doc/sozu-top.md).

To get started check out our [documentation](./doc/README.md) !

## Installation

- **Pre-built binaries** for Linux are attached to every tagged release on the [GitHub Releases page](https://github.com/sozu-proxy/sozu/releases). 8 tarballs cover the cross-product of:

  - **target** (3 published, 4 supported from source): `x86_64-unknown-linux-{gnu,musl}` and `aarch64-unknown-linux-gnu`. `aarch64-unknown-linux-musl` builds from source but is **not** in the prebuilt matrix — `jemalloc-sys 0.5.4`'s cross-compile probe cannot link its atomics tests against the `musl-tools` wrapper on the arm64 runner; build from source against a real `aarch64-linux-musl-gcc` toolchain (Alpine, musl-cross-make, etc.) if you need that combination.
  - **crypto provider feature** (2-3 per target):
    - `crypto-aws-lc-rs` (default — post-quantum capable, AWS-LC backend, all 3 published targets)
    - `crypto-ring` (ring backend, all 3 published targets)
    - `crypto-openssl` (system OpenSSL backend, gnu targets only)

    `fips` (aws-lc-rs in FIPS mode, no SLA per project policy) is to [build from source](doc/getting_started.md#choosing-a-crypto-provider). Its archives, which the releases up to 2.3.8 have, are held pending a legal opinion on a licence: see [#2195](https://github.com/sozu-proxy/sozu/issues/2195).

  Tarball names follow `sozu-<VERSION>-<TARGET>-<PROVIDER>.tar.gz`. Each release also carries a `SHA256SUMS` file covering all the tarballs, a sigstore keyless signature pair (`SHA256SUMS.sig` + `SHA256SUMS.pem`), and SLSA build-provenance attestations.

  ```sh
  # Pick the (target, provider) combination you need. The default for
  # operators who don't have a specific compliance constraint is
  # crypto-aws-lc-rs on linux-gnu.
  TARGET=x86_64-unknown-linux-gnu
  PROVIDER=crypto-aws-lc-rs

  curl -LO https://github.com/sozu-proxy/sozu/releases/download/<VERSION>/sozu-<VERSION>-${TARGET}-${PROVIDER}.tar.gz
  curl -LO https://github.com/sozu-proxy/sozu/releases/download/<VERSION>/SHA256SUMS
  curl -LO https://github.com/sozu-proxy/sozu/releases/download/<VERSION>/SHA256SUMS.sig
  curl -LO https://github.com/sozu-proxy/sozu/releases/download/<VERSION>/SHA256SUMS.pem

  # Verify the signature was produced by this repository's release workflow.
  # Requires cosign >= 2.4.1 (GHSA-whqx-f9j3-ch6m).
  cosign verify-blob \
    --certificate SHA256SUMS.pem \
    --signature SHA256SUMS.sig \
    --certificate-identity-regexp '^https://github\.com/sozu-proxy/sozu/\.github/workflows/release\.yml@refs/tags/[0-9]+\.[0-9]+\.[0-9]+(-rc\.[0-9]+)?$' \
    --certificate-oidc-issuer https://token.actions.githubusercontent.com \
    --certificate-github-workflow-repository sozu-proxy/sozu \
    --certificate-github-workflow-ref refs/tags/<VERSION> \
    SHA256SUMS

  # Verify the tarball matches the signed sums:
  sha256sum -c SHA256SUMS --ignore-missing
  tar -xzf sozu-<VERSION>-${TARGET}-${PROVIDER}.tar.gz
  ```

  Each tarball has the licence texts of what its binary links in `THIRD-PARTY-LICENSES.txt`. The Docker image has them in `/usr/share/licenses/sozu/`.

  Build provenance can be inspected with `gh attestation verify sozu-<VERSION>-<TARGET>-<PROVIDER>.tar.gz --owner sozu-proxy`. Pre-release tags (`X.Y.Z-rc.N`) are published as GitHub pre-releases.

- **Docker** images are published to [Docker Hub](https://hub.docker.com/r/clevercloud/sozu/) for every tagged release as `clevercloud/sozu:<VERSION>` and `clevercloud/sozu:latest` (stable tags only).

  **Note on Docker images vs. signed tarballs.** `clevercloud/sozu:<VERSION>` is built from source by the same release workflow (`.github/workflows/release.yml`) but inside a builder stage based on the official `rust:1.98.0-alpine3.23` image, pinned by digest: the same Rust release as the `dtolnay/rust-toolchain@1.98.0` pin used for the Linux tarballs, but a different build environment. The image binary is statically linked against musl libc and is **not** byte-equivalent to either the `gnu` or `musl` tarballs verified by the cosign-signed `SHA256SUMS`. SLSA build provenance currently covers the tarballs only. If you need the cosign-attested binary, extract `sozu-<VERSION>-x86_64-unknown-linux-musl.tar.gz` and run `sozu` directly. A from-tarball Docker image is tracked as a follow-up.

- **From source.** See [`doc/getting_started.md`](./doc/getting_started.md) for compilation prerequisites (`protoc`, a C compiler, Rust toolchain pinned via `rust-toolchain`).

**Crypto provider.** Every build of this tree defaults to `crypto-aws-lc-rs` (AWS-LC, with post-quantum hybrid key exchange, `X25519MLKEM768` and `SecP384r1MLKEM1024`), and each has a ring opt-out:

| Build | Default | ring instead |
|---|---|---|
| Source (`cargo build -p sozu`, `cargo install sozu`) | `crypto-aws-lc-rs` | `--no-default-features --features jemallocator,simd,crypto-ring` |
| Prebuilt tarballs | the `-crypto-aws-lc-rs` tarball is the recommended one; ring and OpenSSL ones are published too | download the `-crypto-ring` tarball |
| Docker image (`Dockerfile`, `clevercloud/sozu`) | `CRYPTO_PROVIDER=crypto-aws-lc-rs` | `docker build --build-arg CRYPTO_PROVIDER=crypto-ring .` |
| RPM (`os-build/linux-rpm/sozu.spec`) | `%bcond crypto_aws_lc_rs 1` | `rpmbuild --without crypto_aws_lc_rs --with crypto_ring` |
| Arch (`os-build/archlinux/PKGBUILD`) | `_crypto_provider='crypto-aws-lc-rs'` | set `_crypto_provider='crypto-ring'` |

**Connector and exporter commands.** `sozu connector pki`, `sozu connector pulsar`, `sozu exporter prometheus` and `sozu exporter pulsar` are in every default build of this table, and in the `-crypto-aws-lc-rs` tarballs. The ring and OpenSSL builds do not have them: see [`doc/configure_cli.md`](doc/configure_cli.md#run-a-companion-connector). `sozu connector acme`, which obtains certificates from Let's Encrypt or from another ACME server, is in none of these builds: add `--features connector-acme` to a build from source. Nor is `sozu connector issuer`, which [signs the tokens of the HTTP and admin connectors to come](doc/configure_cli.md#sign-the-tokens-of-the-http-and-admin-connectors), nor `sozu connector token`, which reads one or makes one that does less (`connector-http` or `connector-admin`).

## Quickstart

Once the prerequisites (`protoc`, Rust 1.98.0 via the pinned `rust-toolchain`) are installed, building and starting Sōzu takes two commands:

```sh
cargo build -p sozu --release --locked
target/release/sozu start -c crates/bin/config.toml
```

`crates/bin/config.toml` is the in-tree sample config — copy it next to your TLS certs and edit listener/cluster blocks before going to production. The live operator dashboard is available with `cargo build -p sozu --release --locked --features tui` then `target/release/sozu top`. Configuration reference: [`doc/configure.md`](./doc/configure.md).

## Exploring the source

The Cargo workspace keeps every crate under `crates/` (Rust 2024 edition, MSRV 1.98.0, except `kawa`: edition 2021, MSRV 1.80.0):

- `crates/lib/`: the `sozu-lib` reverse proxy library, to build a proxy on. It gives the next two crates one name, and holds the examples and the benchmarks.
- `crates/proto/`: `sozu-proto`, the core of a worker: the HTTP/1.1 (Kawa) and HTTP/2 multiplexer, TCP, UDP, and TLS protocols, routing, per-IP rate limiting, metrics, and the buffer pool. It opens no socket.
- `crates/runtime-mio/`: `sozu-runtime-mio`, what production runs that core on: the single-threaded mio event loop and the sockets.
- `crates/bin/`: the `sozu` binary wraps the library in a master/worker supervisor, exposes the unix command socket, orchestrates hot reconfiguration and zero-downtime upgrades, and ships the optional `sozu top` TUI behind the `tui` feature.
- `crates/command/`: the `sozu-command-lib` ships the protobuf IPC schema, configuration parser, replicated state, length-prefixed channels, and SCM FD-passing helpers used by both `lib` and `bin`.
- `crates/client/`: `sozu-client`, an async client for the command socket, which the connectors are built on.
- `crates/connectors/contract/`: `sozu-connector-contract`, what the HTTP and admin connectors to come will share: who may do what (Biscuit tokens), the JSON of their APIs, and nothing that runs by itself.
- `crates/connectors/issuer/`: `sozu-connector-issuer`, which signs the tokens and the certificates that these two connectors will accept. The features `connector-http` and `connector-admin` of `crates/bin/`, off by default, each add it to `sozu`.
- `crates/connectors/{acme,pki,prometheus,pulsar}/`: the companion connectors, for certificates from an ACME server, filesystem certificate loading, metrics over HTTP and Pulsar-driven hot reload. The features `connector-pki` and `connector-pulsar` of `crates/bin/`, on by default, and `connector-acme`, off by default, run those of their name [from the `sozu` binary](doc/configure_cli.md#run-a-companion-connector), and `exporter-prometheus`, on by default too, [the one for the metrics](doc/configure_cli.md#serve-the-metrics-to-prometheus).
- `crates/kawa/`: `kawa`, the zero-copy representation of HTTP messages, with the HTTP/1.1 parser, that `sozu-proto` parses and forwards with.
- `crates/poule/`: `poule`, the buffer pool `sozu-proto` wraps.
- `crates/testing/e2e/`: the `sozu-e2e` integration harness spawns real workers plus mock clients and backends to exercise the H1, H2, TLS, PROXY-protocol, command-channel hardening, and listener/upgrade hot-reconfig paths.
- `crates/testing/sim/`: the `sozu-sim` test-only crate (`publish = false`) hosts the deterministic simulations, driven by moonpool. Only `sozu-runtime-moonpool` and `sozu-differential` depend on it, so moonpool enters neither `lib` nor `bin`. `doc/testing.md` lists what they cover.
- `crates/runtime-moonpool/`: `sozu-runtime-moonpool`, a second runtime for a worker, for tests only (`publish = false`): moonpool stands where mio does in production.
- `crates/testing/differential/`: the `sozu-differential` test-only crate (`publish = false`) plays the same traffic through a worker on mio and through one on moonpool, and compares what comes out.

The `crates/testing/fuzz/` crate (seven targets, `fuzz_frame_parser` and `fuzz_kawa_h1` among them) lives outside the Cargo workspace and is built from the repository root with `cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz <target>`.

HTTP/2 support (frontend and backend) is driven through the multiplexer in `crates/proto/src/protocol/mux/` and TLS ALPN negotiation in `crates/proto/src/protocol/rustls.rs`; the multiplexer includes flood mitigations for CVE-2023-44487 (Rapid Reset), CVE-2024-27316 (CONTINUATION flood), and CVE-2025-8671 (MadeYouReset), plus PING/SETTINGS/priority floods.

## License

Sōzu itself is covered by the GNU Affero General Public License (AGPL) version 3.0 and above. Traffic going through Sōzu doesn't consider Clients and Servers as "covered work" hence don't have to be placed under the same license. A "covered work" in the Licence terms, will consider a service using Sōzu's code, methods or specific algorithms. This service can be a self managed software or an online service. The "covered work" will not consider a specific control plane you could have develop to control or use Sōzu. In simple terms, Sōzu is a Free and Open Source software you can use for both infrastructure and business but in case of a business based on Sōzu (e.g. a Load Balancer product), you should either give back your contributions to the project, or contact Clever Cloud for a specific Business Agreement.

### sozu-lib, sozu-proto, sozu-runtime-mio, sozu

This program is free software: you can redistribute it and/or modify it under
the terms of the GNU Affero General Public License as published by the Free
Software Foundation, version 3.

This program is distributed in the hope that it will be useful, but WITHOUT ANY WARRANTY;
without even the implied warranty of MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.
See the GNU Affero General Public License for more details.

### sozu-command-lib

sozu-command-lib is released under LGPL version 3



Copyright (C) 2015-2026 Clever Cloud
