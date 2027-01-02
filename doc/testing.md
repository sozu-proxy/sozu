# Testing Sōzu

This is the authoritative guide to how Sōzu is tested and the doctrine every
change is held to. It consolidates the rules that were previously scattered
across `CLAUDE.md`, the e2e helpers, and the per-feature docs into a single
reference.

Sōzu is a hot-reconfigurable reverse proxy on the network's critical path: a
silent correctness bug is a dropped connection, a truncated response, or a
security hole. The testing strategy is built to surface those defects *loudly
and early*, in seconds of simulation rather than days of production traffic.

Three public bodies of work shape the doctrine and are cited throughout:

- **TigerBeetle's TigerStyle** — assertion-first programming, assertion density,
  and pair (positive + negative space) assertions.
  <https://github.com/tigerbeetle/tigerbeetle/blob/main/docs/TIGER_STYLE.md>
- **Apple FoundationDB's deterministic simulator** — single-threaded seeded
  simulation, `buggify` fault injection, nightly seed swarms, and exact replay
  of a failing seed. <https://apple.github.io/foundationdb/testing.html>
- **moonpool** — deterministic simulation for Rust in the FoundationDB style.
  `moonpool-sim` runs `async` workloads on a virtual clock with a seeded RNG;
  `moonpool-walk` takes a random walk over a plain state machine. Both are
  dependencies of the **`crates/testing/sim/` (`sozu-sim`)** crate, where the
  simulations of Sōzu live, and of `crates/runtime-moonpool/` and
  `crates/testing/differential/`, which stand on it: they step the **synchronous** cores of the other crates, so `crates/proto/` stays
  async-free. See §5.
  <https://crates.io/crates/moonpool-sim>, <https://crates.io/crates/moonpool-walk>

---

## 1. Philosophy

**Assertions downgrade silent correctness bugs into loud crashes.** A wrong
value that would otherwise propagate quietly — a dangling table key, a gauge
that underflows, a flow that outlives its cap — trips a `debug_assert!` at the
exact instruction that produced it. The failure carries a stack trace and (under
simulation) a reproducing seed, instead of surfacing hours later as a confusing
symptom three layers away. This is the central bet of TigerStyle, and Sōzu takes
it: every non-trivial state transition states what it expects *and* what it
forbids.

**Sans-io cores are deterministically simulatable.** A "sans-io" core is a pure
state machine with no socket, no `Instant::now()` on the datapath, and no `rand`
— time is an injected `now: Instant` and any hashing seed is injected at
construction. The UDP load-balancing core
(`crates/proto/src/protocol/udp/{manager,flow}.rs`) is built exactly this way. Purity is
what makes *bit-for-bit deterministic replay* possible: the same seed always
produces the same run, so any failure reproduces exactly.

**Random workload + fault injection + dense assertions finds bugs in seconds.**
A seeded RNG driving a randomized, adversarial workload against a pure core,
with FoundationDB-style `buggify` fault injection and a full-sweep
`check_invariants()` after every step, explores state space that real traffic
would take days to reach. The bug that needs a precise interleaving of a
reconfig storm, a cap shrink below the live count, and a mass-reap clock jump is
found on some seed in the sweep, not in an incident report.

**Panics are for invariant violations, never for adversarial input.** Sōzu's
no-panic rule (`CLAUDE.md > Code style`) is load-bearing here: on the *release*
datapath, invalid or hostile traffic is turned into a `SessionResult`, an H2
`GOAWAY`/`RST_STREAM`, or a default HTTP answer plus a metric and a contextual
log — never a panic. `assert!`/`panic!`/`unreachable!` are reserved for genuine
internal invariants and for tests. `debug_assert!` is the workhorse: it is
compiled out in release (so adversarial input can never trip it in production)
but is live in every test, e2e, fuzz, and developer build, where it does the
catching.

---

## 2. Test taxonomy

| Category | Where it lives | Needs | Gating | Per-PR? |
|---|---|---|---|---|
| **Unit** | `#[cfg(test)] mod tests` beside each module in `crates/proto/src/**`, `crates/command/src/**` | nothing beyond `protoc`, a C compiler + toolchain | run by `cargo test -p sozu-proto` | yes |
| **Vendored crates** | `#[cfg(test)] mod tests` in `crates/client/src/**` and the connectors' `src/**`, their `tests/`, plus the unit tests in `crates/poule/src/`, the integration tests `crates/poule/test/{test,buffer,refused_growth}.rs` and `crates/kawa/{src,tests,examples}/**` | `protoc`, and a C compiler for `aws-lc-sys` (every connector reaches it) | `vendored-crates` CI job: `cargo clippy --all-targets -- -D warnings` and `cargo test`, over `sozu-client`, the connectors, `poule` and `kawa`, in a default cell and an `--all-features` one. `sozu-connector-contract` is in the same cells, and has its own row below. The job also lints `sozu` without the features `connector-pki`, `connector-pulsar`, `exporter-prometheus` and `exporter-pulsar`, which are on by default, and `connector-acme`, `connector-admin` and `connector-http`, which are not, then with each alone and with the seven together, and runs its unit tests and `documented_commands` with `connector-pki,exporter-prometheus`, `documented_commands` and `connector_issuer` with `connector-http`, then with `connector-admin`, and all of these with the seven, `connector_acme_log_target`, `connector_pki_log_target` and `exporter_prometheus_log_target` beside them: no other job builds some of these commands without the others. `default-members` leaves the first five out of a bare `cargo test`, so reach them with `-p` locally; reach `kawa` in a command of its own, with `cargo test -p kawa --release`, and with `cargo test -p kawa --lib` for the unit tests that need the debug assertions. `kawa` is also tested without `simd`, and in the `kawa-aarch64` job, on an ARM machine, for its NEON scan. Both jobs set `KAWA_REQUIRE_SIMD` where `simd` is on: the tests that compare the vector scan with the scalar one then fail on a processor that has no vector one, instead of comparing the scalar scan with itself | yes |
| **Unit (connector)** | `#[cfg(test)] mod tests` in `crates/connectors/prometheus/src/**`; the route-level ones of `svc/http/server/handler.rs` run `/metrics` against a stand-in for Sōzu on a unix socket; and its `tests/`, on where its log goes | nothing beyond `protoc`, a C compiler + toolchain; the crate is outside `default-members`, so name it with `-p` | `connectors` CI job (`cargo test -p sozu-prometheus-connector`) | yes |
| **Contract (connectors)** | `crates/connectors/contract/tests/`: `cases` plays the accepted and refused requests of `fixtures/cases.json`, then removes each statement of the policies, each branch and each term, and wants a case to turn red; `official_samples` reads the tokens that every implementation of Biscuit shares; `routes` and `types` compare the code with the two OpenAPI documents; `sans_io` reads the sources | nothing beyond the toolchain; the crate is outside `default-members`, so name it with `-p`. The mutations take 35 s on four cores without optimisation | `vendored-crates` CI job (`cargo test -p sozu-connector-contract`) | yes |
| **Issuer (connectors)** | `crates/connectors/issuer/tests/`: what the issuer signs is given to the policies of the contract, as an instance will do; `issuer_refusals` and `issuer_restore` hold the limits that no policy has, and an older copy of the journal; `command_line` and `secrets` run the binary; `certificates` opens TLS connections in memory | nothing beyond a C compiler for `aws-lc-sys`; the crate is outside `default-members`, so name it with `-p` | `vendored-crates` CI job (`cargo test -p sozu-connector-issuer`) | yes |
| **Integration / e2e** | `crates/testing/e2e/src/tests/*` (registered in `crates/testing/e2e/src/tests/mod.rs`), mocks in `crates/testing/e2e/src/mock/*` | spawns real workers + mock clients/backends; `h2spec` for one conformance test | `cargo test -p sozu-e2e` | yes |
| **Real gRPC e2e** | `crates/testing/e2e/src/tests/grpc_tests.rs` + `crates/testing/e2e/proto/lifecycle_grpc.proto` | Tonic client/server; HTTPS frontend negotiates ALPN `h2` to an h2c cluster, or raw TCP carries h2c unchanged; real Tonic deadline and cancellation release their stream resources | dedicated `gRPC E2E` workflow; `grpc-e2e` feature | yes |
| **Fuzz** | `crates/testing/fuzz/fuzz_targets/*` (out-of-workspace `sozu-fuzz` crate) | nightly toolchain + `cargo-fuzz` | `fuzz` CI job (nightly toolchain, 300 s/target in every full run, see §3); `#[ignore]`-style runtime skip when prereqs absent | no: in the merge queue (300 s/target); daily 900 s sweep in `simulation-sweep.yml` |
| **Deterministic simulation** | `crates/testing/sim/tests/*.rs` (`sozu-sim`), one file per harness; §5 lists them, `crates/runtime-moonpool/tests/` and `crates/testing/differential/tests/` | nothing beyond `protoc`, a C compiler + toolchain; the three crates are outside `default-members`, so name them with `-p` | `cargo test -p sozu-sim -p sozu-runtime-moonpool -p sozu-differential`: every harness on every PR (`udp-simulation` CI job, seeds `0..n`) and every night (`simulation-sweeps` matrix of `simulation-sweep.yml`, from a fresh seed base) | yes |
| **Regression guards** | `crates/proto/tests/log_layout.rs`, and `crates/proto/tests/sans_io.rs`: no other file of `crates/proto/src/` may read the clock or name `mio` (§5) | nothing | run in `cargo test -p sozu-proto`; `log_layout.rs` also echoes as `cargo:warning=` from `crates/proto/build.rs` | yes |

Notes:

- An integration-test file gated as a whole on a Cargo feature declares the
  same condition with `required-features` on its `[[test]]` target, so Cargo
  omits it from builds without the feature instead of emitting an empty 0-test
  executable. `crates/bin/tests/sozu_top_e2e.rs` is `#![cfg(feature = "tui")]` and its
  target in `crates/bin/Cargo.toml` requires `tui`. A gate on a non-feature `cfg`
  (`target_os = "linux"` in `crates/bin/tests/*`) has no manifest equivalent and
  still builds an empty executable where it is off.
- The e2e suite includes H1/H2/TLS/TCP/UDP coverage plus targeted security and
  feature suites; see `crates/testing/e2e/src/tests/mod.rs` for the full module list
  (`h2_tests`, `h2_security_*`, `mux_tests`, `tls_tests`, `tcp_tests`,
  `tcp_sni_tests` (SNI+ALPN passthrough routing, #1279), `udp_tests`,
  `command_channel_security_tests`, `listener_update_tests`, …).
- The TCP SNI-preread sans-io core (`crates/proto/src/protocol/tcp_preread/{mod,shell}.rs`)
  follows the same unit-test + assertion-density pattern as the UDP core (§4):
  a `decided`/`deadline` latch, a `check_invariants()` sweep run at both ends of
  `handle_input`, and one unit test per reachable `RejectReason` variant. See
  `crates/proto/src/protocol/tcp_preread/LIFECYCLE.md` for the full lifecycle.
- **Per-PR sweeps are fixed, nightly sweeps explore.** Every per-PR sweep runs
  seeds `0..n`, so a PR's verdict depends on its code alone and a red seed
  there is one the PR moved into that range. The nightly workflow's
  `seed-base` job draws a fresh random base each run, prints it in the run
  summary, and every nightly sweep starts there (`SOZU_SIM_SEED_BASE`), so each
  night runs seeds no earlier run has tried. A dispatch with `seed_base` set
  reruns a past night's whole campaign. A night that fails on `main` opens one
  issue per failing harness, or comments on the one already open, with the
  command that replays the seed.
- **TCP frontend diff equality.** Equality is semantic set equality of
  complete `TcpFrontend` records (cluster, address, tags, SNI and ALPN), so a
  pure permutation of one cluster's frontends emits no orders from
  `ConfigState::diff`. SaveState/LoadState and `generate_requests` keep the
  faithful stored order of each bucket. The `BTreeSet<TcpFrontend>` projection
  exists only in the debug replay postcondition of `diff`; it does not reorder
  storage or request emission.
- **Allocation budgets.** `sozu-proto`'s unit-test binary has exactly one
  counting global allocator, `test_allocations` in `crates/proto/src/lib.rs`, and every
  unit test that pins a heap-allocation count uses it: take
  `crate::test_allocations::allocations()` before and after the code under
  test and assert on the difference. The counter is thread-local, so the
  harness's other test threads cannot pollute a measurement. Never add a
  second `#[global_allocator]` under `#[cfg(test)]` anywhere in `crates/proto/src`: a
  binary accepts one, and the test build fails with "cannot define multiple
  global allocators" even when both changes merge without a textual conflict.
  Current users: `a_redial_of_an_interned_backend_allocates_nothing`
  (`crates/proto/src/protocol/mux/mod.rs`, [#1564](https://github.com/sozu-proxy/sozu/issues/1564)),
  `a_request_on_a_reused_backend_connection_allocates_nothing` and
  `stamping_a_dialled_backend_allocates_nothing` (`crates/proto/src/protocol/mux/router.rs`,
  [#1579](https://github.com/sozu-proxy/sozu/issues/1579)),
  `a_sharded_selection_allocates_nothing` (`crates/proto/src/backends.rs`,
  [#524](https://github.com/sozu-proxy/sozu/issues/524)),
  `deriving_an_affinity_key_allocates_nothing` (`crates/proto/src/protocol/mux/router.rs`,
  [#524](https://github.com/sozu-proxy/sozu/issues/524)),
  `creating_a_debug_history_allocates_nothing` (`crates/proto/src/protocol/mux/debug.rs`,
  [#1585](https://github.com/sozu-proxy/sozu/issues/1585)), and
  `steady_state_emission_does_not_allocate` (`crates/proto/src/metrics/local_drain.rs`),
  all held at zero. When the code under test triggers bookkeeping that
  allocates for reasons of its own, measure that bookkeeping alone as a
  control and assert on the difference, as the reused-connection test does.
  `a_routed_request_on_a_reused_backend_connection_copies_no_cluster_id`
  (`crates/proto/src/protocol/mux/router.rs`) and
  `a_tree_lookup_allocates_nothing_past_its_route_result`
  (`crates/proto/src/router/mod.rs`, [#1589](https://github.com/sozu-proxy/sozu/issues/1589))
  are of that kind: the first controls only for the debug build's
  `DebugEvent::Str` history push, so any allocation in routing or in the
  per-(cluster, source-IP) gate fails it; the second only for building the
  `RouteResult`, whose cluster id is a shared handle rather than a copy. A budget measured through the public API lives in its own
  `crates/lib/tests/` binary with its own allocator instead, as
  `crates/lib/tests/backend_selection.rs` does.
- **Router hostname resolution is unit-tested with `quickcheck`**
  (`crates/proto/src/router/mod.rs`,
  `qc_router_hostname_resolution_matches_the_documented_semantics`), on top of
  the example-based regression tests pinning individual fixed bugs. The
  property is checked against an ORACLE independent of `pattern_trie` —
  written fresh from `doc/configure.md`'s "Hostname precedence" and "Regex
  hostname segments" sections rather than by calling the trie's own matching
  functions — over a generator biased toward mixed exact/wildcard/regex rules,
  case variation, uppercase regex escapes, alternations, permuted declaration
  order, and a small pool of distinct declared PATHS crossed against every
  declared hostname: the shapes behind sozu#1349, #1351, #1356 and #1377. Path
  varies deliberately — sozu#1351's real symptom (an exact rule leaking onto a
  regex family) is only observable as a routing MISMATCH when two colliding
  fronts declare different paths; pinned to one shared path, the same leak
  still happens but surfaces as a refused insert instead. Two known limits,
  noted in the harness's own doc comment rather than left implicit: it has no
  reproducible seed (`quickcheck` 1.1.0 seeds `Gen` from OS entropy, unlike the
  FoundationDB-style simulators in §5 below), so a CI failure is reproduced by
  re-running with a raised `QUICKCHECK_TESTS`, not by seed replay; and its
  regex anchoring convention (`\A(?:…)\z`, non-capturing) matches
  `doc/configure.md`'s own prose because that prose was itself added by the
  sozu#1356 fix, so that half is a shared convention rather than an
  independent spec — the case-folding half is genuinely RFC 9110 §4.2.3
  derived. `crates/proto/src/router/pattern_trie.rs`'s `qc_insert` is the same
  technique applied to raw trie insert/lookup, independent of routing
  semantics.
- **H2 HEADERS+CONTINUATION reassembly is unit-tested with `quickcheck`**
  (`crates/proto/src/protocol/mux/h2.rs`,
  `reassembly_property::qc_h2_header_reassembly_survives_interleaved_control_frame_flushes`),
  on top of three example-based pinning tests for the individual fixed bugs
  (`a_legitimate_continuation_survives_an_unrelated_window_update_flush` #1397,
  `a_legitimate_continuation_survives_a_graceful_goaway` #1401,
  `a_legitimate_continuation_survives_a_hup_while_draining` #1423). This one
  is a `ConnectionH2` state-machine property, not a pure-function one like the
  router's: it drives a real connection (`test_h2_connection`, a loopback
  socket, a `Pool`, a `Router`) through `readable()`/`writable()`, splitting a
  real HPACK field block into 2..=5 CONTINUATION fragments and, before each
  one after the first, independently choosing one of four interleaves —
  nothing, an unrelated WINDOW_UPDATE flush, a HUP-while-draining event, or a
  `graceful_goaway` — composing all three deterministic triggers
  above (not just two of them, an earlier version of this property claimed to
  but did not) in every order and count `quickcheck` cares to generate. Each
  interleave point also independently chooses to fire at a frame boundary or
  mid-frame — splitting that CONTINUATION fragment's own bytes across two
  separate simulated TCP segments — so the accumulator holds genuinely
  unretired bytes when the interleave lands, not just an empty `zero.storage`
  between whole-frame writes. Deliberately kept OUT of the `fuzz_frame_parser` target
  (§6), which is scoped to the stateless `protocol::mux::parser` functions:
  `ConnectionH2` is a private, stateful type needing a real socket/`Pool`/
  `Router` that the out-of-workspace fuzz crate cannot reach without exposing
  internals it has no other reason to expose, whereas `#[cfg(test)] mod tests`
  inside `h2.rs` already has all of it. CONTINUATION-flood abort (a
  connection GOAWAY) and the discard of a refused stream's header block are
  intentionally not folded into this property — see its own doc comment for
  why — and the discard stays covered by
  `a_refused_stream_keeps_the_hpack_decoder_in_sync` and
  `a_refused_padded_prioritized_stream_keeps_the_hpack_decoder_in_sync`.
- **The H2 write pass's HPACK encoder is unit-tested with `quickcheck`**
  (`crates/proto/src/protocol/mux/h2.rs`,
  `write_pass_property::qc_one_write_pass_prefixes_its_first_header_block_only`),
  on top of the example-based
  `one_write_pass_prefixes_its_first_header_block_only_and_shares_one_encoder`.
  Same `ConnectionH2` state-machine technique as the reassembly property above
  and a deliberate sibling of it rather than a case inside it: that one drives
  the READ path and its oracle is "one decoder stays in sync across a
  fragmented header block", this one drives the WRITE path and its oracle is
  "one encoder, one RFC 7541 §6.3 size-update prefix, N blocks a single peer
  decoder replays in order". One `quickcheck` verdict over two unrelated state
  machines would say nothing about either. It opens 2..=5 streams with real
  HEADERS frames, gives each sozu's own 404 default answer through
  `answers::set_default_answer`, runs ONE `writable()` pass, and checks the
  captured wire bytes. Both properties are invisible to `kawa::h2::converter`'s own
  unit tests, which drive a single `H2BlockConverter` over a single kawa, and
  both became cross-stream rather than structural when the converter was
  scoped to a single `kawa.prepare` call — see LIFECYCLE.md invariant 25. The
  example-based test carries the negative half the property deliberately
  omits: a peer decoder that never saw the first block must FAIL on the
  second, which a generated table size small enough to evict the dynamic table
  would make untrue.
- **RFC 9218 §4 incremental scheduler fairness is unit-tested with `quickcheck`**
  (`crates/proto/src/protocol/mux/h2_scheduler.rs`,
  `fairness_property::qc_incremental_leadership_visits_every_peer_once_per_cycle`),
  on top of the example-based
  `incremental_leadership_rotates_one_position_per_pass` and
  `no_incremental_peer_is_starved_over_a_full_cycle`. A third sibling of the
  two properties above rather than a case inside either: those drive
  `ConnectionH2`'s HPACK decoder across a fragmented read and its encoder
  across one write pass, while this one drives `H2Scheduler`'s round-robin
  cursor across MANY passes, and its oracle is the cyclic successor in the
  generated plan's own ascending stream-id list — computed from the plan, never
  from anything the scheduler returned. One `quickcheck` verdict over three
  unrelated state machines would say nothing about any of them. It generates
  2..=8 same-urgency incremental peers with arbitrary ids and gaps, an
  arbitrary urgency bucket, 1..=4 full cycles, a SECOND multi-peer incremental
  bucket at strictly lower priority, and a distractor set (non-incremental
  peers in the same bucket, lone incremental streams in lower-priority
  buckets) that must not perturb the rotation, then asserts both the exact
  leader sequence — for EVERY bucket it generated, not the main one alone —
  and the starvation bound: every peer leads exactly once per cycle. Of the
  deterministic trio, one fixes four peers over eight passes, one deliberately
  goes to five rather than stopping at two because a rotation bug that swaps a
  pair still looks fair on two streams and starves the fifth, and
  `every_urgency_bucket_rotates_its_own_incremental_tail` drives two buckets of
  two over six passes. That last one is the deterministic half of
  sozu-proxy/sozu#1456: before it, the cursor was one connection-global stream
  id, a trailing bucket was rotated by an id from a foreign range and could be
  permanently static, and the property's generator placed every distractor in a
  strictly lower-priority bucket precisely so its main bucket always led — so
  nothing here could see the frozen bucket. Its wire half is
  `h2_correctness_tests.rs`'s `test_h2_per_bucket_incremental_rotation`. See
  LIFECYCLE.md invariant 26. Each test carries a `TO SEE THIS RED` recipe
  naming the statement to mutate and the panic it produces.
- `crates/testing/e2e/src/tests/fuzz_tests.rs` is a thin integration wrapper that shells out to
  five fuzz targets for 10 s each. It *skips gracefully* (prints a notice,
  returns clean) when the nightly toolchain or `cargo-fuzz` is missing, and
  `fuzz_kawa_h1` also does on a processor without SSE4.2 or NEON, so the
  rest of the e2e suite still runs. CI skips it in the per-cell pipeline (`--skip
  tests::fuzz_tests::`) and runs real fuzzing in the dedicated `fuzz` job
  (nightly toolchain, 300 s per target in every full run, §3), which runs the
  same five at the same time, `fuzz_tcp_clienthello` included (see §6). Another
  target, `fuzz_command_channel` (the command-channel IPC framing, see §6), is
  not yet wired into either the wrapper or the CI job -- that wiring is
  proposed, not added, alongside this target's introduction.

---

## 3. Running the suites

All commands assume `protoc` is installed and the `1.98.0` toolchain pinned by
`rust-toolchain`. CI also builds and tests with stable, beta and nightly: `RUSTUP_TOOLCHAIN=beta` before
a command does it locally, and wins over the file.

### Full local validation chain

Run this before pushing — it mirrors what CI gates on:

```bash
cargo build --all-features --locked
cargo +nightly fmt --all -- --check        # nightly REQUIRED (rustfmt.toml uses `ignore = [...]`)
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features --locked
cargo clippy --all-targets --locked -- -D warnings
cargo clippy -p sozu-sim -p sozu-runtime-moonpool -p sozu-differential --all-targets --locked -- -D warnings  # outside default-members
cargo test --workspace --exclude kawa --locked  # unit + simulation + regression guards + e2e
```

### What CI runs, and when

The whole matrix costs about four hours of machines, so CI runs it once per change, on the tree that lands on
`main`: a merge queue tests each pull request on top of `main` and merges it if the run passes. The
`plan` job of `.github/workflows/ci.yml` chooses the size of a run, and `.github/scripts/ci_plan.sh` holds the rules.
`grpc-e2e.yml` and `protocol-services.yml` run in full on a pull request and in the queue, and the benchmarks in neither.
A change confined to the site, `www/`, is the exception: `plan` answers `site` in the three workflows.

| Event | Run | Left out |
|---|---|---|
| Pull request | `short`: the `msrv-full` cell (build, tests), `lint` (fmt, clippy, doc), two of the nine `proc-observer` cells, the simulations, the in-tree crates, `kawa` on aarch64, `cargo audit`, both `Parity` checks, the systemd unit | the eight other cells, seven `proc-observer` cells, `fuzz`, the release builds, the Docker image |
| Merge queue | `full` | nothing; the Docker image is built without link-time optimisation |
| Push to `main` that the queue tested | `none`: the Docker image, and the jobs a pull request has beside its cell and `lint` | the nine cells, `lint`, seven `proc-observer` cells, `fuzz`, the release builds, `Parity (tests)` |
| Push to `main` that the queue did not test | `full` | nothing |
| Tag | `full` | the Docker image, which `release.yml` builds |
| Any of the first three, when nothing changes under `os-build/` | the run above | `selinux-policy` |
| Any of the first three, when every changed file is under `www/` | `site`: `Site (www)`, `Test hygiene`, `Doc citations`, `Parity (source)`, and the Docker image on the push | everything else |

`Site (www)` is in every run: it takes a minute or two, and fails when a key or a command that the site names leaves the
code, or when `www/wasm`, which compiles files of `kawa` and of `sozu-lib` for the page, no longer builds.
`www/test/router-cases.txt` does not count as the site, because `crates/lib/tests/www_router_cases.rs` reads it.

A pull request can therefore be green and fail in the queue, on another crypto provider or another toolchain for
example, or on a `Dockerfile` that does not build. The queue then takes it out, and the failed job is in the run of
the `merge_group` event. To see such a failure before the queue does, run the cell locally with its flags and its
toolchain (`RUSTUP_TOOLCHAIN`), which are in the matrix of `pipeline-full`, or `docker build .`.
The first link of the image with link-time optimisation is on the push to `main`. A failure there leaves that commit
without an image on Docker Hub, and `docker build .` reproduces it.
`Parity (tests)` holds a pull request to the jobs it has. They repeat all the tests of the initial state but sixteen,
which need ring, OpenSSL or FIPS, so a move that is not declared shows on the pull request.

The simulations run side by side, half as many programs at a time as the machine has processors
(`.github/scripts/test_side_by_side.py`). Those of `crates/runtime-moonpool` and of `crates/testing/differential` wait
in real time, and a busy machine makes them late, so only one of these runs at a time.

The benchmarks (Criterion, bombardier, the logger) are in `.github/workflows/benchmarks.yml` and run on `main` after a
merge, and on a tag. No number they print is compared with a threshold, and no merge waits for them. On `main` one run
goes at a time and the next one measures the latest commit, so when several merges land within the 40 minutes of a run,
the commits in between have no measure: their run is `cancelled`. A regression then shows on the first measured commit
after it, together with the changes of the commits that were left out.

### Jobs that need a GitHub-hosted VM

The self-hosted runners (label `clever-sozu`) give a job neither `sudo` nor a user namespace. The jobs below need one
or both, so they run on `ubuntu-latest`. The comment "Where a job runs" in `.github/workflows/ci.yml` covers the
other jobs of that workflow.

**`proc-observer-e2e` and `proc-observer-full`** run four suites over the nine cells:
`crates/bin/tests/upgrade_fd_inheritance_e2e.rs`, `crates/bin/tests/mutable_commands_runtime_e2e.rs`,
`crates/bin/tests/protected_health_check_refusal_e2e.rs` and
`crates/bin/tests/main_upgrade_compatibility_matrix_e2e.rs`. The cases that start a published release run in the
`crypto-ring` cell only. These suites read `/proc/<main pid>/...` of the main process,
which is non-dumpable, so only root of a user namespace can read it. Cargo compiles as the runner user, and each
compiled test executable then runs through
`sudo setpriv --reuid <uid> --regid <gid> --clear-groups --inh-caps +sys_admin --ambient-caps +sys_admin unshare --user --map-root-user -- <executable>`,
in three stages:

1. `setpriv` switches from root to the runner's UID and GID and keeps one capability, `CAP_SYS_ADMIN`. Ubuntu's
   AppArmor policy lets an unconfined process that holds it create a user namespace.
2. `unshare` creates that namespace and maps the runner, and no other user, to its root. The files the runner owns
   stay reachable, and `CAP_SYS_ADMIN` is lost in the initial namespace. Under a bare `sudo`,
   `--map-current-user` would map the root of the machine instead, and the test could not reach the files of the runner.
3. The test runs as root of the namespace, with capabilities that are valid only there, such as `CAP_SYS_PTRACE`.

Before any Cargo command, the step `Probe the observer user namespace boundary` runs a small script through the same
wrapper. The script checks that it has UID and GID 0, that each of its two ID maps holds the runner's ID alone, and
that it can create a nested user namespace, as some of the tests do. If a check fails, the job fails: nothing is
skipped and there is no fallback.

**`systemd-hardening`** runs `os-build/systemd/test-hardening.sh`, which installs the packaged units with the
`hardening.conf` drop-in and drives them with `systemctl`. That needs `sudo` and a machine that systemd booted.

**`selinux-policy`** runs `os-build/selinux/check-policy.sh` in a container of each distribution whose RPM is supported.
The script compiles the SELinux policy, links it with that of the distribution and checks what the result allows and
refuses. No CI job runs Sōzu under SELinux: `RELEASE.md` has the manual trial.
The job installs packages from the mirrors of these distributions, so it runs only when the change touches `os-build/`,
`ci.yml` or `ci_plan.sh`, on a pull request and in the merge queue alike: no other merge waits for a mirror. `plan`
compares the files with the commit the change starts from, and runs the job when it cannot tell. The merge gate counts
the skipped job as passed only on that answer of `plan`.

### Targeted runs

```bash
# Unit + lib-level tests, the regression guards of §8 included:
cargo test -p sozu-proto -p sozu-lib --locked

# A single test module / filter:
cargo test -p sozu-e2e -- h2_              # all H2 e2e tests
cargo test -p sozu-e2e -- test_udp_        # all UDP e2e tests
cargo test -p sozu-e2e test_upgrade        # worker-upgrade e2e (see doc/upgrade_e2e_tests.md)
cargo test -p sozu-e2e --features grpc-e2e tests::grpc_tests::
                                             # real unary+bidi gRPC over HTTPS/H2 and raw TCP

# TCP/UDP lifecycle regressions against real workers and loopback services.
# Select one exclusive crypto provider, as CI does (`--no-default-features`, or the
# default `crypto-aws-lc-rs` would join `crypto-ring` in the same process):
cargo test -p sozu-e2e --lib tests::tcp_tests::test_tcp_proxy_half_close_starts_fresh_session_for_every_proxy_mode --no-default-features --features crypto-ring -- --exact --nocapture
cargo test -p sozu-e2e --lib tests::metrics_lifecycle_tests::test_old_tcp_session_metrics_do_not_decrement_same_identity_replacement --no-default-features --features crypto-ring -- --exact --nocapture
cargo test -p sozu-e2e --lib tests::udp_tests::test_udp_remove_readd_preserves_old_flow_until_idle_then_reopens --no-default-features --features crypto-ring -- --exact --nocapture

# Deterministic simulations (§5): every harness, then one of them.
cargo test -p sozu-sim
cargo test -p sozu-sim --test udp_simulation
cargo test -p sozu-sim --features simd --test kawa_h1_walk --test kawa_h2_walk
cargo test -p sozu-sim --features simd,tolerant-http1-parser --test kawa_h1_walk --test kawa_h2_walk
```

The focused lifecycle tests above deliberately separate three contracts:

| Boundary | Observable oracle |
|---|---|
| TCP client `shutdown(SHUT_WR)` in plain, PROXY Expect, Relay and Send modes | The old session drains the exact 256 KiB request and then closes at both ends. Plain and Expect expose only the payload to the backend; Relay preserves the client's exact 28-byte PPv2 header before it; Send synthesizes a 28-byte PPv2 header from the accepted client and listener addresses. No response is promised on that old session. A newly opened connection then carries one exact request and response with no replay of the old bytes. |
| Raw TCP cluster remove/re-add with the same cluster id, backend id and address | A held old connection and an active replacement first make the proxy connection gauge `2`. Closing the old one makes the proxy gauge `1`; a causally later replacement response advances `bytes_out`; the replacement's labelled `connections_per_backend` gauge remains `1`. |
| UDP cluster remove/re-add with the same cluster id, backend id and address | `RemoveCluster` stops admission but does not terminate an existing flow: the old client keeps the same proxy-side upstream peer after re-add. A distinct client gets another flow. Idle expiry then balances created/evicted/active as `(2, 2, 0)` and releases both upstream sockets; the original client subsequently creates a fresh flow, yielding `(3, 2, 1)`. |

The TCP half-close contract is a clean-session contract, not transparent retry:
the caller explicitly opens the second connection. The UDP contract differs
because a flow already owns its connected upstream socket; cluster/backend
control-plane replacement affects new admission, while that flow terminates on
its normal timeout, request/response cap, listener shutdown or explicit drain.

### Simulation sweep + single-seed replay

Each harness of §5 has a `*_seed_sweep` test, which runs the campaign its source
declares unless the environment says otherwise. `<KNOB>` is the harness's own,
from the table of §5; the last two variables are shared by all of them.

| env var | effect |
|---|---|
| `SOZU_<KNOB>_SIM_SEED` | run that ONE seed (decimal or `0x`-hex) and print what it does: the replay path |
| `SOZU_<KNOB>_SIM_SEEDS` | how many seeds the sweep runs |
| `SOZU_<KNOB>_SIM_STEPS` | how many steps each seed takes |
| `SOZU_SIM_SEED_BASE` | start the sweep at that seed, rounded down to a multiple of four so the campaign keeps one inclusive seed per four; default `0`, the historical `0..n` range. Sweep only: a replay names its seed |
| `SOZU_SIM_SWARM` | `0` pins every seed to the inclusive all-features configuration; default `1` draws a per-seed swarm subset, see §5 "Swarm configurations" |

A sweep prints the range it runs, and a seed that fails comes with the command
that runs it again alone:

```text
== udp_simulation: 3000 steps for each of 1024 seeds from 0x5eed0000 ==
== udp_simulation failed, replay it with: SOZU_UDP_SIM_SEED=0x5eed01a7 SOZU_UDP_SIM_STEPS=3000 cargo test -p sozu-sim --test udp_simulation seed_sweep -- --nocapture
```

```bash
# Hunt in seeds no sweep has run yet: a local campaign, like the per-PR one,
# starts at seed 0 by default, so re-running it only re-proves seeds already
# proven (the nightly sweep draws its own base each run).
SOZU_SIM_SEED_BASE=0x5eed0000 SOZU_UDP_SIM_SEEDS=1024 \
  cargo test -p sozu-sim --test udp_simulation seed_sweep -- --nocapture
```

### Fuzzing

```bash
# From the repository root (requires cargo-fuzz + nightly):
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_frame_parser
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_hpack_decoder
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_hpack_roundtrip
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_udp_flow
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_tcp_clienthello
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_command_channel
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_kawa_h1

# Bounded run (what the e2e wrapper and CI do):
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_frame_parser -- -max_total_time=300
```

---

## 4. Assertion density (TigerStyle)

The standard, applied to every non-trivial function on a sans-io core, a parser,
a state machine, the mux, or the command channel:

- **≥ 2 meaningful assertions per non-trivial function** — enough to pin down the
  function's contract, not box-ticking.
- **Pre- and post-conditions.** Assert the inputs you require on entry and the
  state you guarantee on exit.
- **Pair assertions (positive + negative space).** Assert what you expect *and*
  what you forbid. A teardown reason is returned **iff** a cap is truly
  exhausted; a flow within both caps must **not** report a cap-driven teardown.
  See `UdpFlow::teardown_reason` (`crates/proto/src/protocol/udp/flow.rs`), which asserts
  both directions of the boundary.
- **A `check_invariants()` full-sweep post-condition** at the end of every public
  state-machine entry point. `UdpManager` runs `check_invariants()` (via the
  `debug_assert_invariants()` wrapper) at the tail of `handle_input` and
  `handle_timeout` (`crates/proto/src/protocol/udp/manager.rs`), so the *entire* data
  structure is revalidated after every mutation, not just the field that changed.
- **`debug_assert!`, not `assert!`, on the datapath.** `debug_assert!` is
  compiled out in release, so it lives in every test/e2e/fuzz/dev build and
  vanishes in production. The release assignment is always unconditional so
  release behaviour is identical to debug (see `UdpFlow::set_phase`, where the
  legality check is `#[cfg(debug_assertions)]` but the assignment is not).
- **Never `assert!`/panic on network-controlled input on the release path.**
  Hostile bytes become a `SessionResult` / `GOAWAY` / default answer + metric +
  log. This is the no-panic rule from `CLAUDE.md > Code style`.

### Where assertion density is *required*

Sans-io cores, parsers, the H2/H1 mux, every state machine, and the command
channel. These are the surfaces where a wrong intermediate value is both easy to
introduce and expensive to debug from a symptom.

### Worked example: the UDP core

`crates/proto/src/protocol/udp/{manager,flow}.rs` is the reference. Both files
are dense in `debug_assert`s, and `manager.rs` has the full
`check_invariants()` sweep. The invariants `UdpManager::check_invariants`
enforces (`crates/proto/src/protocol/udp/manager.rs`):

1. **Table → slab consistency** — every `FlowId` in the routing table points at a
   live slab slot (no dangling keys).
2. **Table injectivity** — no two flow keys map to the same `FlowId`.
3. **`flow_count()` == slab population** — the public count never drifts from the
   real population.
4. **No `Closing` flow persists** in the slab (`close_flow` sets `Closing` and
   removes the slot in the same call). Pair: every live flow is `Established`.
5. **Phase ↔ backend coherence** — a live flow always carries the backend it
   was admitted on. This pair lost its negative half when selection moved into
   the core: there used to be an `AwaitingBackend` phase that carried no
   address, and with no window between admission and backend there is no such
   state left to assert about. A worked example of an assertion whose *subject*
   is deleted rather than weakened — the remaining half still fails if a live
   flow loses its address.
6. **Timer coherence** — `armed_deadline.is_some()` ⇔ at least one live flow
   exists, and when set equals the minimum idle deadline over live flows. The
   deadline index the manager arms from (`UdpManager::deadlines`) holds
   exactly one entry per live flow, at that flow's idle deadline: the sweep
   recomputes the minimum from the slab, so it checks the index against a
   second computation rather than against itself.
7. **Cap / counter coherence** — a flow that exhausted a cap reports a teardown
   reason; a flow within both caps reports none. Plus the high-water bound:
   `flows.len() <= max_flows_high_water` at all times (a `SetMaxFlows` shrink
   sheds *future* flows but does not evict live ones).

Per-method, `flow.rs` adds the monotonic-counter guards (`requests_seen` /
`responses_seen` saturate and never regress), the legal-transition guard in
`set_phase` (one edge remains, `Established → Closing`; the two edges out of
the retired `AwaitingBackend` were deleted so they fall through to the guard's
existing `false` rather than being listed as permitted — a dead allow turned
into a live check), and the refresh-counter guard in
`touch` (a touch *must* advance `timer_gen`). That counter is bookkeeping: a
stale expiry is defeated by deadline revalidation in
`UdpManager::handle_timeout`, which `prop_deadline_revalidation_defeats_stale_close`
(`manager.rs`) exercises.

---

## 5. Deterministic simulation

Each harness is one file of `crates/testing/sim/tests/`, and one campaign:

| Harness | `<KNOB>` | What it drives | Seeds × steps |
|---|---|---|---|
| `udp_simulation` | `UDP` | the UDP load-balancing core, `UdpManager` (`doc/udp_simulation.md`) | 256 × 3000 |
| `tcp_preread_sim` | `TCP_PREREAD` | the TCP SNI-preread core, [#1279](https://github.com/sozu-proxy/sozu/issues/1279) | 256 × 48 connections |
| `h2_simulation` | `H2` | the HTTP/2 core, `ConnectionH2`, bytes in and bytes out over two in-memory queues, [#1359](https://github.com/sozu-proxy/sozu/issues/1359) | 256 × 400 client actions |
| `client_sim` | `CLIENT` | `sozu-client`, pooled and unpooled, over an in-memory socket, against a Sōzu that answers late, badly or not at all | 256 × 60 |
| `metrics_lease_sim` | `METRICS_LEASE` | the metrics cardinality lease of `Aggregator` and the tombstones of removed clusters and backends | 256 × 1200 |
| `backend_selection_sim` | `BACKEND_SELECTION` | HTTP backend selection, `Router::backend_from_request` over a seeded `BackendMap`, [#1684](https://github.com/sozu-proxy/sozu/issues/1684) | 64 × 400 |
| `mutable_commands_simulation` | `MUTABLE_COMMANDS` | the 36 persisted mutation verbs of `ConfigState`: refusals change nothing, `diff` replays from an empty state, and it takes one state of the run to another with no order refused | 16 × 100 |
| `timer_walk` | `TIMER` | the wheel that holds every timeout of a worker, `Timer` | 256 × 600 |
| `command_channel_walk` | `COMMAND_CHANNEL` | the command channel, `Channel`: the sessions of the main process with a worker, a client, the command line or a reader of events, through hot upgrades | 256 × 1500 |
| `pool_walk` | `POOL` | the buffer pool, `poule::Pool`, and its bookkeeping alone, `poule::slots::Slots` | 256 × 400 |
| `checkout_walk` | `CHECKOUT` | the buffers of a worker, `Checkout`, and the pool that lends them, `sozu_proto::pool::Pool` | 256 × 400 |
| `idle_pool_walk` | `IDLE_POOL` | the backend connections of a worker that no session holds, `IdlePool`: which one serves a request, which one closes and when, [#124](https://github.com/sozu-proxy/sozu/issues/124) | 256 × 600 |
| `kawa_h1_walk` | `KAWA_H1` | the HTTP/1.1 of `kawa`: its parser, its converter, the buffer they share and the fields of a connection, against a reader of whole messages | 1024 × 600 |
| `kawa_hpack_walk` | `KAWA_HPACK` | the field blocks of HTTP/2 in `kawa`, `Encoder` and `Decoder`, against a codec written from RFC 7541: changes of the table size, blocks that are lost and blocks that are damaged | 1024 × 200 |
| `kawa_h2_walk` | `KAWA_H2` | the HTTP/2 of `kawa`: its frames, and the messages that a proxy takes from HTTP/2 or HTTP/1.1 and gives to either, or to a client of HTTP/1.0, against a reader of whole connections | 1024 × 400 |
| `certificate_walk` | `CERTIFICATE` | the certificates of an HTTPS listener, `CertificateResolver` and `ConfigState`: which one a client receives after any series of orders, and after a restart | 128 × 150 |
| `router_walk` | `ROUTER` | the frontends of HTTP and HTTPS listeners, `Router` and `ConfigState`: which one a request gets, or a refusal, after any series of orders, and after a restart | 64 × 150 |
| `health_check_walk` | `HEALTH_CHECK` | the two health checkers of a worker, `HealthChecker` and `UdpHealthChecker`, probing simulated backends while their configuration changes | 256 × 600 |
| `tcp_session_walk` | `TCP_SESSION` | whole TCP sessions and the proxy that holds them, `TcpProxy`: the ClientHello preread, the PROXY protocol, the backends they call and `Pipe` | 1000 × 400 |
| `admission_walk` | `ADMISSION` | which connections a worker serves, keeps waiting or refuses, and which sessions it closes for them, `Admission` and `SessionManager` | 256 × 600 |
| `websocket_pipe_walk` | `WEBSOCKET_PIPE` | WebSocket sessions, in the clear and behind TLS: `Mux`, which lets an upgrade pass, `Pipe`, which takes its connections over, and `FrontRustls` | 1000 × 400 |
| `session_start_walk` | `SESSION_START` | the beginning of HTTP and HTTPS sessions, from the accept to the first answer, and the proxies that hold them, `HttpProxy` and `HttpsProxy`: the PROXY header, the handshake of TLS, a TLS connection that breaks, the bytes that tell HTTP/2 from HTTP/1.1, and `request_timeout` | 1000 × 300 |
| `main_process_simulation` | `MAIN_PROCESS` | the whole main process, `CommandHub`, between its clients and its workers, which are those of production and serve clients over HTTP, HTTPS, TCP and UDP: orders, saved states, upgrades, stops and restarts, what the audit trail says of them, and whether everyone is served meanwhile | 256 × 400 |
| `http_session_sim` | `HTTP_SESSION` | whole HTTP sessions, `Mux`: clients and backends that speak HTTP/1.1 or HTTP/2, whose requests, answers, windows, resets, silences and departures may cross at any byte, and whose heads may be longer than a buffer, on a whole worker that may be full | 256 × 400 |

What they share is the library of the crate, `crates/testing/sim/src/`: the
variables of §3, the swarm draw, the registry of known seeds, the verdict, a pair
of Unix sockets held in memory, `Socket`, which its tests compare with a real
pair, the simulated network, the event loop of a worker over it, an HTTP listener on
that loop, the peers that speak HTTP/1.1 or HTTP/2 to it, the TLS of a client, and the
certificates that a listener may show. A
campaign fails when a seed fails, and also when no seed reached a state that the
harness marks as one it must build.

`mutable_commands_simulation` instantiates no worker, socket or TLS provider. It
does not prove main-to-worker fan-out, mixed worker acknowledgements or an
unknown transport outcome: `main_process_simulation` does. Its workers are those of
production, and serve clients over HTTP/1.1, HTTP/2, TCP and UDP, with certificates that
the orders change.

`kawa_h1_walk` and `kawa_h2_walk`, whose messages may come on HTTP/1.1, run several
times, in the PR job and every night, because the HTTP/1.1 parser is chosen in part
when `kawa` is compiled. The default run has the strict parser with its scalar scan,
that of a processor without SSE4.2. Both run again with `--features simd`, the parser
that Sōzu ships, and once more with `--features simd,tolerant-http1-parser`. The PR job
also walks the tolerant parser with its scalar scan. It sets `KAWA_REQUIRE_SIMD` on the
runs with `simd`, so a machine without a vector scan fails instead of walking the scalar
one again.
These features of `sozu-sim` pass on those of `sozu-proto`. A seed that fails says which
parser and which scan it ran, and the features that build them again. A `--workspace`
command also builds `sozu`, whose default features turn `simd` on for everyone.

Beyond its sweep, `h2_simulation` carries five properties that a unit test cannot
state: byte-identical replay of one seed plus divergence across seeds; the
request ULID the core mints being a pure function of the seed; the stream-idle
deadline holding through every millisecond of `crate::timer`'s documented
`(delay_ms + tick_ms/2) mod tick_ms` earliness window (see `duration_to_tick` in
`crates/proto/src/timer.rs`) and retiring the stream only strictly past it; the
concurrent-stream ceiling under one-octet reads and one-octet writes; and
per-stream inbound flow-control credit matching, exactly, the octets the peer
spent on that stream while frame headers straddle reads.

### Two engines

- **`moonpool-walk`** for a pure state machine: no `async`, and a time that is only
  an argument. The harness implements `Model`: a list of weighted actions, how each
  one changes both the core and its model, and what must hold after every step. The
  rest (the seed, the swarm, the log, the replay) is the engine's. `timer_walk.rs`
  is the example. Code that reads and writes a stream it is given fits too:
  `command_channel_walk.rs` gives it a `Socket`, and plays the poller. So do the
  sessions that run on the simulated network below. `main_process_simulation.rs`
  lets the main process run its own event loop, which waits, reads the time and
  launches processes through `System` (`crates/bin/src/command/system.rs`) only.
- **`moonpool-sim`** as soon as the code under test needs a network, a clock
  that moves by itself or `async` code. The harness implements `Workload`.
  `udp_simulation.rs`, below, is the example.

Both run on one thread. When a core can be called from several, the harness plays
the others: they act in the middle of a call, where the core reads or writes what
it shares with them. `pool_walk.rs` does it through the links of the free list
(`poule::slots::Links`). It explores how the calls interleave, not whether the
memory orderings are strong enough.

Code that waits on Tokio's own clock, as `sozu-client` and its pool do, runs
inside a `Workload` on a Tokio runtime whose clock is paused: `client_sim.rs` is
the example.

### A simulated network

A session that holds its sockets needs a network to run on, and
`sozu_runtime_moonpool::net` (`crates/runtime-moonpool/src/net.rs`) is one. `SimNetwork` is a `Network` and
`SimStream` a `Transport` (`crates/proto/src/transport.rs`). The harness plays every
peer, and takes the events when it likes.

It must not be kinder than the kernel. A session that misses an event which comes
once sleeps for ever, and a harness that repeats events never sees it. So these
sockets and their epoll follow the rules of Linux, and
`crates/testing/sim/src/linux.rs` holds them to it: it makes the same random
steps on one of them and on a loopback socket watched by a real epoll, and compares
every answer and every event. `SOZU_NET_SIM_SEEDS` says how many sequences it
draws, from `SOZU_SIM_SEED_BASE`.

`SimListener` is a socket of that network that takes connections, for a proxy that
accepts its clients itself. `SimNetwork::connect` puts a client in its queue, and
`crates/testing/sim/src/linux/listener.rs` compares it with a listening socket of
Linux in the same way.

Several workers can run on that network, each a process of the same machine.
`SimNetwork::another_process` gives the next one an epoll of its own, and
`SimNetwork::share` gives it a listening socket that another one has, as when the main
process replaces a worker. The clients in the queue stay there until one of the two
accepts them, and they are reset if both close the socket first. The comparison with
Linux plays that too, with two epolls.

The world also moves in the middle of a pass: `SimNetwork::meanwhile` runs a step of
the harness before each call of the proxy.

`tcp_session_walk.rs` is the example. `EventLoop` (`crates/testing/sim/src/event_loop.rs`)
serves the events as `Worker::turn` does, with the functions of `sozu_proto::turn`, and
the harness asks two questions that hold for any session. Did each peer get what the
other one sent? And once no event is left, does every session that stays wait for
something that only a peer can do?

`websocket_pipe_walk.rs` asks the same behind TLS. `TlsClient`
(`crates/testing/sim/src/tls.rs`) is the client of such a connection. It counts the
bytes of each record, since the proxy can read none before the whole record is there.

`session_start_walk.rs` has what comes before the first request of an HTTP or HTTPS
session. Each client knows where its PROXY header, its handshake and its request end,
and from which byte on it is wrong. So the harness can ask after every call whether the
session is in the stage that the bytes call for, or waits for room to write the end of
its handshake, and whether a client that was wrong or late was told so. A client may also break its TLS connection, with a damaged record or
an alert, anywhere up to the answer: that has to close the session at once.

All three also tell the worker to stop (`EventLoop::stop`) in the middle of a header, a
handshake, a connect, an upgrade or a tunnel.

These three harnesses look at a session after every call, so they need a loop of their
own. `http_session_sim.rs` looks at what the clients and the backends see, and runs the
worker of production: `Worker` (`crates/testing/sim/src/worker.rs`) holds a
`sozu_proto::server::Worker` whose runtime is in memory
(`crates/runtime-moonpool/src/in_memory.rs`). The harness plays its main process, which sends
the clusters and the backends as orders on the command channel and checks each answer.
The worker accepts its clients itself, so some wait at the door of a full worker, some are
let go, and others lose their session to make room. The harness reads in the counters how
many were, and accepts no more than that. Several of these workers can share a thread, each
with its own clock, timers, metrics and logger. Take this worker for a new harness, unless
it has to see a session between two calls.

### A worker on Moonpool

`crates/runtime-moonpool/` (`sozu-runtime-moonpool`) is the second runtime of a worker,
for tests only. `MoonpoolNetwork` stands where mio does: it implements `Network` over the
`Providers` of `moonpool-core`, and its `epoll_wait` is the one wait of the loop. The
worker still has the sockets and the epoll of the simulated network above. The runtime
carries the bytes between them and the streams of Moonpool, and Moonpool carries them to
the other machines, with its delays, its cuts and its resets.

Two rules keep it from hiding a bug:

- **The wait only ends on an event of that epoll or on the deadline.** Moonpool wakes the
  network far more often than Linux would wake the worker. If one of these wake-ups
  reached it, a wake-up that the worker forgot would do no harm, and nobody would see it.
- **It is compared with Linux as a whole.** `tests/linux.rs` makes the steps of
  `linux.rs` and of `linux/listener.rs` (`crates/testing/sim/src/`) on both ends of a connection that crosses
  Moonpool, and on a loopback socket. `SOZU_NET_SIM_SEEDS` says how many here too.

`tests/moonpool.rs` holds what Moonpool 0.9 does otherwise than Linux: no application can
send a reset, a peer that closed answers nothing to what still comes, and a reset takes
back bytes that had arrived. These tests fail the day it changes, and then the comparison
can play less by itself.

`MoonpoolWorker` is a whole worker over that network: `sozu_proto::server::Worker`, the one
that `Server` runs on mio, with the clock of the providers and a channel held in memory.
`MainProcess` is the other end of that channel, and gives it orders. Its loop fails when a
wait ends with neither an event nor its deadline, so the first rule holds in every run.
A worker leaves its timers and its metrics to its thread: give each one a thread.
`tests/worker.rs` is the example.

```bash
cargo test -p sozu-runtime-moonpool
```

### The same traffic on mio and on Moonpool

A worker on Moonpool is worth something if it does what the one of production does.
`crates/testing/differential/` (`sozu-differential`) plays each scenario twice: through
`Server`, on real sockets and in real time, then through `MoonpoolWorker`, on a network
that delays and cuts, in virtual time. The clients and the backends are written once, over
the traits of `moonpool-core`, and run on tokio in the first case. Then it compares

- what each client and each backend received, message by message, and how each connection
  ended;
- each line of the access log, without its times, and without a number of bytes that depends
  on who is faster;
- every counter and every gauge of the worker, but those of the process, of the buffers and
  of the seconds that go by.

But for `orders_on_both`, `health_on_both` and the two harnesses of datagrams, no model says
what a worker has to answer, so a bug that both runs show alike passes, unless a peer waits
for nothing, receives a wrong byte, the answer to another request, or no HTTP at all: each of
these fails a run by itself. So does a request that has no line in the access log, or two, or
another id (`Sozu-Id`) there than its backend and its client heard, and a gauge of requests or
of draining sessions that is not 0 once nobody is left. The harnesses of `sozu-sim` are for the
rest.

**A scenario leaves nothing to chance.** Two right workers can differ when who is faster
decides, and such a difference would teach us to look away. `Scenario` lists the cases, and
draws none of them. When a seed differs, ask first whether the scenario allowed it.

A run on mio waits for real deadlines, so a sweep plays six scenarios at a time. Its
scenarios bear a machine with four times as much to do as it has processors. The ones of
`health_on_both` mostly wait for the next probe, so it plays a hundred.

`https1_on_both` is the traffic of `http1_on_both` over TLS, up to who says goodbye
(`close_notify`) and when. Its clients are `rustls`, as the ones of `sozu_sim::tls`, and
their record says which version, key exchange, protocol and certificate the worker chose.

`http2_on_both` has HTTP/2 on one side of the worker or on both, with small windows, frames cut
in pieces, trailers and requests that one side gives up on. Its peers write and read frames
with the endpoint of `sozu_sim::peer::http2`, which shares nothing with `kawa` but its HPACK
coder. The number of DATA and WINDOW_UPDATE frames depends on who is faster, so it is not
compared: the messages are, and the bytes that each side wrote and read.

`tcp_on_both` relays bytes for two peers that speak at the same time and end in every way. A
PROXY header comes from the client, goes to the backend, or both: handed over, or replaced by
another one that has to name the same client. Two times in three the listener chooses the
cluster by the name in a ClientHello. The peers then have a session of TLS, of which the
worker opens nothing, or the client goes on behind that message without a wait. In the three
comparisons of HTTP, one time in four the clients come through a proxy that sends such a
header.

`orders_on_both` changes the worker while it serves. A seed draws up to a hundred acts, and
each is over before the next one starts: an order of the main process, or what one of six
clients does over HTTP/1 or TCP. Listeners, clusters, frontends and backends come, change and
go, sources have limits, sessions are closed, and the worker stops in the end, with clients or
without. In half of the seeds it has less room than there are clients, of connections or of
buffers, so it closes who rests, refuses who comes, or leaves who waits outside. Here a model
does say what has to come of each act (`crates/testing/differential/src/changes/model.rs`),
and the comparison is with it as much as between the two runs. After each order the worker
has to hold the state that its main process holds, by the hash of each cluster.

`health_on_both` is the traffic of `orders_on_both` with health checks. Clusters get a check,
another one, or none, and the backends answer probes with a right or a wrong status, half an
answer, nothing, a close or a reset, or listen no more. The model says which backends the
worker has to take out and which it has to bring back, within how long, and that it says
nothing else. A client is never served by a backend that is out, unless they all are and the
cluster still serves then. On Moonpool the time of each probe is checked as well: none leaves
before its interval is over, or ends after its deadline, and none comes once its check is gone.

`udp_on_both` sends datagrams. Clients that share an address or a network open flows, their
backends answer, stop and come back, and orders of every kind come meanwhile. A crowd of 80
comes at once now and then, which is more than the worker reads from a socket before it looks
at the others, and somebody is served over HTTP beside it. A model
(`crates/testing/differential/src/flows/model.rs`) says where each datagram goes, with or
without a PROXY header, which flows end, and what the worker counts, one datagram at a time.

`moonpool-core` 0.9 has no datagram, so `DatagramNetwork` (`crates/runtime-moonpool/src/datagrams.rs`)
carries them between the sockets of the worker and those of its peers, in the virtual time of
Moonpool. It can lose some, double others, let them cross or bring many at once, which nobody
could observe on real sockets. So `udp_with_losses` plays on Moonpool alone, and compares the
worker with what the network says that it carried: the worker makes no datagram and keeps none,
mixes no two flows, ends none without a reason, and counts each datagram that it does not send.
Once the network is well again, every client is served.

Each of the eight also checks that a seed tells one story: another process plays the same
seeds on Moonpool, from the last to the first, and each worker gets the same events at the same
times. The keys of TLS are drawn from the system, and nothing that the worker sees depends on
them. A harness that waits for two things at once does so with `select_biased!`:
`futures::select!` looks first at a branch that depends on the other threads of the process, so
clippy refuses it (`clippy.toml`).

```bash
cargo test -p sozu-differential
SOZU_HTTP1_ON_BOTH_SIM_SEED=0x40 cargo test -p sozu-differential \
  --test http1_on_both seed_sweep -- --nocapture  # both records; RUST_LOG=debug for the logs
```

**A conversation is a scenario that is written.** A seed may never draw the one case that
matters, such as a backend that closes a kept connection as a request leaves for it.
`crates/testing/differential/tests/conversations/` writes these cases down, step by step:

```rust
http(
    "kept_connection_that_ends_behind_a_byte",
    [
        exchange(client(0), backend(0)),
        asks(client(0), backend(0)),
        vec![backend(0).sends("H"), wait(A_MOMENT), backend(0).ends()],
        is_told(client(0), "HTTP/1.1 502 Bad Gateway\r\n"),
    ]
    .concat(),
)
```

`https(name, steps)` is the same behind TLS, `http2` and `https2` have clients that speak
HTTP/2, and `served_in_http2` gives them such backends: a step is then about a stream,
`client(0).on(3)`. A client goes through a handshake before its first step, unless this step
is about the handshake (`greets`, `greets_in_vain`, `connects`).

The main process takes a step too: an order that the worker follows (`order`), answers with
something (`order_that_tells`) or refuses (`order_in_vain`), a look at what the worker counts
by then (`counts`), or a stop. The limits of the worker, which no order gives, are in
`where_the_worker_has`. `beside` gives the host `served` more backends, and
`backend_is_removed` takes the first one away.

Behind its steps a conversation can say what the access log has (`is_logged`, a part of each
of its lines, and no line more) and what the worker counted (`ends_with_counts`). The id of
the first request that somebody hears of is written `ID-0`, the next one `ID-1`.

A step starts once the one before is over, and a peer that hears something else than its step
says fails the run, on either runtime. On Moonpool a step also has to follow within 200
milliseconds of virtual time, and the time of its bytes: a worker that missed an event wakes
within a second for another reason, and nobody would notice. A conversation where a deadline
has to pass says so (`within`, `where_zombies_last`, `waits_for_a_deadline`).

`backend(1)` is the second connection that the worker opens, so a conversation also says which
connection carries a request. Each is played once on mio, and over three networks on Moonpool.
The [parity matrix](parity-matrix.md) names them: [the column of the second
runtime](#parity-with-the-initial-state) says how.

```bash
SOZU_CONVERSATION=tunnel cargo test -p sozu-differential \
  --test conversations seed_sweep -- --nocapture  # that one alone, and what everybody heard
```

### Worked example: the UDP simulation

`crates/testing/sim/tests/udp_simulation.rs` is a VOPR/FoundationDB-style
deterministic simulation of the sans-io UDP core, driven by
[`moonpool-sim`](https://crates.io/crates/moonpool-sim). The full design is in
`doc/udp_simulation.md`; the essentials:

**How it works.** The harness is a moonpool `Workload` run across many seeded
iterations. moonpool supplies the seeded RNG (`ctx.random()`), the virtual clock
(`ctx.time()`), and the `buggify` fault-injection vocabulary; the workload draws
one weighted-random action from an adversarial grammar (client/backend datagrams,
changes of the backend set, clock advances, reconfig storms, cap shrinks below the live
count, aborts, drains, mass teardown) and steps the **synchronous** sans-io
`UdpManager` between awaits. The core takes a `std::time::Instant`, so a base
`Instant` is captured once per seed and moonpool's elapsed `Duration` is added to
it (the core only compares Instants relatively, so the run stays a pure function
of its seed). After **every** action the workload fully drains `poll_output()` to
`None`, folding outputs into a shadow model that tracks active-flow accounting.

**Invariants checked.** Two layers fire on every step:

- The core's own `debug_assert` invariants (the seven in §4) fire for free inside
  each `handle_*` call.
- The harness adds model-level invariants after each fully-drained step:
  `flow_count()` never exceeds the high-water mark of any cap ever set;
  `poll_output()` is `None` after draining; `poll_timeout()` is coherent with
  `flow_count()`; **model balance** — `created_seen − evicted_seen ==
  flow_count()` (no underflow, no leak); and no panic for any input. A **final**
  clock jump past every idle deadline + `close_all` must drain the manager to zero
  (`flow_count() == 0`, `poll_timeout() == None`, `created == evicted`).

**Buggify.** `buggify_with_prob!(p)` is moonpool's FoundationDB-`buggify`
primitive: with low per-call probability it injects an *extra* adversarial event
(a backend set emptied then refilled, a reconfig burst, a `max_flows` shrink to
a tiny value, a giant clock jump). It runs only under simulation, never in production.

**Replay.** The invariant that panics prints the seed and the step, and the sweep
prints the command that replays them (§3). Seed *values* are moonpool's own: they
are not portable from one of its versions to the next. A separate
`udp_simulation_is_deterministic` test asserts that the same seed yields a
bit-identical tally, guarding against a hidden nondeterministic dependency
leaking into outputs.

### Swarm configurations (Groce et al., ISSTA 2012)

Every harness but `backend_selection_sim` and `mutable_commands_simulation` runs
**swarm testing**
([Groce et al., ISSTA 2012](https://users.cs.utah.edu/~regehr/papers/swarm12.pdf)):
instead of every seed exercising the single all-features workload grammar, each
seed draws a random **configuration** — a subset of the generator features —
from its own seeded RNG *before the first operation*, so the configuration is a
pure function of the seed. Feature omission pays twice: omitting a *suppressor*
lets the workload reach states the full grammar repairs too eagerly, and any
omission concentrates the seed's step budget on the surviving features (the
paper's active-suppression and passive-competition mechanisms).

**What a feature is here.**

- `udp_simulation.rs`: an entry of the weighted `Action` grammar
  (`ACTION_TABLE`). Each buggify arm is tied to its sibling feature (backend-set
  churn makes no sense in a configuration without `ChangeBackendSet`) and is
  skipped — never redrawn — when that feature is off.
- `client_sim.rs`: what a caller does next (`Step`), or what Sōzu does with a
  request (`Reply`). A seed draws one configuration of each.
- `tcp_preread_sim.rs`: a scenario generator (`GENERATOR_TABLE`), plus the one
  genuinely orthogonal **fragmentation** axis (off → every delivery is
  one-shot, and the forced drip generator leaves the pool). The other
  ClientHello axes (SNI shape, ALPN, GREASE, ECH, multi-record, proxy prefix)
  are embodied by their carrier generators — toggling one inside a directed
  generator would invalidate its expected terminal. The 2% buggify byte-flip
  stays always-on: it is a wire-level fault, not a grammar feature.

**Classification.** A feature is MANDATORY (bootstrap/observation the workload
cannot run without — always retained), OPTIONAL, or a SUPPRESSOR (it repairs
the very state another bug needs — the paper's `pop` call to a stack-overflow
bug):

| Simulator | MANDATORY | SUPPRESSOR | OPTIONAL |
|---|---|---|---|
| UDP | `ClientDatagram` — the sole flow creator; without it every shadow-model invariant is vacuously green | `Drain`, `CloseAll`, `AbortFlow`, `SetMaxFlows` — each evicts flows, resets the manager, or sheds future admissions, repairing the very full-table state a capacity bug needs | `ChangeBackendSet`, `BackendDatagram`, `AdvanceClock`, `ReconfigCluster`, `SetMaxRx` |
| TCP preread | none — `SniPrereadCore` is fresh per connection, and the harness machinery (replay checks, coverage tally) is observation, not a feature | none — no state survives a connection, so nothing can suppress across connections; the swarm benefit here is pure passive competition | all 25 generators, plus the fragmentation axis |
| Client | `Send` and `Answer` — without a request that gets its answer, no connection serves twice | `Restart`, `Silent`, `Cut`, `Close`, `AnswerThenClose`, `UnknownStatus`, `Garbage`, `Extra` — each ends a connection, and the one that replaces it holds nothing left over | `SendTooLarge`, `Hurry`, `Abandon`, `Rest`, `SpoilIdle`; `Burst`, `Late`, `LastMoment`, `Stall`, `Deaf` |
| Metrics lease | `LeaseApply` — the sole lease creator; `RemoveCluster` — the sole tombstone armer; `EmitClusterMetric` — the sole resurrection prober; omitting any of the three makes an entire assertion class vacuously green | `LeaseClear`, `LeaseTick`, `AddCluster` — each shrinks the lease table or clears a tombstone, repairing the very full-table / still-tombstoned state a capacity or resurrection bug needs | `EmitBackendMetric`, `RemoveBackend`, `SetDetail`, `TableCapacityStress`, `BoundaryExpiry`, `RenewalAuthGate` |

**Per-seed draw and campaign composition.** Campaigns run an explicit range of
`n` consecutive seeds, `0..n` unless `SOZU_SIM_SEED_BASE` moves its start (the
nightly sweep draws a fresh base each run; a base is rounded down to a multiple
of four), and seeds divisible by four keep the inclusive all-features
configuration `C_D` (the paper is explicit that swarm
subsets complement, never replace, it: a bug needing `k` specific features
together appears in a coin-toss subset with probability `1/2^k`). The other
seeds include each optional feature with 50% probability, renormalize the
remaining weights over the survivors, and repair an all-off or all-on draw to
a non-empty proper subset. Every sweep — the per-PR job (64 UDP / 512 TCP
seeds) and the nightly deep swarm — therefore reserves exactly one inclusive
run in each four-seed cohort; shorter final cohorts start with their inclusive
run. `moonpool-walk` draws its own: each action is on for one seed in two, and no
seed is set apart for the full grammar.

**Replay contract.** The drawn configuration is printed as one canonical
`swarm-config sim=... seed=... mode=... features=[...] total_weight=...` line
before the workload runs, byte-identical across replays of the same seed (the
`*_swarm_config_is_stable_across_draws` tests assert the stability). A failing
seed replayed with `SOZU_UDP_SIM_SEED` / `SOZU_TCP_PREREAD_SIM_SEED` /
`SOZU_METRICS_LEASE_SIM_SEED` therefore always shows its configuration.
`SOZU_SIM_SWARM=0` (shared by every simulator) disables the draw
entirely — zero extra RNG consumption, byte-identical to the pre-swarm
grammar — so a swarm campaign and an all-features campaign of identical seed
count can be compared directly. The pinned `*_replays_known_seed` smoke tests
run with swarm off for the same reason.

**Coverage gate placement.** The TCP per-class gate
(`CoverageTally::assert_full_coverage`) is asserted on the MERGED campaign
tally, never per seed: a single swarm seed legitimately cannot reach every
`RejectReason` class, but the sweep still must, and still fails loudly when it
does not. If a swarm subset trips an invariant, that is the point of the
exercise: report the failing seed and its printed configuration — never weaken
the assertion or the gate. The metrics-lease simulator's `CoverageTally` (its
thirteen `LeaseApplyOutcome`/`LeaseClearOutcome`/tick/tombstone classes,
including `TableFull`, `TtlOutOfRange`, and the exact-boundary expiry) follows
the same merged-tally placement.

### Seeds that failed once

`crates/testing/sim/seeds/known-failing.toml` keeps them, each with the bug it
found; its header says what an entry holds. A sweep runs those of its harness
before its own campaign, on every PR and every night, and they must pass: the PR
that fixes a bug adds the entry, unless every PR already runs that seed. It does
not replace the regression test of that bug. A seed is only a schedule, and it
draws another one as soon as its workload or moonpool changes: remove an entry
once it no longer replays what it found.

### Code that can be simulated stays so

A file that reads the clock or names `mio` cannot be simulated.
`crates/proto/tests/sans_io.rs` lists the files of `crates/proto/src/` that still
do, tests set aside, and fails for any other. A new file takes
its time as an argument (`now: Instant`) and leaves the sockets to its caller. The
lists only shrink: the test also asks to remove a file that no longer needs its
entry.

What drives a core, or measures what it did, has no caller to give it the time:
`Mux`, `SessionMetrics`, the timer wheel. It reads `sozu_proto::clock`, one clock
per worker thread. In production it is the system's. A harness holds a
`clock::GivenClock` for the length of a run and moves it with `advance`, so all of
them see the same instant. `sans_io.rs` lists these files too.

The clock is not the only thing that a worker has for its whole thread: its timers, its
metrics and its logger are there too. A harness that runs several workers on one thread
keeps each in a `GivenThread` (`crates/proto/src/thread.rs`), which puts the variables of
this worker in place for the time of a turn. `sans_io.rs` also fails when a
`thread_local!` is neither swapped there nor listed with what makes it harmless.

### Recipe: adding a simulator over another core

1. **Make the core sans-io.** Inject the clock (`now: Instant`) and any hash seed
   at construction; remove `Instant::now()` and `rand` from the datapath.
2. **Pack it with assertions** plus a `check_invariants()` full sweep at the end
   of every public mutating entry point (§4).
3. **Write the harness**, one file in `crates/testing/sim/tests/`, with the engine
   that fits (see "Two engines"). Bias a weighted action grammar toward the
   adversarial transitions (reconfig, cap changes, teardown), step the core, and
   fold its outputs into a simpler model.
4. **Declare a `Campaign`** and call its `sweep` or its `walk` from one test named
   `*_seed_sweep`. The variables of §3, the known seeds and the replay command
   come with it.
5. **Add its line to the matrix of `.github/workflows/simulation-sweep.yml`**, with
   the seeds and steps of a night: a unit test of `sozu-sim` fails until it is
   there. The PR job needs nothing: it runs every harness.

What the PR must show before a harness is merged:

- **It finds a real bug.** Revert a merged fix, or plant one, and say which seed
  found it. A harness that has never failed proves nothing.
- **It drives production code**, against a model simpler than that code.
- **It is deterministic.** A test runs one seed twice and compares everything the
  two runs did.
- **It proves what it explores.** Mark each rare state with
  `moonpool_sim::assert_sometimes!` or `moonpool_walk::sometimes!`: the campaign
  fails when none of its seeds reaches it.
- **Production pays nothing for it**: no dependency, no `async`, no clock read.

`crates/testing/sim/tests/metrics_lease_sim.rs` (the metrics cardinality-lease core,
`Aggregator::lease_apply`/`lease_clear`/`lease_tick` plus the cluster/backend
removal tombstone) is a worked example of this recipe end to end: step 1
required parameterising `lease_apply`'s clock (it previously read
`Instant::now()` directly, unlike its sibling `lease_tick`) before the
simulator could exist at all. Its module doc comment names four traps this
project has already paid for and expects not to repeat — a leaked host-clock
read reading as vacuously deterministic under virtual time, a pinned seed
that silently keeps drawing fresh ones, a shadow model that never inspects
the core's actual output, and chaos that is on by default but rarely fires —
read it before adding another simulator.

The H2 mux (`crates/proto/src/protocol/mux/`) is no longer a stated direction:
`crates/testing/sim/tests/h2_simulation.rs` drives `ConnectionH2` under the same recipe, and it
is now byte-in / byte-out like every other simulator here. It got there the hard
way, and the transition is the recipe's own promise collected: the harness used
to supply an in-memory `SocketHandler` carrying a connected loopback
`mio::net::TcpStream` it never read or wrote, because
`SocketHandler::socket_ref` returns that concrete OS type. `ConnectionH2` lost
its `Front` parameter to `H2Shell` (issue #1339 Q10), and the placeholder, its
peer and the `mio` dev-dependency all disappeared while **the scenario grammar
and every assertion stayed exactly as written** — only the driver was rewritten.
That is the "swap the driver, keep the scenarios" promise each sub-machine
extraction makes, and this is the first time it has been collected in full.

**`Pipe`, the three PROXY protocol states and the ClientHello preread**
(`crates/proto/src/protocol/pipe.rs`, `crates/proto/src/protocol/proxy_protocol/`,
`crates/proto/src/protocol/tcp_preread/shell.rs`) keep the connection inside them, so they
ask for less of it instead: any `Transport` (`crates/proto/src/transport.rs`) will do.
The socket of a worker is one (`MioStream`, `crates/runtime-mio/src/socket.rs`), and so is a
connection held in memory, whose reads, room and events the harness decides. The
trait's documentation is the contract such a connection has to keep, the
edge-triggered events first. Their `splice(2)` twins are the exception: they move
bytes between descriptors, so only real sockets test them.

**`TcpSession` and `TcpProxy`** (`crates/proto/src/tcp.rs`) dial their backends, so they
take the `Network` that does it as a parameter, and both connections of a session are
streams of that network. `TcpProxy::create_session` starts a session on a connection that
the harness made. What the listeners accept on comes from the same network
(`Network::listen`), and stays with the proxy (`crates/proto/src/listen_socket.rs`): a
network that has none leaves these calls out, and its harness makes the connections of
the clients itself.

**`HttpSession` and `HttpsSession`** (`crates/proto/src/http.rs`,
`crates/proto/src/https.rs`), with their proxies, do the same from
`HttpProxy::create_session` and `HttpsProxy::create_session` on: the PROXY protocol header,
the preface of HTTP/2 or the TLS handshake, the multiplexer, then the tunnel of an
upgrade. The network's streams answer two more questions, `HttpStream` and
`HttpsStream` (`crates/proto/src/transport.rs`): what the multiplexer makes of a
connection, which a worker names after its session for the log, and what carries the
TLS of a client over one.

**Backend selection and backoff** take their time and randomness from the
caller too (#1684), so a simulator that reaches them drives them from its own
clock and seed. Every selection entry point takes `now`:
`BackendMap::backend_from_cluster_id`, `reserve_backend`,
`reserve_sticky_backend` and `backend_from_cluster_id_with_key`,
`BackendList::next_available_backend`,
`Backend::can_open`, and the `RetryPolicy` and `PeakEWMA` methods beneath
them. Randomness comes from one generator per `BackendMap`:
`BackendMap::with_seed(seed)` seeds every cluster's `Random` and `PowerOfTwo`
policy and every backoff jitter from `seed`, where `BackendMap::new` seeds it
from the OS once. The HTTP mux and the TCP proxy draw the jitter of a failed
connection from that generator too. Build backends with `Backend::new_at(.., now)`:
`Backend::new` is the production default and stamps the clock of the worker, which
the connection-time average decays from.

The mux's own seam into selection is `router::BackendSelector`, which
`Router::backend_from_request` borrows for one call. A selector answers a
`BackendId` and never a socket (#1684): the embedder dials, so a simulator can
implement one without an OS socket type. Such a selector numbers its backends
itself and mints their ids with
`BackendId::new(slot, backend_id, address)`; the worker's mux mints through
the session's `BackendRegistry` instead. Whatever implements it must keep the
reservation rule of `mux/LIFECYCLE.md` §9 invariant 14: selecting counts the
connection, and a dial that fails releases it.

`crates/testing/sim/tests/backend_selection_sim.rs` is the worked example, and the recipe for
driving selection from a simulator:

1. **Build the backend set from the seed.** `BackendMap::with_seed` with a value
   drawn from moonpool's RNG, and every backend with `Backend::new_at(.., base)`
   at one base `Instant` captured per run.
2. **Keep the clock yourself.** Hold a `Duration` offset advanced only by seeded
   draws and pass `base + offset` to everything that takes `now`. As in
   `h2_simulation.rs`, `Workload::run` never awaits, because `BackendMap` holds
   `Rc`s and moonpool's `Workload` future must be `Send`.
3. **Own the selector.** Implement `router::BackendSelector` over the map's
   `reserve_backend` / `reserve_sticky_backend`, numbering slots in minting
   order and minting ids with `BackendId::new`. Then play the embedder: decide
   whether each dial connects, call `Backend::release_failed_dial` with the
   map's `rng()` on a failure, and `set_connection_time` plus
   `retry_policy.succeed` on a connect.
4. **Shadow the reservation rule.** Count `+1` per selection, `-1` per failed
   dial and per close, and compare with every backend's `active_connections`
   after every step.
5. **Time the requests as the mux does.** `RequestLatency::hold` on each request
   that waits for a dial, which lasts over several steps, then `release` or
   `withdraw`. `requests_sent` on each one that finds a connection, `asked` when the
   last of it is there, at once or later for an upload, then
   `answered`, `failed` or `given_up`, once, at a later offset. That is what
   `LoadMetric::RequestLatency` compares. It shares the requests, so no choice is
   wrong alone: compute the share of each candidate just before it, from the
   requests that the harness itself gave to the backend, and add up what each one
   is owed. `LEAST_LOADED` chooses the one that is owed the most. `POWER_OF_TWO`
   draws, so judge its choices over all the seeds of a sweep.
6. **Trace decisions, never instants.** Record the cluster, backend, slot and
   sticky answer of each selection and every reservation, release and close.
   The determinism guard runs eight seeds twice each and requires byte-identical
   traces, then checks absolute values: selections, failures and closes all
   happened, at least one cluster used a map-seeded policy, and a fresh
   backoff window closes exactly one second later on the harness's clock. That
   last check is the one a leaked `Instant::now()` fails, because two runs that
   both read the wall clock would still agree with each other.

Replay one seed and print its trace with
`SOZU_BACKEND_SELECTION_SIM_SEED=<seed>`; `_SEEDS` and `_STEPS` widen the sweep.

---

## 6. Fuzzing

The out-of-workspace `sozu-fuzz` crate (`crates/testing/fuzz/`) has seven cargo-fuzz targets
(`crates/testing/fuzz/fuzz_targets/`), each defending a network-facing parser or state machine:

| Target | Surface | Defends against |
|---|---|---|
| `fuzz_frame_parser` | H2 frame parser (`protocol::mux::parser`, RFC 9113 §6) | length-confusion / framing CVEs (`ensure_frame_size!`); parser must reject via `H2Error`/`nom::Err`, never panic |
| `fuzz_hpack_decoder` | HPACK decoder (RFC 7541, `sozu_proto::protocol::mux::hpack`) under three dynamic-table profiles, plus a raw Huffman decode | header-block oversize and incomplete-update flaws; resize/eviction paths; Huffman padding and EOS |
| `fuzz_hpack_roundtrip` | HPACK encoder → decoder over a script of fields, representations, Huffman flags and size updates | encoder/decoder dynamic-table drift; Huffman encode/decode asymmetry |
| `fuzz_udp_flow` | the sans-io UDP core + flow-key extraction + PPv2 DGRAM framing | flow-count overrun, gauge underflow, fd/slab leak; reuses the same invariants the simulator asserts |
| `fuzz_tcp_clienthello` | the sans-io TCP SNI-preread core (`protocol::tcp_preread`, [#1279](https://github.com/sozu-proxy/sozu/issues/1279)) — TLS record/ClientHello parsing, PROXY-v2 stripping, SNI/ALPN routing | the core mutating the fed byte window, a latched terminal verdict (`Routed`/`Reject`) changing on a later call, `NeedMore` reappearing after a terminal, `content_offset` exceeding the fed window, a `NeedMore` deadline regressing across calls |
| `fuzz_command_channel` | the command channel's length-delimited IPC framing (`sozu_command_lib::channel::Channel`, `crates/command/src/channel.rs`) — `try_read_delimited_message` (reached via the public, purely in-memory `read_message()`) and `write_delimited_message`, against truncated frames, an under-delimiter/zero/oversize/split-across-boundary declared length, and valid frames followed by garbage | a `read_message()` call increasing pending data; a successful decode not consuming exactly the declared frame length; `MessageLengthUnderDelimiter` not dropping exactly the delimiter to resync; `MessageTooLarge` consuming bytes or growing the buffer before rejecting; byte-conservation drift between fed and consumed bytes; a write/read round trip losing the encoded `id` |
| `fuzz_kawa_h1` | the HTTP/1.1 parser of `kawa` (`kawa::h1::parse`), a request or a response cut in two reads, and its six classes of characters | the vector scan (SSE4.2, NEON) ending a token at another byte than the scalar one; a parser that ran the same scan on both sides |

Run a target locally (from the repository root, nightly + `cargo-fuzz` required):

```bash
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_udp_flow
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_tcp_clienthello
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_command_channel
cargo +nightly fuzz run --fuzz-dir crates/testing/fuzz fuzz_kawa_h1
```

**CI.** The dedicated `fuzz` job (`.github/workflows/ci.yml`; nightly
toolchain — cargo-fuzz requires it — at the date that `NIGHTLY` pins there and in
`simulation-sweep.yml`; a comment in `ci.yml` says why and how to move it) installs `cargo-fuzz` and runs the five
wired targets — `fuzz_frame_parser`, `fuzz_hpack_decoder`,
`fuzz_udp_flow`, `fuzz_tcp_clienthello`, and `fuzz_kawa_h1` — at the same time, for 300 s each, in every full run (§3),
uploading any crash artefacts from `crates/testing/fuzz/artifacts/`. Its machine is an `x86_64`
one, so `fuzz_kawa_h1` fuzzes the SSE4.2 scan only, there and in the nightly sweep below:
the tests of `kawa` in the `kawa-aarch64` job cover the NEON scan. The per-cell pipeline
skips the e2e `fuzz_tests` wrapper to avoid rebuilding the fuzz crate under
every crypto-provider cache; the wrapper's 10 s smoke runs (§2),
`fuzz_tcp_clienthello` included, still cover local `cargo test -p sozu-e2e`
invocations. The daily-scheduled `simulation-sweep.yml` widens all five
targets to `fuzz_seconds` (default 900 s) via its `extended-fuzz` job matrix.
`fuzz_command_channel` is **not yet wired** into either the `fuzz` CI job, the
`extended-fuzz` sweep, or the `crates/testing/e2e/src/tests/fuzz_tests.rs` wrapper — adding a
`fuzz_command_channel` step to all three, mirroring `fuzz_tcp_clienthello`'s,
is proposed but intentionally left for a separate CI-wiring decision. Until
then run it manually with the commands above when touching
`crates/command/src/channel.rs`. `fuzz_hpack_roundtrip` is in the same position, by
the same decision: run it with `fuzz_hpack_decoder` when touching
`crates/kawa/src/protocol/h2/hpack/`.

**When to run fuzzers.** Any H1 scan, H2 parser, HPACK, UDP-core, TCP SNI-preread, or
command-channel-framing change must run the focused unit/e2e tests *and* the
relevant cargo-fuzz target before pushing (`CLAUDE.md > Testing`).

---

## 7. E2E conventions

The e2e harness (`crates/testing/e2e/src/`) spawns real Sōzu workers and drives them with mock
clients and backends. The rules below are non-negotiable — each exists because
skipping it produced a real flaky-test or papered-over-bug commit.

- **Never hardcode ports.** Allocate through the port registry
  (`crates/testing/e2e/src/port_registry.rs`). Use `tests::create_local_address()`
  (`crates/testing/e2e/src/tests/tests.rs`), which draws a free localhost port from the
  registry. Hardcoded ports collide under parallel test execution, and so
  do counters that restart at the same value in every process. Unit tests in
  `crates/proto/` and `crates/runtime-mio/` use `sozu_runtime_mio::testing::provide_port()`, which hands out ports from
  12000–19999. So does a process-level test in `crates/bin/tests/` for a port that its
  Sōzu binds: a port learnt by binding port 0 and releasing it can be given
  again, to another test or to a backend, before Sōzu binds it. Both allocators pass every port through
  `sozu_runtime_mio::testing::reserve_port()`, which keeps it reserved while the
  process reserves its next 255 ports (a bound kept on the descriptors it
  costs): a non-listening TCP socket, bound exclusively before
  `SO_REUSEADDR` and `SO_REUSEPORT` are set on it, so the test's own
  listeners still bind while another test process's exclusive probe fails.
  The reservation outlives the test's own listener, so a port released by a
  deactivate stays out of reach of other reserving processes until the
  re-activate binds it again. Two limits apply. The guarantee holds only
  between processes that all reserve through `reserve_port()`: because the
  reservation carries `SO_REUSEADDR` and `SO_REUSEPORT`, a process that binds
  without reserving (a `server_bind` from an older test binary, a
  `std::net::TcpListener::bind` while nothing listens) still succeeds on a
  reserved port, deactivate window included. And the oldest reservation is
  dropped once 256 are held, so a test that re-activates only after its
  process has reserved that many further ports has an unprotected window.
  Without reservations, two test binaries running at the same time
  (several worktrees, parallel CI jobs) share ports silently: `server_bind`
  and `udp_bind` set `SO_REUSEPORT`, so both bind the same address without
  error and the kernel splits connections and datagrams between them.
- **Use pre-existing executable fixtures for upgrade probes.** A fork can
  inherit a candidate's writable descriptor before the writing test closes
  it, even with `FD_CLOEXEC`, causing `ETXTBSY` in another test's probe.
  `probe_candidate` therefore links each temporary `candidate-<protocol>.sh`
  to the tracked executable `crates/bin/src/test-fixtures/upgrade-probe.sh`; it
  never writes or copies the executable during the test. The fixture derives
  its accepted protocol and temporary log path from its invocation path.
  Keep its Git executable bit and the protocol-2/3 assertions intact so the
  tests can run in parallel without an inherited writer for the fixture.
  A test of the `sozu` crate that needs its own copy of the binary, or a
  script in its place, makes it with `install_executable`
  (`crates/bin/tests/support/mod.rs`), whose child process does the writing.
  `std::fs::copy` and `std::fs::write` do not give a file that can be
  executed safely.
- **Shut a listening socket down before expecting its port to be closed.** A
  fork inherits listening sockets too, and the port stays open until the
  child's `exec`, whatever the test drops. `shutdown` acts on the socket
  itself, so it stops listening for every process that holds it.
- **Always drain with a `loop_read_*` helper when asserting on TCP responses.** A
  single `read()` sees one TCP segment under load — your assertion races the
  network. Use the looping readers (`Client::receive_until_eof`,
  `crates/testing/e2e/src/mock/client.rs`, and the UDP analogue in `crates/testing/e2e/src/mock/udp_client.rs`)
  that drain until EOF or a deadline. Commits exist *only* to paper over this
  rule being skipped — do not add to them.
- **Prefer deadlines / repeat-until-error over `sleep`.** Use
  `repeat_until_error_or` (`crates/testing/e2e/src/tests/mod.rs`) or an explicit deadline for
  timing-sensitive assertions. A fixed `sleep` is both slow and flaky.
  `repeat_until_error_or(n, ..)` is a **stability check, not a retry**: it
  loops while the inner test keeps succeeding and returns `Fail` on the
  first bad trial, so it requires `n` **consecutive** clean runs — pick `n`
  for what the test is trying to prove (a timing/race property that must
  hold every run wants several consecutive passes; a property one clean
  delivery already proves gets no extra assurance from repeating it, only
  more exposure to unrelated per-trial harness flake). All three of its
  outcome lines start with `stability check`, so one
  `grep 'stability check'` over a run log finds the passes, the failures and
  the interrupted checks alike; `n = 1` claims no consecutiveness property it
  does not have — its FAIL and INTERRUPTED lines end `(a single clean run is
  required)`, and its pass line reads `stability check PASSED: the single
  required run succeeded`. See issue #1410.
- **A test for a guarantee that protects a *mid-frame* window has to reach
  that window — a whole-frame write never does — and a guard that a later
  refactor made inert shows up only under mutation.** Writing a frame in one
  `write_all` only ever presents the peer with a frame **boundary**, and a
  guard that exists for the half-read state is inert there, so the test stays
  green with the guard deleted. Check it the only way that settles it: invert
  the production decision and confirm the test turns red. sozu#1453 is the
  first half of the worked example —
  `test_h2_continuation_survives_a_graceful_drain_mid_reassembly`
  (`crates/testing/e2e/src/tests/h2_tests.rs`) sent its whole CONTINUATION in one TLS write,
  so the drain's then-live `GracefulDrainDecision::DeferInitial` could be
  forced to `SendInitial` without the test noticing; splitting that frame
  across two TLS writes with the drain triggered between them is what put the
  test inside the window. Sequencing the two writes needs an observable that
  a **partial** read moves: a per-frame counter such as
  `h2.frames.rx.headers` ticks only on a frame completed and cannot witness
  one still arriving, whereas `bytes_in` (`ConnectionH2::handle_read`,
  `crates/proto/src/protocol/mux/h2.rs`) advances on every socket read, and
  `read_space` caps each read at exactly the bytes the current frame stage
  expects, so the total is exact rather than approximate. Gate on that total
  — and fail the run on an overshoot, which would mean something else feeds
  the counter and the gate proves nothing. Never sequence the two writes with
  a `sleep`: a second write that lands "usually after" is the same defect in
  a new costume. The second half is sozu#1637: once #1625 (sozu#1604)
  queued every control frame in the separate output queue
  (`ConnectionH2::output`, `crates/proto/src/protocol/mux/h2.rs`), the
  GOAWAY could no longer clobber the half-read frame, the same mutation left
  the split test green again, and only unit tests reading the internal flag
  still failed. The re-run mutation was the evidence that the guard protected
  nothing any more; asking what else it changed on the wire found that it
  let a drain close a session whose only stream was mid-block without any
  GOAWAY (RFC 9113 §6.8). The guard was removed, and
  `test_h2_graceful_drain_mid_header_block_sends_goaway_before_closing`
  (`crates/testing/e2e/src/tests/h2_tests.rs`) pins the wire behaviour instead. Re-run a
  guard's mutation after a refactor that moves the state it protects; a
  test that asserts an internal flag keeps passing for a guard that no
  longer guards anything.
- **Assert a status by decoding it, never by scanning a field block for its
  digits.** An HPACK block is not text. `payload.windows(3).any(|w| w == b"421")`
  matches any three adjacent bytes, and every Sōzu response carries a `Sozu-Id`
  correlation header (`HttpContext::on_response_headers`,
  `crates/proto/src/protocol/kawa_h1/editor.rs`) whose value is
  the session's 26-character Crockford base-32 ULID — an alphabet holding every
  decimal digit, emitted with the Huffman bit clear, so it lands in the block as
  plain ASCII. A 3-digit needle therefore matches an ordinary 200 about once in
  1400 responses. Worse, the ULID's leading ten characters are a monotonic
  millisecond timestamp, so a hit landing there is not independent between runs:
  it holds for every response generated in a window whose length depends on
  which character triple it occupies — 1 ms for the last, 32 ms, ~1 s, ~33 s and
  ~17.5 min for the middle, and ~9.3 h, ~12.4 d or ~1.1 y for the slow head.
  Two consecutive CI retries red and a re-run green is that signature. That is
  issue #1353 — a test that never read the status at all, presenting as a
  load-dependent flake. Decode the `:status` field RFC 9113 §8.3.2 puts first in
  the block: `decode_status` and `headers_status_matches`
  (`crates/testing/e2e/src/tests/h2_utils.rs`), guarded by
  `h2_status_checks_decode_the_status_field_not_any_matching_bytes`
  (`crates/testing/e2e/src/tests/h2_security_sni.rs`). All three former copies of the scan now
  route through it — `h2_security_sni.rs`, `h2_tests.rs`, and
  `listener_update_tests.rs`. Do not read an OR with an answer-body match as
  mitigation — it *widens* the false-positive surface rather than narrowing it.
  `h2_tests.rs` carried one such disjunct (`""status_code": 404"`); it was
  removed rather than documented, and
  `test_h2_default_answer_terminates_stream` passes on the decoded `:status`
  alone. The H1 form of the rule is a
  status-line prefix check rather than `response.contains("302")`: `try_redirect_emits_status`
  (`crates/testing/e2e/src/tests/redirect_rewrite_auth_tests.rs`). The nineteen
  indexed-status byte probes of `h2_security_tests.rs` and
  `h2_security_header_injection.rs` read `stream_status_matches` since 2026-09-20;
  `crates/testing/e2e/COVERAGE.md > Status assertions` says what they got wrong.
- **A false positive in a rejection assertion is worse than one in a liveness
  assertion.** #1353 turned a test red. The same scan in
  `try_strict_sni_binding_toggle` (`crates/testing/e2e/src/tests/listener_update_tests.rs`) fed
  `got_rejection_or_421`, which gates the `strict_sni_binding=true` *rejection*
  check, so a ULID false positive there would have turned a security test
  silently **green** — a listener that had stopped rejecting would still pass.
  When auditing a byte-scan assertion, ask which direction its false positive
  points before pricing the fix. Both sites are decoded now.
- **`decode_status` returns `None` on a size-update-prefixed block, and whether
  that is fail-closed depends on the call site.** `H2BlockConverter::emit_pending_size_update_if_new_block`
  (`crates/kawa/src/protocol/h2/converter.rs`, armed in
  `ConnectionH2::handle_settings_frame`, `crates/proto/src/protocol/mux/h2.rs`) prepends a `001xxxxx` HPACK dynamic table
  size update when a peer changes `SETTINGS_HEADER_TABLE_SIZE`, and three e2e
  call sites send one: `h2_security_tests.rs:2451` (value 0) and
  `h2_handshake_chromium_146` (`crates/testing/e2e/src/tests/h2_utils.rs`, value 65 536) from
  `try_h2_large_gzipped_chunked_drains_fully` and
  `try_h2_large_chunked_7mb_drains_fully`
  (`crates/testing/e2e/src/tests/h2_correctness_tests.rs`). No test that decodes a `:status`
  sends one, and the three that send one decode no status, so nothing meets the
  update today — `h2_handshake` sends empty SETTINGS. When that changes, `None`
  reads as "no status": fail-closed for a `got_X` asserted positively,
  fail-**open** for one used as `|| !got_X`, the former shape of
  `got_200` in `try_strict_sni_binding_toggle`, now a conjunct (#1381). Teach
  the helper to skip a leading update before pointing a new assertion at a size-updating client.
- **Check the direction of a false negative too, not just a false positive.**
  Replacing `payload.contains(&0x88)` with a decode is not automatically a
  strict improvement: the scan had no false negative for a Sōzu 200, the decode
  has one. Whether that is safe depends on whether the flag is asserted or
  negated at its call site, which is recorded in the comment above `got_200`
  (`crates/testing/e2e/src/tests/listener_update_tests.rs`).
- **A test that only reddens under CI load is not automatically a flake — find
  the production site first.** Before retrying or quarantining, ask whether the
  symptom is reachable at all. #1353's 421 has exactly one emission site
  (`Mux::ready_inner`, `crates/proto/src/protocol/mux/mod.rs`), reachable only through
  `RetrieveClusterError::SniAuthorityMismatch`, which is constructed at exactly
  one site (`Router::route_from_request`, `crates/proto/src/protocol/mux/router.rs`) immediately after
  `incr!(names::http::SNI_AUTHORITY_MISMATCH)` — and the failing run reported
  that counter unmoved, alongside a correct backend request count. The proxy was
  innocent by construction, and sixteen serial local reproductions were never
  going to show otherwise. Reading the emission path cost less than the first
  reproduction attempt.
- **Worker-upgrade workflow.** Hot worker upgrades (SCM_RIGHTS fd handoff +
  graceful drain) are covered by `test_upgrade*` in `crates/testing/e2e/src/tests/tests.rs`.
  Read `doc/upgrade_e2e_tests.md` before touching upgrade code and run:

  ```bash
  cargo test -p sozu-e2e test_upgrade
  cargo test -p sozu-e2e test_upgrade_multiple_in_flight -- --nocapture
  ```

- **Mock backends/clients** live in `crates/testing/e2e/src/mock/`: `sync_backend.rs`,
  `async_backend.rs`, `h2_backend.rs`, `raw_h2_response_backend.rs`,
  `udp_backend.rs`, `client.rs`, `udp_client.rs`, `https_client.rs`,
  `aggregator.rs`. Setup helpers (`setup_sync_test`, `setup_async_test`,
  `create_local_address`, `repeat_until_error_or`) are in `crates/testing/e2e/src/tests/mod.rs`
  and `crates/testing/e2e/src/tests/tests.rs`. A mock that polls leaves out a connection at its end,
  which stays readable for ever. A thread that spins on it takes a CPU from every
  other test, and on a loaded host it then waits for seconds before it serves the
  next request.
- **A thread that panics fails nothing by itself.** `Worker::wait_for_server_stop`
  joins the server thread and panics with its message if it panicked. A mock that
  joins its own thread passes the result to `ended_cleanly`
  (`crates/testing/e2e/src/threads.rs`), which does the same and only prints the
  message while the test already unwinds. A worker that is dropped without
  `wait_for_server_stop`, a mock that detaches its thread, or a task that a mock
  starts with `tokio::spawn` still panics unseen.
- **A latency budget times the scheduler too.** A wall-clock budget on a round
  trip also counts the time each thread on its path spent runnable but waiting
  for a CPU, which on a loaded CI runner can exceed the budget alone. Compare
  the round trip less that wait instead: `run_queue_delay` (`crates/testing/e2e/src/sched.rs`)
  sums it per thread from `/proc/self/task/<tid>/schedstat`, and
  `Worker::server_tid`, `BackendHandle::tid` and `current_tid` name the threads.
  A thread that has ended has no statistics left: `Worker::server_end` holds
  those of a worker that stopped (`try_issue_810_timeout`). The kernel also adds a
  wait to that total only once it has ended, so a test that gives up on an answer
  uses `Patience`, which sees a thread that is still queued
  (`receive_with_patience` in `crates/testing/e2e/src/tests/tests.rs`).
  `try_backend_stop` (`test_issue_806`) is the worked example. A blocked wait (a
  sleep, a timer, a pending connect) is not run-queue time and stays measured.
- **Know what e2e cannot reach, and write it down.** Some code is unreachable
  from a real worker for structural reasons, so a test aimed at it passes for
  the wrong reason and guards nothing. Before adding a test for a defect on a
  quiet path, confirm a session actually gets there — planting a temporary
  unconditional `panic!` in the target function and running the suite settles
  it in one run. The worked example is `protocol::kawa_h1::Http`: neither
  `HttpStateMachine` (`Expect | Mux | WebSocket`, `crates/proto/src/http.rs`) nor
  `HttpsStateMachine` (`Expect | Handshake | Mux | WebSocket`,
  `crates/proto/src/https.rs`) had a variant holding it and `Http::new` had no code
  caller under either module spelling, so H1 runs through `protocol/mux` and
  the whole session — including `kawa_h1::save_http_status_metric` — was dead
  in every binary. It was deleted on 2026-09-20 (sozu#1346); the unit test
  that guarded it was ported onto the live `mux::stream` path instead of being
  deleted with it. New findings of this kind belong in
  `crates/testing/e2e/COVERAGE.md > Out of e2e reach by construction`, with the mechanism, not
  just the conclusion.
- **A worker's own log output IS readable — name the level.** It was not until
  `Worker::start_new_worker_with_logging` / `start_new_worker_owned_with_logging`
  (`crates/testing/e2e/src/sozu/worker.rs`) and `WorkerLogCapture` (`crates/testing/e2e/src/sozu/log_capture.rs`):
  pass a `file://` target under `tempfile` plus a `parse_logging_spec` level, and
  read the lines back after `wait_for_server_stop` (that join is what flushes the
  backend). The plain `start_new_worker*` entry points are untouched and still log
  to stdout at `error`. Two traps. A HEALTHY session emits no `MUX-*` line at
  `error` — every `log_context!` expansion on a clean path is a `trace!` — so
  raise the level, scoped (`"error,sozu_lib::protocol::mux=trace"`), or provoke an
  error path on purpose. And do NOT reuse the UDP drain from
  `capture_test_logs_at_level` (`crates/proto/src/lib.rs`): it reads only after the run and
  silently drops datagrams at H2 volume, which is a load-sensitive flake, whereas
  a file has no loss mode. Worked example for raising the level:
  `tests::h2_log_context_tests::test_h2_proxy_protocol_peer_is_the_advertised_client`.
  Worked example for provoking instead, which is the only option when EVERY
  expansion of a macro is an `error!` — `log_socket_context!` in
  `crates/runtime-mio/src/socket.rs` is:
  `tests::socket_log_context_tests::test_tls_socket_log_peer_is_the_advertised_client`.
  Full cost and residue in
  `crates/testing/e2e/COVERAGE.md > Out of e2e reach by construction`.
- **A clock refactor is not wire-falsifiable; the behaviour it drives is.**
  Changing *which* clock a deadline reads — e.g. the H2 core sampling
  `Context::now` once per `Mux::ready` pass instead of reading the clock
  per frame — produces the same elapsed time to within an event-loop pass, so
  every e2e test stays green by construction. Do not write one and claim it
  guards the refactor; inject an instant in a unit test instead. What a wire
  test *can* falsify is the behaviour: that a rate window decays, that a
  deadline fires, that it does not fire early, and that it carries the right
  error code. `crates/testing/e2e/src/tests/h2_clock_tests.rs` covers those four for the H2
  flood window and the RFC 9113 §6.5 SETTINGS-ACK watchdog, and each
  `To SEE THIS RED:` there names a mutation that breaks the behaviour rather
  than the plumbing. Note also that a deadline evaluated only inside
  `readable()` / `writable()` needs an event to be observed: poke the
  connection past the budget, or a quiet socket reads as a missing deadline.
  A deadline the core publishes through `poll_timeout` reaches a quiet
  connection through the timer, as the SETTINGS-ACK watchdog does.
  The mechanism and the mutation table live in
  `crates/testing/e2e/COVERAGE.md > Clock-driven behaviour: what the wire can falsify`.
- **One e2e test exercises external conformance:** `test_h2spec_conformance`
  (`crates/testing/e2e/src/tests/tests.rs`) runs 146 RFC 9113 scenarios via the `h2spec`
  binary; CI installs it. It skips cleanly when `h2spec` is absent from `PATH`. One case,
  `http2/6.3/2`, needs its stream to be still open, so it runs on a path whose backend never
  answers (`H2SPEC_UNANSWERED`): behind a backend that answers at once, it depended on whether
  h2spec or the response was faster.

---

### Asserting on a gauge: sample in flight, not only at the end

A gauge that must balance over an operation cannot be checked by asserting it
returns to its starting value. `AggregatedMetric::update` **saturates a gauge at
zero**, so a missing increment is invisible: the unpaired decrement takes 0 to 0
and reads exactly like a balanced operation. The test has to observe the raised
state, which means holding the operation open.

`test_h1_active_requests_balances_over_one_request` (`mux_tests.rs`) and
`test_h2_active_requests_balances_over_one_request` (`h2_tests.rs`) are the
worked examples. Each holds the response at the backend — `backend.receive(0)`
before `backend.send(0)` on H1, `DelayedH2Backend::start_held` on H2 — so the
sample is taken by ordering rather than by racing a delay, then releases and
samples again:

```
correct            0 -> 1 -> 0
increment missing  0 -> 0 -> 0   (the in-flight assertion fails)
decrement missing  0 -> 1 -> 1   (the post-completion assertion fails)
```

Two consequences worth carrying to the next gauge test. **Read the gauge, do not
infer it** — three e2e tests in `mux_tests.rs` were named after
`http.active_requests` and none of them read it, which was [#1535]. And **do not
fold an absent key into zero**: the poller returns `Option<u64>`, so "the key
does not exist" and "the gauge is zero" stay distinguishable, which is what made
a missing increment report `last sample None` instead of a plausible `Some(0)`.

### When the scenario under test has no increment of its own

Holding the operation open works when the operation *should* raise the gauge.
The three tests [#1535] was about assert the opposite: an idle timeout, a
malformed request and an interim `100 Continue` must leave the gauge alone. From
a zero baseline that is unobservable — the correct proxy reads `0` and the
leaking one reads `0`, because the clamp swallows the difference. It is not that
those tests were thin; the property they were named for is one their shape could
not express.

Move the baseline instead. `http.active_requests` is per worker process, not per
connection, so `hold_one_request_in_flight` (`mux_tests.rs`) puts ONE legitimate
request in flight on its own connection and proves the gauge reads `1`. The
scenario under test then runs on other connections, and the assertion is that
the gauge still reads exactly `1`; a parasitic decrement takes it to `0`, which
is observable. Releasing the held request afterwards takes it back to `0` and
pins the decrement a charged stream does owe.

```
correct            1 -> 1 -> 0
parasitic `-1`     1 -> 0        (the unchanged-gauge assertion fails)
```

Two rules travel with the technique. **The held request has to outlive the
scenario**, so shorten only the timeout the scenario actually needs:
`setup_short_timeout_test` shortens `request_timeout` — the timeout a frontend is
armed with before its first request links, and therefore the one that decides
how fast a silent connection collects its 408 — and leaves `front_timeout` and
`back_timeout` at their defaults, because either at two seconds would answer the
held request 504 and emit a perfectly legitimate `-1`, zeroing the gauge for a
correct proxy. And **sample once, after a barrier, rather than polling**: a poll
for a value the gauge already holds returns on its first iteration without ever
observing the scenario, so `expect_active_requests_h1` takes a single sample and
its callers earn it by first reading the scenario's connection to EOF
(`raw_read_until_eof`, which reports a deadline as an error rather than folding
it into the bytes read) or by reading the interim response. The three
replacements keep `await_active_requests_h1` for the edges where the gauge IS
expected to move, and nothing else.

[#1535]: https://github.com/sozu-proxy/sozu/issues/1535


## 8. Regression guards

A regression guard is a test that *mechanically enforces a convention* so it
cannot rot. The model is `crates/proto/tests/log_layout.rs`:

- It walks every `crates/proto/src/**/*.rs` and asserts that every `error!`/`warn!`/
  `info!`/`debug!`/`trace!` call site carries the canonical log-context envelope
  (a `log_context*!()` macro or `.log_context()` call) within a bidirectional
  window — enforcing the "every protocol log line carries a load-bearing tag"
  rule from `CLAUDE.md > Logging`.
- The scan logic is shared with `crates/proto/build.rs` via `include!`, so the test gate
  and a build-time `cargo:warning=` emitter cannot diverge: drift is *both* a
  failing test and a visible warning on every `cargo build`.
- It ships a `KNOWN_PREEXISTING_VIOLATIONS` allowlist as a pressure-release valve
  for incremental cleanup. The list is currently empty; new sites must use the
  canonical envelope rather than join the allowlist.

`crates/proto/tests/sans_io.rs` is a second one: a file of `crates/proto/src/` that reads
the clock or names `mio` must be on its list, which only shrinks (§5, "Code that can
be simulated stays so").

`crates/bin/tests/package_recipes.rs` is a third one, on the packaging: it reads the
recipes (`os-build/linux-rpm/sozu.spec`, `os-build/archlinux/PKGBUILD`,
`Dockerfile`, `.github/workflows/release.yml`) and fails when one installs a
private key of the fixture directories (`crates/lib/assets/`, `crates/command/assets/`,
`crates/testing/e2e/assets/`), whether it names the file, globs it or takes its directory.
Every one of those keys is public. It also fails when one builds anything but `-p sozu`, which
would ship the test hooks of `sozu-lib`.

### Parity with the initial state

Two long works move most of the code around: putting every crate under deterministic simulation (§5), and
moving into `kawa` the HTTP code of `sozu-lib` that belongs there. Neither may lose a feature on the way.
[`parity-matrix.md`](parity-matrix.md) lists what Sōzu did before they started, behaviour by behaviour, and
which tests prove each one. `.github/scripts/check_parity.py` compares every pull request with that state.

The reference is always the **initial** state, never the pull request before: a loss too small to notice
once would otherwise become the reference of the next step. It is frozen in `ci/parity/baseline.txt`, and a
pull request that edits this file fails.

Three things are compared:

| What | Where it is read | What fails |
|---|---|---|
| **Tests** | the logs of the CI jobs (`Parity (tests)`, one job in each of the three workflows) | a test that no longer runs, fails or is ignored in a job where it passed |
| **Verdicts** | the sources, against the initial commit (`Parity (source)`) | an `assert*!`, a `panic!`, an `expect_err`, a `should_panic`, a condition of `State::Fail` or a snapshot that its function no longer states |
| **Surfaces** | the sources, likewise | a `command.proto` field, a configuration key, a CLI argument, a metric, a `DEFAULT_*` value, a Cargo feature or a fuzz target that is gone |

The first one alone would accept a test that kept its name and lost its assertions; the second one alone
would accept a test that no job runs any more; and neither sees the loss of a feature nobody tested. Moving
a function to another file, module or crate needs nothing for its verdicts and surfaces, and one `moved`
entry for its tests, whose names contain the module. New tests need nothing at all.

**When a change is meant**, declare it in `ci/parity/declared/<pull request>-<subject>.toml`. The check
prints the block to paste, with `reason` and `agreed` left empty:

```toml
[[moved]]                          # a whole module, `*` being what follows
from = "sozu_lib::protocol::mux::hpack::tests::*"
to = "kawa::h2::hpack::tests::*"
jobs = ["CI/In-tree crates (client, connectors, poule, kawa)"]
reason = "HPACK moves to `kawa`"

[[verdict]]                        # an assertion that states something else
was = "0123456789"                 # printed by the check
text = "assert_eq!(status, 502)"
now = "assert_eq!(status, 503)"
reason = "what changed in the behaviour, and why"
agreed = "who accepted it, and where"
```

`removed`, `deleted`, `renamed` and `surface` are the other kinds; the header of the script documents them.
`agreed` names the maintainer who accepted the change, so ask before writing it: a verdict or a surface is
what users and tests relied on. A declaration that matches nothing is an error, so none outlives its use.

A new behaviour, or a better description of one, goes to `ci/parity/behaviours/*.toml`, then:

```bash
python3 .github/scripts/check_parity.py matrix --write         # regenerate doc/parity-matrix.md
python3 .github/scripts/check_parity.py source --base main     # what `Parity (source)` runs, 5 seconds
```

**The column of the second runtime.** In tests a worker also runs on Moonpool, and must do there what it
does on mio. Every behaviour says whether it holds on both:

```toml
runtimes = ["tunnel"]              # conversations of `sozu-differential` that show it on both
simulations = ["a_walk"]           # simulations of `sozu-sim` that show it, with the main process and its workers on Moonpool
core = true                        # the runtime has no part in it: the same code decides once the bytes are there, or no worker does it
one_runtime = "why"                # Moonpool cannot play it
```

A conversation is about one worker. What takes several of them, or the main process, is for a simulation:
the tests that the behaviour names show it on mio.

When in doubt between a conversation and `core`, write the conversation: what the runtime says matters as soon
as the behaviour depends on how bytes are cut, on an end or a reset, on room in a socket, on a deadline, or on
the order of two events. The check fails when a behaviour has no answer, when a name is not one of a
conversation or of a simulation, and when no behaviour names a conversation.

What it cannot see is listed in the header of the script. The main one: a test weakened outside its
verdicts, by fewer iterations, a shorter payload or a longer timeout. Reviewing the diff of a test stays
necessary.

When you find yourself writing a comment that says "always do X here", consider
whether a regression guard can enforce X instead. A convention a machine checks
is a convention that stays true.

---

## 9. The `#[ignore]` policy

`#[ignore]` is permitted **only** for:

- an environment dependency the host cannot satisfy (e.g. a test needing an
  external binary or a kernel capability not present in the dev/CI image), or
- a tracked follow-up with a written rationale pointing at the issue.

Rules:

- **An ignored test MUST carry a reason** — the `#[ignore = "..."]` string or an
  adjacent comment explaining *why* and *what unblocks it*. A bare `#[ignore]` is
  not acceptable.
- **`#[ignore]` is never a way to hide a failing test.** A flaky or failing test
  means there is a defect: fix the defect, or remove the test with a written
  rationale in the commit. Suppressing a red test silently is the one thing this
  policy exists to prevent.
- **Prefer graceful runtime skips over `#[ignore]` when the prerequisite is
  detectable at runtime.** `crates/testing/e2e/src/tests/fuzz_tests.rs` probes for the nightly
  toolchain + `cargo-fuzz` and returns clean with a notice when they are absent,
  so the test stays a real `#[test]` that runs the moment the prereqs exist.

---

## 10. What every change must land with

A crisp checklist. See `CONTRIBUTING.md` for the contribution process and CLA;
this is the testing contract layered on top.

- **Protocol / parser / security-sensitive changes ship their full coverage in
  the same changeset.** Unit + property/simulation + fuzz + e2e tests land *with*
  the code, not in a follow-up. The security-sensitive surfaces (TLS/rustls, the
  H2/H1 mux, proxy-protocol, the command channel, metrics/logs — see
  `CLAUDE.md > Security-sensitive areas`) require conservative changes *and*
  tests, full stop.
- **New sans-io / state-machine code carries assertion density.** ≥ 2 meaningful
  assertions per non-trivial function, pre/post-conditions, pair assertions, and
  a `check_invariants()` full sweep at every public entry point (§4). Where the
  core is pure enough, add a deterministic simulation harness following the
  recipe in §5.
- **H2 parser / HPACK / UDP-core changes run the focused e2e tests + the relevant
  cargo-fuzz target** before pushing.
- **Public metric / config-key / CLI-flag changes update their docs in the same
  changeset.** New or renamed metrics update `doc/configure.md`; user-visible
  behaviour updates `CHANGELOG.md` (Keep-a-Changelog). Stale docs are bugs.
- **Nothing the initial state had is lost.** The two `Parity` checks compare every
  pull request with it; a change that is meant is declared, with the agreement of a
  maintainer (§8, *Parity with the initial state*).
- **The full validation chain is green before pushing:** `cargo clippy
  --all-targets -- -D warnings`, `cargo +nightly fmt --all -- --check`, and
  `cargo test --workspace --exclude kawa --locked`. CI gates the three on every pull request, with
  the features of the `msrv-full` cell; the other cells wait for the merge queue (§3).

If a change touches a network-facing path, ask the TigerStyle question: *what
must always be true here, and what must never be?* Then assert both — and, if the
core is pure, let the simulator try to break it.
