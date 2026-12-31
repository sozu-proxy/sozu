Sōzu — a hot-reconfigurable HTTP/1.x + HTTP/2 reverse proxy (AGPL-3.0). Rust 2024 (MSRV 1.98.0, matching the `1.98.0` toolchain pinned in `rust-toolchain`; required by the `crates/testing/sim/` crate's moonpool-sim 0.9, which calls `Option::map_or_default`, stable since 1.98.0). Upstream: `github.com/sozu-proxy/sozu`. The H2 multiplexer rewrite landed on `main` via PR #1209 (merged commit `98c56a4c`); subsequent hardening (parser, command IPC, metrics, audit fixes) builds on it.

This file is the primary agent instruction for the repo. It is symlinked to `AGENTS.md` so OpenAI Codex picks up the same content. Anthropic's global `~/.claude/CLAUDE.md` conventions (worktree-first, GPG sign-off, commitizen style) still apply and are not duplicated here.

# Workspace

Every crate lives under `crates/`, in a Cargo workspace with thirteen members (`resolver = "2"`). A directory is named after its crate, without the `sozu-` prefix (and without the `-connector` suffix inside `connectors/`); only `crates/bin/`, which holds the `sozu` crate, departs from that. Use the crate names with `-p`, never the directory names.

```
crates/
├── bin/  lib/  command/  client/  kawa/  poule/  runtime-moonpool/
├── connectors/   pki/  prometheus/  pulsar/
└── testing/      e2e/  sim/  differential/  fuzz/     (fuzz/ stays out of the workspace)
```

`kawa`, `poule`, `sozu-client` and the three connectors used to live in their own repos (`sozu-proxy/poule`, `CleverCloud/kawa`, and `CleverCloud/sozu-{client,prometheus-connector,pulsar-connector,pki-connector}`); their versions follow sozu's release train:

- `crates/command/` — `sozu-command-lib` (LGPL-3.0). Protobuf IPC schema, config parser, state, logging macros, channel + SCM FD passing. Control-plane library.
- `crates/lib/` — `sozu-lib` (AGPL-3.0). Event loop, protocols (H1, H2, TCP, TLS, proxy-protocol), routing, sockets, metrics, buffer pool. Single-threaded mio runtime.
- `crates/bin/` — `sozu` binary + internal lib. Master/worker multiprocess supervisor, CLI (clap), config loader, hot-upgrade orchestrator, unix-socket command server.
- `crates/testing/e2e/` — `sozu-e2e`. Integration tests that spawn real workers + mock clients/backends. Enables `sozu-lib`'s `e2e-hooks` feature.
- `crates/testing/sim/` — `sozu-sim` (AGPL-3.0, `publish = false`). Test-only home of the deterministic simulations, one harness per file of `crates/testing/sim/tests/`, driven by `moonpool-sim` (network, virtual time, async) or `moonpool-walk` (a synchronous state machine). Its library holds what they share: the `SOZU_<KNOB>_SIM_*` variables and the `Campaign` that reads them, the swarm configurations, the registry of the seeds that failed once (`seeds/known-failing.toml`), a pair of Unix sockets held in memory (`Socket`), and a network held in memory whose sockets and epoll answer like Linux's (`src/net.rs`, compared with the real ones by `src/net/linux.rs`), with the event loop of a worker over it (`src/event_loop.rs`), or a whole worker of `sozu-lib` (`src/worker.rs`, on the runtime of `src/runtime.rs`), and the TLS of a client (`src/tls.rs`). Only `sozu-runtime-moonpool` and `sozu-differential` depend on it, so moonpool never enters `sozu-lib`/`sozu`, nor tokio `sozu-lib` (the no-`async fn`-in-`crates/lib/` rule holds). Outside `default-members`: `cargo test -p sozu-sim`, `cargo clippy -p sozu-sim --all-targets -- -D warnings`.
- `crates/runtime-moonpool/` — `sozu-runtime-moonpool` (AGPL-3.0, `publish = false`). The second runtime of a worker, for tests: what mio does in production, over the `Providers` of `moonpool-core`. `MoonpoolNetwork` (`src/network.rs`) gives the worker the sockets and the epoll of `sozu_sim::net`, and carries the bytes between them and the streams of Moonpool while the worker waits: it holds no rule of epoll of its own, and its wait only ends on an event of that epoll or on the deadline. `MoonpoolWorker` (`src/worker.rs`) is the whole worker over it: the loop that `Server` runs on mio, the clock of the providers, and a main process that gives it orders (`tests/worker.rs`). `tests/linux.rs` compares the whole chain with real sockets, and `tests/moonpool.rs` holds what Moonpool 0.9 does otherwise than Linux. Nothing that ships links it. Outside `default-members` as `sozu-sim`, in the same CI job: `cargo test -p sozu-runtime-moonpool`.
- `crates/testing/differential/` — `sozu-differential` (AGPL-3.0, `publish = false`). Plays one scenario twice, through a worker on mio (`src/mio.rs`: `Server`, real sockets, peers on tokio) and through a `MoonpoolWorker` (`src/moonpool.rs`), with peers written once over the traits of `moonpool-core`, and compares what every client and every backend saw, how each connection ended, and the counters of the worker. `Scenario` (`src/scenario.rs`) says what may differ between two right workers, and draws none of it. `tests/http1_on_both.rs`, `tests/tcp_on_both.rs`. `tests/conversations/` holds the cases written by hand (`Conversation`, `src/conversation.rs`) that the parity matrix names in its Moonpool column. Outside `default-members`, in the same CI job: `cargo test -p sozu-differential`.

- `crates/kawa/` — `kawa` (**Apache-2.0**, keep `crates/kawa/LICENSE`). The zero-copy HTTP message representation, its H1 parser and its H1 converter, which `sozu-lib` parses and forwards with. Moved in from `CleverCloud/kawa` at commit `9867bc7e` (v0.7.3). It keeps its edition (2021), its MSRV (1.80.0) and its default features (`simd`, `tolerant-parsing`, `rc-alloc`): other programs can depend on the published crate. `kawa::h1` parses and converts HTTP/1.1, edits `Connection`, `Upgrade` and trailers as an intermediary must, and knows what HTTP/1.1 can carry behind a head (`h1/framing.rs`); `kawa::response` tells an interim response from the final one; `kawa::edit` adds and removes header lines; `kawa::method` and `kawa::target` classify a method and a request-target; `kawa::path` gives the paths a server may read in a target (the router's divergence check, `crates/lib/src/router/canonical_path.rs`, looks a request up under each); `kawa::h2` reads and writes HTTP/2 frames and HPACK, reads field blocks and DATA payloads into a message, and writes a message as frames; `crates/lib/src/protocol/mux/` drives them and keeps the state of the connection. It stays free of I/O, clock, configuration, metrics and log lines about HTTP/2: what Sōzu logs about a frame is in `mux/parser.rs`. Its git history stays in the old repo, and `CleverCloud/kawa#N` in a comment names a PR there. Conservative changes + tests, as in the security-sensitive areas below: the request-smuggling guards of `kawa_h1/editor.rs` rely on its framing decisions. **Never select it in the same command as the proxy.** `sozu-lib` picks its features (`default-features = false` in the root `Cargo.toml`), but Cargo unifies features over the packages one command selects: with `kawa` among them its defaults relax the H1 parser of the `sozu` that command builds. Hence it is a member but not a default member, and a `--workspace` command takes `--exclude kawa`. A `cargo test --workspace` without it passes, but tests a parser Sōzu does not ship: `kawa_parser_is_tolerant` (`crates/testing/e2e/src/tests/h1_security_tests.rs`) picks the oracle of the linked parser, and CI sets `SOZU_E2E_REQUIRE_STRICT_H1_PARSER` to refuse the tolerant one. Its own tests: `cargo test -p kawa --release` (`bench_long` and `bench_short` parse ten million requests each, hence release), and `cargo test -p kawa --lib` for the unit tests of `kawa::h2` that need the debug assertions, which release compiles out. It has its own `clippy.toml`, because the root one bans its `debug_kawa`.
- `crates/poule/` — `poule` (**MIT**, third-party). The slab/mmap buffer pool `crates/lib/src/pool.rs` wraps, vendored from `github.com/sozu-proxy/poule` at commit `de9aaa8e` (upstream `master`, ahead of the published 0.3.2: edition 2024, `compare_and_swap` → `compare_exchange`, and a `windows-sys` mmap backend beside the `libc` one). Not sozu's code and not AGPL — keep `crates/poule/LICENSE` and the MIT header in its manifest. Its version/edition/MSRV track the other members; its upstream `exclude` of `test/**` is dropped so `test/{test,buffer}.rs`, and `test/refused_growth.rs` which was added here, build as normal workspace test targets. Its bookkeeping (free list and counts) is a core without memory nor system call, `Slots` (`crates/poule/src/slots.rs`), which `Pool` drives over the memory map; the link of a free slot stays in the slot (`Links`).
- `crates/client/` — `sozu-client`. Async (tokio + `bb8` pool) client over sozu's unix command socket; the library the three connectors are built on. **It is async, and that is fine** — the no-`async fn` rule is a constraint on `crates/lib/` and `crates/bin/` only, exactly as it already is for `crates/testing/e2e/` and `crates/testing/sim/`. Vendored from `CleverCloud/sozu-client`.
- `crates/connectors/prometheus/`, `crates/connectors/pulsar/`, `crates/connectors/pki/` — **Apache-2.0**, the official companion connectors (metrics over HTTP, Pulsar-driven hot reload, filesystem certificate loading). Each is an application built on `sozu-client` + `sozu-command-lib`, talking to a running sozu over its command socket rather than linking the proxy. They do NOT link `sozu-lib`. Vendored from the `CleverCloud` org; keep their Apache-2.0 licenses — the workspace is otherwise AGPL/LGPL and these must not be relicensed. All three are on `edition = "2024"` like the rest of the workspace: `sozu-pulsar-connector` and `sozu-pki-connector` were vendored on 2021 and moved over in #2003, once the `vendored-crates` CI job built and tested them. Nothing but rustfmt's style edition changed — `use` groups re-sort with types before functions.

  `sozu-pulsar-connector` speaks Pulsar through **`magnetar`**, not the `pulsar` crate it was vendored with: `pulsar` depends unconditionally on the unmaintained `chrono` (RUSTSEC-2026-0543, no fix available), which `cargo audit --deny warnings` fails CI on, and `magnetar` was already a workspace dependency for `sozu-e2e`'s `service-pulsar` feature. The swap also removed the duplicate `prost 0.13.5` and the whole `native-tls`/`openssl-sys` chain, so building the connectors no longer needs a system OpenSSL.

  **Every `magnetar` declaration in this workspace must name `crypto-aws-lc-rs`**, matching sozu's own default provider. magnetar's `crypto-*` features turn into features on `rustls` itself, and Cargo unifies features per crate across the whole build: a `crypto-ring` declaration anywhere puts `rustls/ring` beside the `rustls/aws-lc-rs` that `sozu-lib`'s default brings, after which rustls refuses to choose a process-level `CryptoProvider` and **panics at runtime** — "Could not automatically determine the process-level CryptoProvider". It compiles and `cargo check`s clean either way, so only an actual test run catches it; getting this wrong failed 425 of `sozu-e2e`'s 785 tests at once, every one that touches TLS. `sozu-e2e`'s own optional `magnetar` (the `service-pulsar` feature) had carried `crypto-ring` since it was added, which is why enabling that feature broke its TLS tests.

**`default-members` excludes `kawa`, `sozu-sim`, `sozu-runtime-moonpool`, `sozu-differential`, `sozu-client` and the three connectors.** A bare `cargo build`/`test`/`clippy` at the root therefore tests only the proxy and `poule`, exactly as before they moved in-tree (`kawa`, `sozu-client` and the libraries of the connectors are compiled as dependencies of `sozu`, not tested) — reach them with `-p`, e.g. `cargo clippy -p sozu-pki-connector --all-targets -- -D warnings`. **CI covers them anyway**, in the `vendored-crates` job (#2003), which lints and tests `sozu-client`, the three connectors, `poule` and `kawa` with `-D warnings`, in a default cell and an `--all-features` one, plus the builds of `kawa` with and without its vector scan — `sozu-client`'s `unpooled` gates a whole module and three tests that a default build does not compile. The same job lints `sozu` without `connector-pki`, `connector-pulsar`, `exporter-prometheus` and `exporter-pulsar`, then with each alone and with the four, and runs the tests these features change. The default build has the four, so this job names them after `--no-default-features`: no other job builds some without the others. `kawa-aarch64` lints and tests `kawa` on an ARM machine, for its NEON scan. `sozu-sim` has its own job, `udp-simulation`, which lints it and runs every harness, with `sozu-runtime-moonpool` and `sozu-differential`. Before `vendored-crates` existed none of its five was named by any workflow, and pointing the gate at them for the first time turned up six `clippy::result_large_err` errors. Note `cargo +nightly fmt --all` ignores `default-members` and DOES cover them.

`crates/testing/fuzz/` is an out-of-workspace cargo-fuzz crate with seven targets: `fuzz_frame_parser`, `fuzz_hpack_decoder`, `fuzz_hpack_roundtrip`, `fuzz_udp_flow`, `fuzz_tcp_clienthello`, `fuzz_command_channel`, `fuzz_kawa_h1`.

`www/` is the site of Sōzu, a garden to walk in: plain files that no crate links, served as they are (`beta.sozu.io` follows `main`). Read `www/README.md` before you change it. Its inventory names configuration keys, metrics and commands, so removing or renaming one fails `node --test www/test/*.test.mjs`: change the line in `www/data/inventory.json` with it. `www/js/router.js` copies the router and `crates/lib/tests/www_router_cases.rs` compares the two. `www/wasm` is a crate outside the workspace that compiles `kawa`, `crates/lib/src/load_balancing.rs`, `mux/h2_scheduler.rs` and `crates/lib/src/protocol/udp/` for the page: a change of what these files import or export has to build there (`python3 www/wasm/build.py --check`, run by the `Site (www)` job).

Dependency graph: `lib → command + kawa + poule`; `command → poule`; `bin → lib + command`, and the three connectors with its default features; `e2e → lib + command` (`e2e-hooks`); `sim → bin + lib + command + sozu-client + poule + kawa` (+ moonpool); `runtime-moonpool → sim + lib + command` (+ moonpool); `differential → runtime-moonpool + sim + lib + command` (+ moonpool and tokio, and nothing depends on it); `sozu-client → command`; each connector `→ sozu-client + command`. `poule` and `kawa` are leaves: `libc` only for the first (plus `windows-sys` on Windows), `nom`, `memchr` and `log` for the second. Note the connector half of the graph never reaches `lib`, so a change to the proxy's protocol code cannot break them, and a connector's async dependency tree never enters `sozu-lib`. It is in a default `sozu` binary, where only `sozu connector` and `sozu exporter` run it.

# Build

`protoc` (protobuf-compiler) is a hard prerequisite — `crates/command/build.rs` runs `prost-build` and no Rust file compiles before `protoc` succeeds. There is no `.envrc` or `mise.toml` at the repo root; the toolchain is selected by `rust-toolchain`.

```bash
cargo build --locked                            # debug, the default members
cargo build --all-features --locked             # all features on main (verified 2026-05)
cargo build -p sozu --release --locked          # production binary (release = lto + codegen-units=1)
cargo +nightly fmt --all -- --check             # nightly REQUIRED: rustfmt.toml uses `ignore = [...]` which stable treats as nightly-only
cargo clippy --all-targets --locked -- -D warnings  # clean on main; keep it that way
cargo clippy -p sozu-sim -p sozu-runtime-moonpool -p sozu-differential --all-targets --locked -- -D warnings  # the simulations, outside default-members
cargo test --workspace --exclude kawa --locked  # unit + simulations + e2e; why kawa is excluded: see its entry above
cargo test -p sozu-e2e -- h2_                   # filter to H2 e2e tests (h2_*.rs)
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_frame_parser  # requires cargo-fuzz + nightly
```

CI does gate clippy and fmt — the `lint` job runs `cargo +nightly fmt --all -- --check`, `cargo clippy --all-targets -- -D warnings` in both profiles with the features of `msrv-full`, and `cargo doc --all-features`, the other 1.98.0 cells of `pipeline-full` run clippy with their own, and `vendored-crates` and `udp-simulation` cover the eight crates `default-members` leaves out. Run both locally anyway: a red CI run is a slow way to learn about a missing semicolon. A change confined to `www/` runs only the checks of the site. CI (`.github/workflows/ci.yml`) runs `msrv-full`, `lint` and the cheap jobs on a pull request, and the whole matrix (four crypto providers, stable/beta/nightly, fuzz, release builds) in the merge queue and on a push to `main` that the queue did not test: a job added to `ci.yml` goes in the `needs` of `merge-gate`, and `doc/testing.md` §3 has the table. Nightly is allowed to fail. The benchmarks run after a merge, one run at a time on the latest commit of `main`, in `.github/workflows/benchmarks.yml`, which builds `bombardier` and `lagging_server` from upstream repos — don't expect it to work in a fresh clone.

# Feature flags

| Flag | Crate | Effect |
|---|---|---|
| `default = ["jemallocator", "crypto-aws-lc-rs", "simd", "connector-pki", "connector-pulsar", "exporter-prometheus", "exporter-pulsar"]` | `bin` | jemalloc as global allocator (filtered out on FreeBSD/NetBSD where libc malloc is jemalloc; bundled on Linux/macOS/OpenBSD/DragonFly/Windows) + aws-lc-rs crypto provider + the vector scan of HTTP/1 heads + the four connector and exporter commands. A ring build, without these commands, is `--no-default-features --features jemallocator,simd,crypto-ring`: a build without the default features has to name `simd`, and `crates/bin/tests/package_recipes.rs` holds the package recipes to it. The published packages are such builds: those with `crypto-aws-lc-rs` or `fips` name the four commands, those with ring or OpenSSL do not, and the same test checks it |
| `crypto-ring` | bin, lib, e2e | rustls + ring crypto provider |
| `crypto-aws-lc-rs` (default) | bin, lib, e2e | rustls + aws-lc-rs crypto provider (offers the post-quantum hybrids X25519MLKEM768 and SecP384r1MLKEM1024). `lib` and `e2e` default to it too, so workspace-wide builds and tests link one provider |
| `crypto-openssl` | bin, lib, e2e | rustls + openssl crypto provider (`rustls-openssl`) |
| `fips` | bin, lib, e2e | implies `crypto-aws-lc-rs` + activates `rustls/fips`. Precedence chain `fips > ring > aws-lc-rs > openssl` when several are enabled together, so `--features crypto-ring` on top of the default still selects ring |
| `e2e-hooks` | `lib` | Exposes test-injection APIs. **Never enable in production builds.** |
| `logs-debug`, `logs-trace` | all | Compile in `DEBUG`/`TRACE` levels (release strips them otherwise) |
| `tolerant-http1-parser` | lib, bin, e2e, sim | Relaxes H1 parsing via `kawa/tolerant-parsing` |
| `simd` (default of `bin`) | lib, bin, e2e, sim | Enables `kawa/simd`: HTTP/1 heads are scanned with SSE4.2 when the processor has it, chosen at run time, and with NEON on aarch64. No `RUSTFLAGS`. `sozu --version` names the scan in use |
| `splice` | lib, bin, e2e | Linux `splice(2)` fast path |
| `opentelemetry` | lib, bin, e2e | W3C `traceparent` passthrough and trace ids in the access log; exports nothing |
| `tui` | `bin` | `sozu top`, the live operator TUI. Off by default, links no tokio |
| `exporter-pulsar` (default) | `bin` | `sozu exporter pulsar`: read the events socket (`events_socket`) and publish each backend state change to a Pulsar topic. Links `sozu-pulsar-connector` and, through it, tokio; `crates/bin/` still has no `async fn`, it calls a blocking entry point |
| `connector-pulsar` (default) | `bin` | `sozu connector pulsar`: run the companion connector (consume a topic, reconfigure Sōzu) from this binary instead of a second artifact. Same tokio note |
| `connector-pki` (default) | `bin` | `sozu connector pki`: run the companion connector (load the certificates of a directory into Sōzu) from this binary. Same tokio note. As the two above, it links aws-lc-rs even in a `crypto-ring` build |
| `exporter-prometheus` (default) | `bin` | `sozu exporter prometheus`: run `sozu-prometheus-connector` (serve the metrics of Sōzu on `/metrics`) from this binary. An exporter gives something of Sōzu to another system, a connector changes the configuration of Sōzu. Same tokio and aws-lc-rs notes |

Crypto-provider features live in `crates/bin/Cargo.toml` + `crates/lib/Cargo.toml`; CI exercises all four cells (`crypto-ring`, `crypto-aws-lc-rs`, `crypto-openssl`, `fips`) plus the bare default-features baseline. Provider precedence at runtime is resolved in `crates/lib/src/crypto.rs::default_provider()`.

# Code style

- **Edition 2024**, MSRV 1.98.0. Use 2024-only idioms freely.
- **Errors**: `thiserror` for library error enums, `anyhow` at binary boundaries. Follow the nearest existing `thiserror::Error` enum; don't introduce new error crates.
- **No panic on network-facing input.** In parser, socket, mux, TLS, command-channel, and config paths, convert invalid traffic into `SessionResult` / H2 `GOAWAY` / `RST_STREAM` / default HTTP answer + metric + contextual log. `unwrap`/`expect`/`panic!`/`unreachable!` are acceptable in tests and in hard internal invariants with useful messages.
- **Ownership**: prefer `ToOwned::to_owned()` over `Clone::clone()` when going `&str → String` or `&[u8] → Vec<u8>` (clearer intent). Stick with `.clone()` when the type is already `Clone + !ToOwned`.
- **Logging**: every protocol module defines its own `macro_rules! log_context!` / `log_context_lite!` / `log_module_context!` (grep `macro_rules! log_` in `protocol/mux/mod.rs`, `protocol/mux/router.rs`, `protocol/mux/connection.rs`, `protocol/mux/parser.rs`, `protocol/mux/pkawa.rs`, `protocol/mux/stream.rs`, `protocol/mux/converter.rs`, `protocol/rustls.rs`, `protocol/pipe.rs`, `protocol/proxy_protocol/{expect,relay,send}.rs`, `protocol/h2c.rs`, `tcp.rs`, `socket.rs`, `tls.rs`, `http.rs`, `https.rs`). Prefix tags `MUX`, `MUX-H1`, `MUX-H2`, `MUX-CONN`, `MUX-ROUTER`, `MUX-PARSER`, `MUX-PKAWA`, `MUX-STREAM`, `MUX-CONV`, `RUSTLS`, `SOCKET`, `PIPE`, `TCP`, `HTTP`, `HTTP-H2C`, `HTTPS`, `TLS-RESOLVER`, `PROXY-EXPECT`, `PROXY-RELAY`, `PROXY-SEND` are load-bearing for log-search. Use the macros — do NOT call `log::info!`/`log::error!` directly from protocol code. When a macro has an `HttpContext` in scope, prefer `$http_ctx.log_context()` (`HttpContext::log_context` in `protocol/kawa_h1/editor.rs`) over hand-rolling a `LogContext { ... }` struct literal — the helper is canonical (it is what `log_context!` in `protocol/rustls.rs` and `log_module_context!` in `protocol/mux/router.rs` interpolate as `ctx`) and renders the same `[session req cluster backend]` bracket as RUSTLS/PIPE/TCP. A regression guard at `crates/lib/tests/log_layout.rs` (with a non-fatal `cargo:warning=` echo from `crates/lib/build.rs`) catches drift; new sites must use the canonical envelope or join the `KNOWN_PREEXISTING_VIOLATIONS` allowlist if the legacy site is out of scope.
- **Log levels**: `debug!`/`trace!` for expected idle closes, timeouts, noisy state. `warn!`/`error!` for real protocol errors or invariant breaks.
- **Worker runtime is single-threaded per worker** — no `Arc<Mutex>` inside the event loop. Session state is slab-allocated.
- **No `async fn` in `crates/lib/`.** `crates/lib/` is pure mio + edge-triggered epoll; introducing tokio/futures there is a design violation. `crates/testing/e2e/` may use tokio because it hosts hyper-based mock clients, and `crates/testing/sim/` may use tokio (via moonpool-sim, dev-only) because it hosts the deterministic-simulation harnesses. `crates/lib/` and `crates/bin/` stay async-free: a default `sozu` links tokio, but every `async fn` of its connector and exporter commands is in the connector crates.
- **Metrics macros** live in `crates/lib/src/metrics/mod.rs`: `incr!`, `count!`, `gauge!`, `gauge_add!`, `time!`. Update `doc/configure.md` when adding or renaming a public metric. Gauge underflow is a correctness bug, not a rounding issue.
- **Edit `crates/command/src/command.proto`, never generated `command.rs` files.** `prost-build` writes them to Cargo's `OUT_DIR` at build time.
- **New `unsafe` in hot paths needs an invariant comment + a test.** Existing `unsafe` in socket and H2 code is gated by explicit local invariants; new usage follows suit.
- **A citation in a comment names a symbol, never a line.** In `//`, `///` and `//!` comments cite the symbol qualified as `Type::method`, with a repo-root-relative path and no line number — `` `ConnectionH2::write_streams` (`crates/lib/src/protocol/mux/h2.rs`) `` — and where the prose means one branch, name that branch in words. A bare basename is ambiguous in this tree, so write the path out. The `Doc citations` job fails on a `path.rs:NNN` in such a comment. Rule, rationale and the measurements behind it: `doc/README.md#citing-code-from-a-rust-comment`.

# Testing

**Canonical guide: `doc/testing.md`** — Sōzu's testing doctrine (assertion-first à la TigerBeetle TigerStyle +
deterministic simulation à la FoundationDB). Read it before adding tests or test infrastructure. The rules below are
the load-bearing summary; `doc/testing.md` is authoritative and `CONTRIBUTING.md#testing` carries the contributor checklist.

Five categories: **unit** (`#[cfg(test)] mod tests` beside modules in `crates/lib/src/**` / `crates/command/src/**`), **integration/e2e**
(`crates/testing/e2e/src/tests/`, registered in `crates/testing/e2e/src/tests/mod.rs`), **fuzz** (`crates/testing/fuzz/`), **deterministic simulation**
(`crates/testing/sim/tests/` — the `sozu-sim` crate, moonpool-driven), and **regression guards** (`crates/lib/tests/{log_layout,sans_io}.rs`).

E2E suites (non-exhaustive): `h2_tests.rs` + `h2_correctness_tests.rs` + `h2_security_{tests,parser,session,sni,header_injection}.rs`
+ `h2_priority_rearm_tests.rs`; `mux_tests.rs` (H1 + proxy-protocol + keepalive/hup); `h1_security_tests.rs`,
`tls_tests.rs`, `tcp_tests.rs`, `hsts_tests.rs`, `udp_tests.rs`; `command_channel_security_tests.rs` (SCM/length-prefix
hardening); `cluster_ip_limit_tests.rs`, `eviction_tests.rs`, `listener_update_tests.rs`, `protocol_pair_matrix.rs`,
`redirect_rewrite_auth_tests.rs`; `fuzz_tests.rs` (graceful-runtime-skip wrappers when nightly/cargo-fuzz are absent —
CI skips them via `--skip tests::fuzz_tests::`); `h2_utils.rs`/`udp_utils` shared helpers; `tests.rs` harness
(`setup_sync_test`, `setup_async_test`, port registry). Mock backends/clients live in `crates/testing/e2e/src/mock/`.

**Assertion-first (TigerStyle) — required for sans-io cores / parsers / state machines:**

- ≥2 meaningful `debug_assert!`s per non-trivial function: pre/post-conditions + **pair assertions** (assert what you
  expect AND what you don't — positive + negative space). They compile out in release and run live in every
  test/e2e/fuzz/dev build, turning silent correctness bugs into loud crashes.
- A private `check_invariants()` full-sweep run as a post-condition at the end of every public state-machine entry
  point (worked example: `crates/lib/src/protocol/udp/manager.rs` + `flow.rs`).
- **Never `assert!`/`panic!` on network-controlled input on the release path** — adversarial input → drop + metric +
  log + `SessionResult`/`GOAWAY`/`RST_STREAM`. `debug_assert!` is for invariant violations only.

**Deterministic simulation (FoundationDB/VOPR style):** each core in `crates/testing/sim/tests/` is driven by a seeded
RNG and an adversarial weighted grammar, on moonpool's virtual clock when it has timers, and compared with a simpler
model of it. `cargo test -p sozu-sim` runs them all; a seed that fails prints the command that replays it
(`SOZU_<KNOB>_SIM_SEED`, `_SEEDS` and `_STEPS` for one harness, `SOZU_SIM_SEED_BASE` to start any sweep past seed 0).
A new sans-io core gets a harness in the PR that adds it, and a new file of `crates/lib/src/` takes `now: Instant`
rather than read the clock (`crates/lib/tests/sans_io.rs` fails otherwise). Which engine, the recipe, and what a harness
must show before it merges: `doc/testing.md` §5.

**Moonpool version (observed 2026-12-10):** the workspace pins `moonpool-sim = "^0.9.0"` and `Cargo.lock` resolves
0.9.0 (released 2026-12-08); its `Option::map_or_default` calls are why the MSRV is 1.98.0. Two 0.9 changes reach the
harnesses, both handled in `crates/testing/sim/src/campaign.rs`. `SimulationBuilder::run` returns
`Result<SimulationReport, SimulationError>`, whose `Err` means moonpool refused the builder's configuration before any
seed ran. A seed now also fails on a stall, a cut sleep, a panicking process or a failing `Workload::check()`, each
counted in `failed_runs`, which `assert_no_failures` reads. The random stream changed as well, so a seed no longer
replays its 0.8 schedule; no test records a seed's outcome, and the per-PR CI sweeps and every pinned-seed test passed
on 0.9.0. `Cargo.lock` lists `moonpool-core` 0.9.0 only: magnetar-driver's optional `magnetar-runtime-moonpool` held a
second, 0.8.0, copy until magnetar 2.4.0 moved it to 0.9 (no workspace feature enables it, so it is never built). Of
what 0.9 added, `moonpool-walk`, a seeded, coverage-driven random walk over sans-I/O state machines with replayable
timelines, drives `crates/testing/sim/tests/*_walk.rs`; the new storage, network and clock fault families are
still unused. Read the per-crate changelogs
([`moonpool-sim`](https://github.com/PierreZ/moonpool/blob/main/crates/moonpool-sim/CHANGELOG.md),
[`moonpool-core`](https://github.com/PierreZ/moonpool/blob/main/crates/moonpool-core/CHANGELOG.md),
[`moonpool-walk`](https://github.com/PierreZ/moonpool/blob/main/crates/moonpool-walk/CHANGELOG.md)) and the
[fault catalogue](https://pierrez.github.io/moonpool/) before adopting one.

**E2E conventions:**

- **Never hardcode ports.** Allocate via `crates/testing/e2e/src/port_registry.rs`.
- **Always `loop_read_*` / `receive_until_eof` when asserting on TCP responses.** A single `read()` sees one segment under load. Commits `7a7e87d9`, `6bd85a3f`, `73341f4f` exist only to paper over this being skipped.
- **Prefer `repeat_until_error_or` / explicit deadlines over `sleep`** for timing-sensitive tests. `repeat_until_error_or(n, ..)` is a stability check, not a retry: it requires `n` *consecutive* clean runs and fails on the first bad trial, so pick `n` for what the test proves rather than copying a neighbour's — see `doc/testing.md` and issue #1410. Assert *provable* invariants, not statistical fractions, when an input (e.g. dynamically-allocated ports) varies between runs.
- **Upgrade work**: read `doc/upgrade_e2e_tests.md` and run `cargo test -p sozu-e2e test_upgrade`.
- **H2 parser / HPACK changes**: run the focused e2e tests plus the cargo-fuzz targets.
- **Parity with the initial state**: `.github/scripts/check_parity.py` compares every PR with the tests, verdicts (assertions) and surfaces (proto fields, config keys, CLI args, metrics, defaults, features) of `1f4c2aa`, frozen in `ci/parity/baseline.txt` — never with the previous PR. Never edit that file. A moved test takes one `[[moved]]` entry in `ci/parity/declared/<PR>-<subject>.toml`; a changed assertion or a removed name takes an entry whose `agreed` names the maintainer who accepted it, so **ask first**. Before pushing, run `python3 .github/scripts/check_parity.py source --base origin/main` (5 s). A behaviour of a family that has a Moonpool column (TCP, PROXY protocol, HTTP/1) takes one of `runtimes`, `core` and `one_runtime`. See `doc/testing.md`, *Parity with the initial state*.
- **`#[ignore]` must carry a reason string** and only gate an environment dependency or a tracked follow-up — never hide a failing test.

# H2 architecture (what reading code won't tell you)

- **Two-crate session split.** `ConnectionH2<Front>` in `mux/h2.rs` holds wire state (HPACK coders, flow window, flood counters). `Context<L>` in `mux/mod.rs` holds the buffer-owning `Vec<Stream>`. Streams are referenced across the two by a `GlobalStreamId = usize`. Relevant files: `mux/mod.rs`, `mux/connection.rs`, `mux/h1.rs`, `mux/h2.rs`, `mux/parser.rs` (the frame parser of `kawa`, with its log lines), `mux/pkawa.rs` (the limits, trailer elisions, metrics and log lines around the field block decoder of `kawa`), `mux/stream.rs`, `mux/router.rs`, `mux/converter.rs` (the metrics and log lines of the converter of `kawa`), `mux/answers.rs`, `mux/shared.rs`, `mux/debug.rs`. The wire format is in `crates/kawa/src/protocol/h2/`: `parser.rs`, `serializer.rs`, `settings.rs`, `header_block.rs`, `body.rs` (a DATA payload to kawa blocks, the octets received against `content-length`), `headers.rs` (a field block to a kawa message: HPACK decode, pseudo-header validation, trailers, RFC 9218 priorities), `converter.rs` (kawa blocks to frames, `H2BlockConverter`), `transmit.rs` (the vectored write of a queued message, `unsafe`) and `hpack/` (the sans-io RFC 7541 codec). `sozu_lib::protocol::mux` re-exports `hpack`, `parser` and, as `h2_transmit`, `transmit`.
- **Canonical on-branch reference: `crates/lib/src/protocol/mux/LIFECYCLE.md`** (actively maintained) covers the stream/slot lifecycle with symbol citations. Read this first for any mux change. `doc/h2_mux_internals.md` is the second source. `doc/lifetime_of_a_session.md` is the per-protocol overview (H1, H2, TCP, UDP), with the system calls and allocations each step still pays; `doc/hot_path_zero_copy.md` records how those were measured and cut, and which tests hold them.
- **Edge-triggered epoll via mio.** When you queue bytes from the read path, you MUST call `signal_pending_write` on the readiness tracker — there is no wake-up for free. Forgetting this produces "stuck session" bugs that only manifest at exact byte boundaries.
- **Never `shutdown(Shutdown::Both)` on a TLS frontend socket.** It emits a TCP RST which truncates the already-queued response. Use write-only shutdown; the peer close arrives via the normal read path.
- **`socket_write` and `socket_write_vectored` must stay structurally symmetric.** Past divergence (one retry-looped, the other didn't) caused the 4.5 MB truncation bug on this branch.
- **Buffer-pool sizing**: `buffer_size` must be >= 16393 (16384 max H2 frame + 9-byte header) globally when H2 is enabled. Smaller values deadlock the mux on large frames.
- **H2 config knobs** agents typically touch: `alpn_protocols`, `strict_sni_binding`, `disable_http11`, `h2_stream_idle_timeout_seconds`, `h2_max_header_table_size`, plus the flood thresholds in `doc/configure.md`. Frontend H2 is TLS ALPN-driven on HTTPS listeners, and prior-knowledge-driven on an HTTP listener only with the opt-in `h2c_prior_knowledge` (`H2cPrefaceSniff` in `protocol/h2c.rs` peeks the preface, never `Upgrade: h2c`); `cluster.http2 = true` is a backend-capability hint (does NOT gate frontend H2).
- **Flood detection**: `H2FloodDetector` in `mux/h2.rs` mitigates CVE-2023-44487 (Rapid Reset), CVE-2024-27316 (CONTINUATION flood), CVE-2025-8671 (MadeYouReset), plus PING/SETTINGS/priority floods. Thresholds are listener-config knobs.
- **Master/worker model**: one supervisor forks `N` workers, each a single-threaded event loop over shared listener fds. Hot reconfig: unix socket → validate in master → fan out to workers via anonymous unix socket pairs. Upgrades re-exec and hand off fds (`crates/bin/src/upgrade.rs`).

# Security-sensitive areas

Conservative changes + tests required in:

- `crates/lib/src/tls.rs`, `crates/lib/src/https.rs`, `crates/lib/src/protocol/rustls.rs` — rustls config, ALPN, SNI binding, cert loading, close-notify.
- `crates/lib/src/protocol/mux/` — parser, HPACK, pseudo-header ordering, request smuggling, content-length reconciliation, flow control, GOAWAY/RST_STREAM semantics, edge-triggered readiness.
- `crates/lib/src/protocol/kawa_h1/editor.rs` — the H1 request path never forwards a `Transfer-Encoding` that differs from the framing it applied: it normalizes, or it rejects (400) — more than one surviving TE header, a final coding that is not `chunked`, `chunked` listed twice, or any TE in an HTTP/1.0 request (CL.TE smuggling guard in `on_request_headers`, CWE-444). kawa accepts the last two and frames them as chunked (RFC 9112 §6.3), so that guard alone refuses them. Whitespace around a coding is not ambiguity: kawa >= 0.7.1 excludes OWS from field values (RFC 9112 §5), so `chunked\t` frames as chunked and is forwarded as canonical `chunked`. A request with neither `Content-Length` nor `Transfer-Encoding` ends after its headers (RFC 9112 §6.3 rule 7), never close-delimited, or the request pipelined behind it is forwarded raw as its body (#1650). A `Content-Length` that is not `1*DIGIT` is never forwarded: 400 on a request, 502 on a backend response (RFC 9110 §8.6, #1652). kawa >= 0.7.2 enforces both itself before the header callback (CleverCloud/kawa#26, #27); the `on_request_headers` rule-7 branch and the `has_non_digit_content_length` clauses stay as defense in depth, so deleting one alone turns no parse-driven test red — see `kawa_h1/LIFECYCLE.md` §2.1–§2.2 for how to reproduce against kawa 0.7.1. kawa >= 0.7.3 (CleverCloud/kawa#31) also refuses a request with more than one `Host` line and an empty method, request-target or field name before any callback runs (`kawa_h1/LIFECYCLE.md` §2), so the editor never sees them. The rewrite of `Connection`, the `h2c` strip, the reading of `Upgrade` and the walk over new trailers are in `crates/kawa/src/protocol/h1/{connection,trailers}.rs`: the editor chooses when they run, which options are Sōzu's own, and what is refused.
- `crates/lib/src/protocol/proxy_protocol/` — partial headers, oversized headers, TCP health checks.
- `crates/command/src/channel.rs`, `crates/command/src/scm_socket.rs`, `crates/command/src/command.proto`, `crates/bin/src/command/` — message framing, buffer sizing, FD passing, state replay.
- Metrics / logs — never leak sensitive values; counters/gauges must stay correct on error paths and shutdown.

Crypto-provider features (`crypto-ring`, `crypto-aws-lc-rs`, `crypto-openssl`, `fips`) live in `crates/bin/Cargo.toml` + `crates/lib/Cargo.toml`; CI exercises all four cells.

# Branching & commits

- **Branch naming**: `feat/<scope>`, `fix/<scope>`, `refactor/<scope>`, `chore/<scope>`, `docs/<scope>`, `test/<scope>`, `perf/<scope>`, `style/<scope>`, `ci/<scope>`, `bench/<scope>`.
- **Conventional commits** with scope: `feat(h2): ...`, `fix(mux): ...`, `test(e2e): ...`, etc. No commitizen config — follow the existing `git log` style manually.
- **Sign + GPG**: `git commit -s -S` for new commits. History on this branch has a minority of unsigned/unsignedoff commits; keep new ones signed.
- **PR base is `main`.** Default-branch development now — `feat/h2-mux` was merged via PR #1209 and is no longer a long-lived integration branch. `wt merge -y` defaults to `main`; confirm the target before using it for the rare follow-up forked off another in-flight branch.
- **After committing: push.** On this repo, `git push` is part of the commit task; don't stop at `git commit`. Post the resulting `github.com/sozu-proxy/sozu/actions` run URL.
- **PRs** are reviewed by CODEOWNERS (`@FlorentinDUBOIS @Wonshtrum @llenotre`) and gated by the CLA in `CONTRIBUTING.md`. PR descriptions should call out protocol/security impact, commands run, tests added, and doc updates.

# Gotchas

- **`protoc` missing** = `crates/command/build.rs` fails before any Rust compiles. CI installs `protobuf-compiler` explicitly.
- **`rust-toolchain` pins `1.98.0`** — local builds must match the minimum required by moonpool-sim 0.9 in `crates/testing/sim/`. CI still exercises stable/beta/nightly.
- **Release strips `DEBUG`/`TRACE` logs** unless built with `--features logs-debug,logs-trace`.
- **Repro for event-loop / zombie bugs**: `worker_count = 1`, `worker_automatic_restart = false`, `RUST_BACKTRACE=1`.
- **`CHANGELOG.md` follows Keep-a-Changelog.** Update it when a change ships user-visible behavior (config keys, metrics, CLI flags).
- **Cross-check non-trivial changes with Codex** (`/codex` skill): the user habitually validates analyses, fixes, and PR descriptions with a second model before shipping.

# Deployment

```bash
cargo build -p sozu --release --locked
target/release/sozu start -c /path/to/config.toml
```

Container: `docker build -t sozu:local .` (builder is the digest-pinned official `rust:1.98.0-alpine3.23` image — bump it with `rust-toolchain`, as well as `RUST` in `os-build/third_party_licenses.py`; it installs `build-base`, `cmake`, `pkgconf`, `protobuf`, `protobuf-dev`, `python3`, plus static OpenSSL for `CRYPTO_PROVIDER=crypto-openssl` or Go and Perl for `fips`, builds `CRYPTO_PROVIDER=crypto-aws-lc-rs` by default (`--build-arg CRYPTO_PROVIDER=crypto-ring` for ring), and uses `cargo build -p sozu --release --frozen`; runtime is `alpine:${ALPINE_VERSION}`, default `3.24`, never edge). `release.yml` pushes `clevercloud/sozu:<version>` and `:latest` for a stable release, `ci.yml` pushes `clevercloud/sozu:${GITHUB_SHA}` for a push to `main`. OS packaging in `os-build/` (systemd, RPM, Arch). Each package ships the licence texts of what it links: `os-build/third_party_licenses.py` writes them and gets the features of the `cargo build` beside it, `crates/bin/tests/package_recipes.rs` holds the recipes to it, and a new dependency may need a row in its tables (`python3 os-build/third_party_licenses.py --check`, under a minute). Upgrade + release guidance: `RELEASE.md` + `doc/upgrade_e2e_tests.md`.
