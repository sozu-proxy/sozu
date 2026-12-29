# Nightly CI matrix — allowed-to-fail notes

The CI matrix (`ci.yml`) includes `rust: nightly` with `experimental: true` / `continue-on-error: true`, making it non-blocking for PR merges: a nightly cell that fails is accepted. One that reaches its time limit is `cancelled`, which `merge-gate` refuses. Both nightly cells, this one and `proc-observer-nightly`, run in the merge queue and not on a pull request ([`testing.md`](testing.md), §3, *What CI runs, and when*).

## Current status (2026-12-29)

**Classification: a dependency does not compile, and no failure of Sōzu itself is known.**

`asn1-rs` 0.7.2, which `x509-parser` needs, fails with `E0308` since `1.103.0-nightly (543beefeb
2026-12-28)`: <https://github.com/rust-lang/rust/pull/147484> changed how the branches of an
`if` / `else if` are typed, and <https://github.com/rust-lang/rust/issues/168343> reports it as a
regression. Both nightly cells stop at their build until rustc or `asn1-rs` changes.

Before 2026-12-29, the `stable`, `beta` and `nightly` cells installed their toolchain and compiled with
the one that `rust-toolchain` names, which wins over the default toolchain. Their results before that
date say nothing about these three toolchains. Each job of the matrix now sets `RUSTUP_TOOLCHAIN`, which
wins over the file, and a step fails if `cargo` or `rustc` is not that of the cell.

The codebase contains no `#![feature(...)]` gates.

## Why nightly is allowed-to-fail

Nightly rustc occasionally introduces new lints, renames unstable flags, or changes
type-inference behaviour in ways that break otherwise-correct code. The `experimental: true`
row exists to surface such regressions early without blocking stable CI.

## Action required

While the cells are red for `asn1-rs`, they report nothing else: a second failure stays hidden behind the
first. Inspect a red cell with `gh run view <run-id> --log-failed`. A change of nightly reaches beta when
that version branches, and the `beta` cells block the merge queue: a failure that is still there by then
has to be fixed first. For this one, that is 1.103, which becomes beta in early February 2027.
