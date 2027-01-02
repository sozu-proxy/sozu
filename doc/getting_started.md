# Getting started

## Setting up Rust

Make sure to have the latest stable version of `Rust` installed.
We recommend using [rustup][ru] for that.

After you did that, `Rust` should be fully installed.

## Setting up Sōzu

### Install

`sozu` is published on [crates.io][cr].

To install them, you only have to do `cargo install sozu`. This builds the default
`crypto-aws-lc-rs` provider, which needs `protoc` and a C compiler; see
[Choosing a crypto provider](#choosing-a-crypto-provider) for the ring build.

They will be built and available in the `~/.cargo/bin` folder.

### Build from source

Build the sozu executable and command line:

`cd crates/bin && cargo build --release --locked`

> The `--release` parameter informs cargo to compile sozu with optimizations turned on.
> Only use `--release` to make a production version.
>
> The `--locked` flag tells cargo to stick to dependency versions as specified in `Cargo.lock`
> and thus prevent dependency breaks.

### Run on NixOS

Sōzu is packaged in [nixpkgs][nx]; the latest release is in the
`nixos-unstable` channel.

Try it without installing:

```bash
nix-shell -p sozu --run "sozu --version"
```

Install it into your user profile:

```bash
nix profile install nixpkgs#sozu
```

Or add it to a NixOS system configuration:

```nix
environment.systemPackages = [ pkgs.sozu ];
```

> The upstream derivation is currently marked `broken` on non-`x86_64`
> platforms. Run Sōzu on an x86_64 NixOS host or build from source.
>
> The derivation does not ship a `services.sozu` NixOS module. To run
> Sōzu as a daemon, write a `systemd.services.sozu` unit pointing at your
> `config.toml`; see the [configuration reference](./configure.md).

### Cargo features

The Cargo features published by the workspace tune behaviour and select the
TLS crypto provider. Crypto-provider selection is documented in detail under
[Choosing a crypto provider](#choosing-a-crypto-provider) below; the four
providers (`crypto-ring`, `crypto-aws-lc-rs`, `crypto-openssl`, `fips`) are
mutually exclusive at runtime via the precedence chain in
`crates/proto/src/crypto.rs::default_provider()`.

| Feature | Crate(s) | Effect |
|---------|----------|--------|
| `jemallocator` (default) | `bin` | jemalloc as the global allocator. Never linked on FreeBSD and NetBSD, whose own allocator is jemalloc. |
| `tolerant-http1-parser` | `lib`, `bin` | Relaxes H1 parsing via `kawa/tolerant-parsing`. |
| `simd` (default of `bin`) | `lib`, `bin` | Enables `kawa/simd`: the H1 parser scans a head 16 bytes at a time, with SSE4.2 on an `x86_64` processor that has it and with NEON on `aarch64`. Sōzu asks the processor when it runs, so it needs no `RUSTFLAGS`, and one binary runs on every `x86_64` processor: those without SSE4.2 scan byte by byte. On another architecture the feature changes nothing. `sozu --version` says [what is in the binary and what this processor runs](#what-is-in-a-binary). |
| `splice` | `lib`, `bin` | Linux-only zero-copy TCP forwarding via `splice(2)`. Default 64 KiB kernel-pipe per session per direction; tunable via `splice_pipe_capacity_bytes` (clamped at `/proc/sys/fs/pipe-max-size`). Applies to `Protocol::TCP` listeners only. |
| `connector-pki`, `connector-pulsar`, `exporter-prometheus`, `exporter-pulsar` (default) | `bin` | Each one adds the command of its name to `sozu`: `sozu connector pki`, for example. They link tokio, and AWS-LC whatever the crypto provider is. Nothing of them runs until the command is started. See [Run a companion connector](configure_cli.md#run-a-companion-connector). |
| `connector-acme` | `bin` | Adds `sozu connector acme`, which [obtains certificates from an ACME server](configure_cli.md#obtain-certificates-from-an-acme-server) and loads them into Sōzu. It links tokio and AWS-LC, as the features above. The published packages do not have it. |
| `connector-http`, `connector-admin` | `bin` | The features of the two connectors to come. Today each adds `sozu connector issuer`, which [signs the tokens of the HTTP and admin connectors to come](configure_cli.md#sign-the-tokens-of-the-http-and-admin-connectors), and `sozu connector token`, which reads one or makes one that does less. They link AWS-LC, and no tokio. The published packages do not have them. |
| `tui` | `bin` | Adds [`sozu top`](sozu-top.md), the live operator TUI. |
| `opentelemetry` | `lib`, `bin` | Forwards the W3C `traceparent` header and writes the trace ids in the access log. It exports nothing: see [OpenTelemetry traceparent passthrough](configure.md#opentelemetry-traceparent-passthrough). |
| `logs-debug` | all | Compiles in `DEBUG` logs (release strips them otherwise). |
| `logs-trace` | all | Compiles in `TRACE` logs (release strips them otherwise). |
| `e2e-hooks` | `lib` | Test-injection APIs — never enable in production builds. |

The authoritative list per crate lives in the per-crate `Cargo.toml`
(`crates/lib/Cargo.toml`, `crates/bin/Cargo.toml`, `crates/command/Cargo.toml`); `cargo build
--all-features --locked` succeeds across the workspace today.

## HTTP/2 support

Sōzu supports HTTP/2 out of the box, with no additional configuration needed for most
use cases.

**Frontend (client → Sōzu):** HTTP/2 is automatically available on all HTTPS listeners.
Clients negotiate the protocol during the TLS handshake via ALPN. To disable HTTP/2
on a specific listener, set `alpn_protocols = ["http/1.1"]`.

**Backend (Sōzu → server):** By default, Sōzu speaks HTTP/1.1 to backends. To use
cleartext HTTP/2 (h2c) for backend connections, set `http2 = true` on the cluster:

```toml
[clusters.MyCluster]
protocol = "http"
http2 = true
frontends = [
  { address = "0.0.0.0:8443", hostname = "app.example.com", certificate = "cert.pem", key = "key.pem", certificate_chain = "chain.pem" }
]
backends = [
  { address = "127.0.0.1:8080" }
]
```

Make sure `buffer_size` is at least **16393** (16384 max H2 frame + 9 byte header) in
the global configuration section.

You can also toggle HTTP/2 at runtime using the CLI:

```bash
sozu cluster h2 enable --id MyCluster
sozu cluster h2 disable --id MyCluster
```

**Security:** Sōzu includes built-in flood detection for HTTP/2 connections, protecting
against Rapid Reset (CVE-2023-44487), CONTINUATION flood (CVE-2024-27316), and other
protocol abuse vectors. Thresholds are configurable per-listener — see the
[configuration reference](./configure.md#h2-flood-detection-thresholds) for details.

**Priorities:** Sōzu implements RFC 9218 Extensible Priorities. Streams with the
`priority` header (`u=N, i` format) are scheduled by urgency level, ensuring
higher-priority responses are sent first.

See the [configuration reference](./configure.md) for all HTTP/2 options, or the
[H2 Mux Internals](./h2_mux_internals.md) for developer-facing implementation details.

### Choosing a crypto provider

Sōzu uses [Rustls](https://github.com/rustls/rustls) for TLS and supports multiple cryptographic backends, selected at compile time via feature flags. Only one provider is used at runtime: when several provider features are compiled in, the precedence chain `fips > ring > aws-lc-rs > openssl` selects one.

| Feature | Backend | Notes |
|---------|---------|-------|
| `crypto-aws-lc-rs` (default) | [AWS-LC](https://github.com/aws/aws-lc-rs) | Post-quantum hybrid key exchange (`X25519MLKEM768`, `SecP384r1MLKEM1024`). Needs a C compiler: `aws-lc-sys` builds a non-FIPS AWS-LC with the `cc` crate and pregenerated bindings, so neither `cmake` nor bindgen is required; `cmake` remains its fallback (for instance under `AWS_LC_SYS_CMAKE_BUILDER=1`) |
| `crypto-ring` | [ring](https://github.com/briansmith/ring) | No post-quantum group. Needs a C compiler |
| `crypto-openssl` | [OpenSSL](https://www.openssl.org/) (via rustls-openssl) | Uses the system OpenSSL. Requires OpenSSL dev headers |
| `fips` | AWS-LC in FIPS mode | FIPS 140-3 compliance. Requires `cmake`, Go and Perl. To build from source: no release after 2.3.8 publishes it ([#2195](https://github.com/sozu-proxy/sozu/issues/2195)) |

```bash
# Default build (AWS-LC, post-quantum hybrid key exchange)
cd crates/bin && cargo build --release --locked

# ring instead of AWS-LC: replace the default provider, keep the allocator
cd crates/bin && cargo build --release --locked --no-default-features --features jemallocator,simd,crypto-ring

# OpenSSL backend
cd crates/bin && cargo build --release --locked --no-default-features --features simd,crypto-openssl

# FIPS 140-3 compliance (aws-lc-rs in FIPS mode)
cd crates/bin && cargo build --release --locked --no-default-features --features simd,fips
```

> `--no-default-features` also leaves out the `jemallocator` allocator and `simd`,
> the vector scan of HTTP/1 heads. Name again those you want: the ring command above
> keeps both, the OpenSSL and FIPS ones keep `simd` alone and use the allocator of the
> system.
>
> It leaves out the connector and exporter commands too. Add those you want,
> `connector-pki` for example: each one links AWS-LC, also beside ring or OpenSSL.
> The published packages with `crypto-aws-lc-rs` have the four, and those with ring
> or OpenSSL have none.
>
> `--features crypto-ring` without `--no-default-features` also yields a ring
> binary, because the precedence chain ranks ring above the default aws-lc-rs,
> but it still compiles AWS-LC. Use `--no-default-features` to leave it out.
>
> `aws-lc-sys` (and `aws-lc-fips-sys` for `fips`) links a system AWS-LC instead
> of building its vendored copy when `OPENSSL_DIR`, `OPENSSL_INCLUDE_DIR` /
> `OPENSSL_LIB_DIR` or pkg-config expose an install that passes its probe. For a
> build that always carries the AWS-LC of the locked crate version, as the
> release workflow, the Dockerfile and the RPM and Arch packages do, set
> `AWS_LC_SYS_USE_SYSTEM=0` (`AWS_LC_FIPS_SYS_USE_SYSTEM=0` for `fips`). They also
> set `LIBZ_SYS_STATIC=1`, which does the same for the zlib of the Pulsar commands.
>
> CI builds and tests Sōzu on Linux only. The code has branches for FreeBSD,
> NetBSD, OpenBSD and macOS, which nobody runs for the project. On 2026-12-24,
> `cargo check` with the `crypto-ring` provider and without the connector and
> exporter commands, run on Linux, found no error for
> `x86_64-unknown-freebsd`, `x86_64-unknown-netbsd` and `x86_64-apple-darwin`. It
> does not link and it runs no test, so you may still have to fix the build.
>
> On FreeBSD and NetBSD the bundled jemalloc is never linked, even with the
> default feature set: the `jemallocator` Cargo dep is filtered out at the
> manifest level on those targets because libc already provides jemalloc as
> the system `malloc(3)` (FreeBSD 7.0+, NetBSD 5.0+). Sōzu defers to the
> system allocator there, and the `--version` banner reports `-jemallocator`
> to reflect the actual link graph.
>
> Tune libc's jemalloc through the standard `MALLOC_CONF` environment
> variable. A few worked examples relevant to a reverse proxy:
>
> ```sh
> # Hardening: zero freed regions, abort on OOM, fail-fast on bad config.
> MALLOC_CONF="junk:true,abort_conf:true,confirm_conf:true,xmalloc:true"
>
> # Background purging threads + arena count matched to worker count.
> MALLOC_CONF="background_thread:true,narenas:4"
>
> # Faster purging of dirty/muzzy pages on memory-tight hosts (defaults are
> # 10 s = 10000 ms).
> MALLOC_CONF="dirty_decay_ms:1000,muzzy_decay_ms:1000"
>
> # Opt-in heap profiling, dump on SIGPROF or `mallctl prof.dump`.
> # Requires libc jemalloc built with `--enable-prof` (FreeBSD/NetBSD
> # default-on; check `man malloc.conf(5)` / `man jemalloc(3)`).
> MALLOC_CONF="prof:true,prof_active:false,prof_prefix:/tmp/jeprof,lg_prof_sample:19"
>
> # Print stats on exit (debugging only — high overhead).
> MALLOC_CONF="stats_print:true"
> ```
>
> NetBSD honours the same option names as FreeBSD; both follow the upstream
> jemalloc 5.x grammar (`man malloc.conf(5)` on FreeBSD, `man jemalloc(3)`
> on NetBSD).

### What is in a binary

`sozu --version` prints the version, then two lines:

```text
+jemallocator -crypto-ring +crypto-aws-lc-rs … +simd …
HTTP/1 scan on this processor: sse4.2
```

The first one names every Cargo feature, `+` when it is in the binary and `-` when it is
not. `simd` is `-` on a target for which Sōzu has no vector scan, and `jemallocator` on
FreeBSD and NetBSD. Of the crypto providers, only the one that Sōzu uses has `+`, and `fips`
has it together with `crypto-aws-lc-rs`: a build with ring on top of the default says
`-crypto-aws-lc-rs` and still links AWS-LC, as does a ring build with a connector or exporter
command. The second one says what the processor that runs the command makes of
`simd`: `sse4.2`, `neon`, or `scalar` for a scan byte by byte. `+simd` with `scalar` is a
processor without SSE4.2, or a virtual machine that hides it.

[ru]: https://rustup.rs
[cr]: https://crates.io/
[nx]: https://search.nixos.org/packages?channel=unstable&query=sozu
