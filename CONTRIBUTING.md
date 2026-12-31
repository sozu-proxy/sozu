# Contributing to sōzu

Thank you for your interest in sōzu, you're very welcome here!

This is a young project, and things are still a bit in flux, so there are a lot
of opportunities to learn and have a great impact on the project. We marked some
issues as [easy](https://github.com/sozu-proxy/sozu/issues?q=is%3Aissue+is%3Aopen+label%3Aeasy)
for first contributors, please check them out!

## Communication

Most of the discussion around the project happens in the [issues](https://github.com/sozu-proxy/sozu/issues),
so please check the list there.

Everyone who takes part in the project follows the [code of conduct](CODE_OF_CONDUCT.md).

## Navigating the source

The proxy is designed to have a minimal core that you drive through external tooling.
The crates of the Cargo workspace live under `crates/`:

- `crates/proto` is the core of a worker: the parsing, the protocols and the sessions, without a socket nor a system call. `crates/runtime-mio` runs it in production, with the event loop and the sockets.
- `crates/lib` is the library that a program links: these two under one name. Workers are small wrappers around this.
- `crates/bin` is the main executable, providing a master/workers multiprocess architecture and exposing a unix socket to receive configuration changes. It also contains the command-line interface.
- `crates/command` is a library wrapping the communication protocol of the unix socket. You'd typically use it to make tools to drive the proxy.
- `crates/kawa` is the HTTP representation and HTTP/1.1 parser `proto` is built on, and `crates/poule` its buffer pool.
- `crates/testing/e2e` is the integration test harness that spawns real workers plus mock clients and backends.
- `crates/testing/sim` holds the deterministic simulations, `crates/runtime-moonpool` runs a worker on a simulated network, and `crates/testing/differential` compares it with the worker of production. All three are for tests only.
- `crates/client` is an async client for that unix socket, and `crates/connectors/{pki,prometheus,pulsar}` are the applications built on it.

The `crates/testing/fuzz/` crate (cargo-fuzz targets `fuzz_frame_parser`, `fuzz_hpack_decoder`, `fuzz_kawa_h1` and others) lives outside the Cargo workspace and is built from the repository root with `cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz <target>`.

The easiest way to contribute would be to work on the command-line interface (`crates/bin/src/ctl/`) or on external tools
using the `command` library. `lib` can be complex since you need familiarity with
the event loop handling, but the parsers and protocols are well separated. `bin` is
mostly plumbing to handle command-line options, supervise workers, and dispatch
orders from the socket.

## Debugging

If the bug or feature you are exploring is linked to the HTTP or TLS implementation,
you can reuse directly the code of one of the [examples](https://github.com/sozu-proxy/sozu/tree/main/crates/lib/examples),
they allow you to use the proxy without the overhead of the worker system.

Otherwise, the proxy uses the `log` crate and follows the `RUST_LOG` environment
variable convention, so you can precisely trace what happens.

## Testing

Read [`doc/testing.md`](./doc/testing.md) — it is the authoritative guide and describes Sōzu's testing
doctrine (assertion-first, in the style of TigerBeetle's TigerStyle, plus deterministic simulation in the
style of FoundationDB's simulator) and the five test categories (unit, integration/e2e, fuzz, deterministic
simulation, regression guards).

Before opening a pull request, the local validation chain must be green:

```bash
cargo build --all-features --locked
cargo clippy --all-targets --all-features -- -D warnings
cargo +nightly fmt --all -- --check
cargo test --workspace --exclude kawa --locked
cargo test -p kawa --lib --locked  # never in the same command as the proxy
```

Rules every change is expected to follow:

- **Land tests in the same changeset.** A protocol, parser, or otherwise security-sensitive change ships its
  unit + property/simulation + fuzz + e2e coverage in the same pull request — not as a follow-up.
- **Assertion density for state machines.** New sans-io cores, parsers, and state machines carry dense
  `debug_assert!` pre/post-conditions and pair assertions (assert what you expect *and* what you don't), and —
  where applicable — a deterministic simulation harness in the `sozu-sim` crate (`crates/testing/sim/`), driven by
  moonpool. `doc/testing.md`, *Recipe: adding a simulator over another core*, says how, and what it must show to merge.
- **Never panic on network-controlled input** on the release path: turn invalid traffic into a drop + metric +
  contextual log (or the protocol's error response), never an `unwrap`/`panic!`. `debug_assert!` is for
  invariant violations only and compiles out in release.
- **No hardcoded ports in e2e** (allocate via `crates/testing/e2e/src/port_registry.rs`); drain responses with the
  `loop_read_*` / `receive_until_eof` helpers; prefer deadlines / `repeat_until_error_or` over `sleep`; and
  assert *provable* invariants rather than statistical fractions when an input varies between runs.
  `repeat_until_error_or(n, ..)` is a stability check, not a retry — it requires `n` *consecutive*
  clean runs and fails on the first bad trial, so choose `n` for what the test proves
  (`doc/testing.md`), and do not copy a neighbour's.
- **`#[ignore]` must carry a reason string** and only gate an environment dependency or a tracked follow-up —
  it must never hide a failing test. CI rejects a bare `#[ignore]`.
- **Nothing is lost silently.** CI compares every pull request with the tests, assertions and public names that
  `main` had on 2026-12-23 ([`doc/parity-matrix.md`](./doc/parity-matrix.md)). Moving code needs one line; changing
  an existing assertion or removing a configuration key, a metric or a test needs a declaration that a maintainer
  accepted (`doc/testing.md`, *Parity with the initial state*). The check prints what to write.
- **The whole matrix runs in the merge queue, not on the pull request.** A pull request gets one cell of it and the
  cheap jobs (`doc/testing.md`, *What CI runs, and when*). If the queue takes yours out, read its `merge_group` run.
- **Docs are code:** a change to a public metric, config key, or CLI flag updates its documentation in the same
  changeset.

## Copyright assignment

We ([Clever Cloud](https://www.clever-cloud.com)) will ask you to sign a
[copyright assignment agreement](https://gist.github.com/Geal/c61fc84f0a32a9b76ff606274848370d)
before accepting your code into the project. In short, the agreement allows us
to change the license of the project (currently in
[AGPL 3](https://github.com/sozu-proxy/sozu/blob/main/LICENSE)) if needed.
You can of course keep using the published version of sōzu with your contribution
as AGPL 3.

We ask this because we might run an internal fork of sōzu on our infrastructure
with changes that make no sense for public use.

Copyright assignment is handled through the [CLA assistant bot](https://cla-assistant.io/),
which will ask you in a pull request to accept the agreement.
