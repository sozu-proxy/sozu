# Nightly CI matrix — allowed-to-fail notes

The CI matrix (`ci.yml`) includes a `nightly` cell (`toolchain: nightly`) with `experimental: true` / `continue-on-error: true`, making it non-blocking for PR merges: a nightly cell that fails is accepted. One that reaches its time limit is `cancelled`, which `merge-gate` refuses. Both nightly cells, this one and `proc-observer-nightly`, run in the merge queue and not on a pull request ([`testing.md`](testing.md), §3, *What CI runs, and when*).

## Current status (2026-12-30)

**Classification: green. No failure of Sōzu itself is known.**

Both nightly cells pass with nightly-2026-12-30 (`86e1353db`). They stopped at their build with the one before,
nightly-2026-12-29 (`543beefeb`), which rejects `asn1-rs` 0.7.2, a dependency of `x509-parser`, with `E0308`:
<https://github.com/rust-lang/rust/pull/147484> changed how the branches of an `if` / `else if` are typed, and
<https://github.com/rust-lang/rust/pull/168345> reverted it on 2026-12-29. `asn1-rs` did not change.

Each job of the matrix sets `RUSTUP_TOOLCHAIN`, which wins over `rust-toolchain`, and a step fails if
`cargo` or `rustc` is not that of the cell. A run without that step compiled its `stable`, `beta` and
`nightly` cells with the toolchain that the file names, and says nothing about these three.

The codebase contains no `#![feature(...)]` gates.

## Why nightly is allowed-to-fail

Nightly rustc occasionally introduces new lints, renames unstable flags, or changes
type-inference behaviour in ways that break otherwise-correct code. The `experimental: true`
row exists to surface such regressions early without blocking stable CI.

## Action required

None. Inspect a red cell with `gh run view <run-id> --log-failed`. A cell that stops at its build reports
nothing else, so a second failure stays hidden behind the first. A change of nightly reaches beta when that
version branches, every six weeks, and the `beta` cells block the merge queue: a failure that is still there
by then has to be fixed first.
