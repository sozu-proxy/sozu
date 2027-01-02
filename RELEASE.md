# Release process

Sozu has a lot of moving pieces and some dependent projects, so coordinate releases carefully.

## Checklist

### Documentation

In cases of changes to:

- the configuration file format: update `crates/bin/config.toml`, `doc/configure.md`, and `doc/how_to_use.md`
- the configuration state: update `crates/lib/src/lib.rs` documentation, and examples in `crates/lib/examples`
- the command messages: update `crates/command/README.md` and `crates/lib/src/lib.rs`
- the user-visible behaviour: add an entry under `## [Unreleased]` in `CHANGELOG.md`. `.gitattributes` merges that file with Git's `union` driver, so a local merge or rebase keeps both sides' entries without a conflict (GitHub's mergeability check ignores it); write each entry as one self-contained bullet block, and check the blank line between adjacent entries after such a merge; because GitHub ignores the union driver, `<!-- changelog-slot:<topic> -->` comments under `## [Unreleased]` separate independent insertions, so when a matching topic anchor is present, place that topic's entry immediately after the matching comment, and preserve the comments, every other entry, each self-contained bullet block and the blank line between them

### Testing

### Worker liveness

Launch sozu with `worker_automatic_restart` on, test a request, kill a worker, test a request.

### Upgrades

The crypto-ring process-observer job verifies the published 2.3.6 and
2.2.1 archives and executable hashes, then checks refusal and serving
continuity for both releases.
`published_2_3_6_main_upgrade_is_refused_with_traffic_intact` requires the
old main and workers to stay authoritative and checks routing state and
HTTP/HTTPS/TCP/UDP traffic after the refusal. Running fleets from 2.2.1 or
2.3.1–2.3.7 need a controlled service restart or rolling instance replacement
to cross the first version boundary that requires worker pidfds.

The same job runs `current_main_upgrade_drains_all_workers` to verify the
supported path. It checks the replacement main and both worker executables,
old worker exit, every per-process cluster query, saved routing state and
HTTP/HTTPS/TCP/UDP traffic through an active request drain. Each provider
cell also tests restart after an inherited worker exits. When advancing the
published-release gate, require a successful full hot upgrade from any
published version that supports the worker pidfd handoff. Keep the 2.2.1
refusal and 2.3.1 saved-state metadata coverage.

No CI test holds traffic across an upgrade from 2.3.8, the first published release
whose hot upgrade is supported: CI only holds the refusals of 2.3.6, 2.3.1 and 2.2.1,
the upgrade between two builds of the same commit, and one from 2.3.8 that reads what
`sozu capabilities` says of its workers. Run it by hand for each release. Verify
the 2.3.8 archive against its `SHA256SUMS`, start its binary from a path of its
own with two workers and one listener of each protocol, and keep requests going
through each. Then install the release candidate at that path and upgrade:

```sh
target/release/sozu -c config.toml config check
cat /path/to/sozu.pid # `pid_file_path` of config.toml
/path/to/sozu -c config.toml status
install -m 755 target/release/sozu /path/to/sozu
/path/to/sozu -c config.toml -t 30000 upgrade
/path/to/sozu -c config.toml status
cat /path/to/sozu.pid
```

The upgrade must succeed, the main process must have another pid, both workers
another id and another pid, and `sozu state save` must write the same records as
before. No request on a new connection may fail. The connections that the old
workers hold end as the table of
[Hot upgrade protocols and compatibility](doc/how_to_use.md#hot-upgrade-protocols-and-compatibility)
says. An instance left
over from another trial shares the ports (`SO_REUSEPORT`) and its part of the traffic
sees no upgrade: check with `ss -ltun` that nothing listens there before you start.

Record the tested source SHA, binary checksums, platform and supervisor.
Document controlled restart or rolling replacement steps for unsupported
handoffs. Reprovision the exact ordered protected health-check headers when
restoring saved state, then verify each worker, protocol and authenticated
probe before restoring traffic. See
[Hot upgrade protocols and compatibility](doc/how_to_use.md#hot-upgrade-protocols-and-compatibility).
Qualify the supported handoff under the shipped systemd units or record the
explicitly accepted controlled restart procedure for that deployment.

### RPM and SELinux

CI compiles the SELinux policy and checks its rules, and runs no Sōzu under it: that takes a
kernel with SELinux. Do it by hand for each release that changes `os-build/selinux`,
`os-build/systemd` or what Sōzu opens, on a virtual machine of each system on which the
table of [the README of the RPM](os-build/linux-rpm/README.md) says that Sōzu ran, SELinux
enforcing and `semodule -DB` run first, so that no refusal is silent:

- install the previous RPM, start it with a listener of each protocol, install the new
  one, then run `sozu upgrade` twice;
- check HTTP, HTTPS, HTTP/2, TCP and UDP traffic, a reload, `sozu state save`, a killed
  worker, a restart and a stop, with and without `hardening.conf`, and an instance of
  `sozu@.service`;
- check that every process is in `sozu_t` (`ps -eZ`), that `restorecon -nR` on the paths of
  the package changes nothing, and that `ausearch -m avc` shows no refusal for Sōzu,
  but those of `/proc/<pid>` when a command connects.

### A new major version

Only a major version may refuse a configuration file that the one before loads.
Since 2.4.0, Sōzu announces that the next one will refuse a file with a key that
does nothing. Each warning that says so goes through `warn_before_refusal`
(`crates/command/src/config.rs`): return an error in its place, with the same
words, then update `doc/configure.md` and say it in the upgrade notes of
`CHANGELOG.md`.

### Update the changelog

Move the contents of `## [Unreleased]` into a new `## X.Y.Z - DATE` release section and reset the unreleased block. Do this **before** pushing the tag — the release workflow's `awk` extractor at `.github/workflows/release.yml` keys off the `## <version>` heading (the `## X.Y.Z - DATE` form used by every released section; a bracketed `## [X.Y.Z]` is also accepted) and reads until the next `## ` heading or an exact `<!-- release-notes:end -->` line. For a long changelog, put a concise release summary and a link to the complete tagged changelog before that boundary, and preserve the detailed entries below it. Do the same move in `crates/client/CHANGELOG.md` and `crates/connectors/prometheus/CHANGELOG.md`, which have an unreleased section of their own. GitHub release bodies are limited to 125000 characters; the workflow fails explicitly above that limit. If the section is missing, the draft release body falls back to a placeholder and the workflow emits a `::warning::`.

## Publish the new version

Update `version` in each per-crate `[package]` table, keeping all nineteen in lockstep — the eighteen workspace members plus the out-of-workspace `crates/testing/fuzz/` crate:

- `crates/bin/Cargo.toml`, `crates/lib/Cargo.toml`, `crates/proto/Cargo.toml`, `crates/runtime-mio/Cargo.toml`, `crates/command/Cargo.toml`, `crates/testing/e2e/Cargo.toml`
- `crates/testing/sim/Cargo.toml`, `crates/testing/differential/Cargo.toml` and `crates/runtime-moonpool/Cargo.toml` (workspace members) and `crates/testing/fuzz/Cargo.toml` (excluded from the workspace by its own `[workspace]` table, but version-locked to the release)
- the crates that had their own repository, whose version histories were abandoned when they moved into this one: `crates/kawa/Cargo.toml` (Apache-2.0, was 0.7.3), `crates/poule/Cargo.toml` (MIT, was 0.3.2), `crates/client/Cargo.toml` (was 0.7.2), and the three connectors `crates/connectors/prometheus/Cargo.toml` (was 0.5.4), `crates/connectors/pulsar/Cargo.toml` (was 0.3.0), `crates/connectors/pki/Cargo.toml` (was 0.3.0)
- `crates/connectors/acme/Cargo.toml` (Apache-2.0), the connector written in this repository, `crates/connectors/contract/Cargo.toml` (Apache-2.0), what the `http` and `admin` connectors will share, and `crates/connectors/issuer/Cargo.toml` (Apache-2.0), the issuer of their tokens

The release workflow's preflight job (`.github/workflows/release.yml`) validates that all nineteen match the pushed tag and aborts the release if any drift remains. It covered only the first four until 2.2.0, which is why 2.1.1 shipped and then needed a follow-up commit to align `crates/testing/fuzz/`.

Also bump `Version:` in `os-build/linux-rpm/sozu.spec` — its `Source0` resolves `…/archive/%{version}.tar.gz`, so a stale value fetches the wrong source tarball. (`os-build/archlinux/PKGBUILD` needs no bump: `pkgname` is `sozu-git` and its `pkgver()` derives the real version from `git describe --tags`.)

Bump the `[workspace.dependencies]` requirements of the crates of this repository in the root `Cargo.toml` as well — `kawa` among them — since those reqs are what get baked into the published manifests.

Bump the version that the READMEs of the companion crates name: `crates/client/README.md` (the requirements to copy; drop the paragraph on the `git` dependency once the crate is published) and `crates/connectors/{prometheus,pulsar,pki,acme}/README.md` (the Sōzu they target).

The crates published from this repository, in mandatory dependency order, are:

1. `crates/poule/` (`poule`) — MIT, vendored third party. **New since the crates moved in-tree.** `sozu-command-lib` and `sozu-proto` now depend on it by path *and* by `^<version>` req, so the version aligned to this release train must exist on crates.io before step 3 resolves. Publishing `poule` at a sozu version number is a deliberate consequence of that alignment: the crate's own 0.3.x line is abandoned.
2. `crates/kawa/` (`kawa`) — Apache-2.0. `sozu-proto` depends on it the same way, so it must exist on crates.io before step 6. Its 0.7.x line is abandoned: the first release after the move publishes it at the sozu version number.
3. `crates/command/` (`sozu-command-lib`)
4. `crates/client/` (`sozu-client`) — likewise abandoned its 0.7.x line; must precede the connectors, which carry a `^<version>` req on it.
5. the connectors, in any order among themselves: `crates/connectors/prometheus/`, `crates/connectors/pulsar/`, `crates/connectors/pki/`. `sozu` has an optional dependency on each of them, and cargo refuses to publish a crate while a dependency, even an optional one, has no matching version on crates.io: none of the three can be left out.
6. `crates/proto/` (`sozu-proto`) — **new since `sozu-lib` was split.**
7. `crates/runtime-mio/` (`sozu-runtime-mio`) — **new too.** `sozu-lib` depends on both.
8. `crates/lib/` (`sozu-lib`)
9. `crates/bin/` (`sozu`)

`crates/testing/e2e/` (`sozu-e2e`), `crates/testing/sim/` (`sozu-sim`), `crates/runtime-moonpool/` (`sozu-runtime-moonpool`), `crates/testing/differential/` (`sozu-differential`) and `crates/testing/fuzz/` (`sozu-fuzz`) all carry `publish = false` and are never published.

`crates/connectors/acme/` (`sozu-acme-connector`) carries `publish = false` too, and stays out of crates.io: `connector-acme` is a feature of the `sozu` binary, off by default, for who builds from this tree. The maintainers decided so on 2027-01-01. `crates/connectors/issuer/` (`sozu-connector-issuer`) and `crates/connectors/contract/` (`sozu-connector-contract`), on which the first depends, carry `publish = false` as well: no connector uses yet what the first one signs. Whether they go to crates.io has to be decided once the `http` or the `admin` connector is there. Until then, `connector-http` and `connector-admin` are left out as `connector-acme` is.

> **Step 9 publishes `sozu` without `connector-acme`, `connector-admin` and `connector-http`.** These features of `sozu` have an optional dependency on `sozu-acme-connector` and on `sozu-connector-issuer`, which are not on crates.io, so `cargo publish -p sozu` stops with `no matching package named `sozu-acme-connector` found`. In `crates/bin/Cargo.toml`, remove the lines of these two dependencies, the three features and the `[[test]]` table of `connector_acme_log_target`, then use `cargo publish --allow-dirty -p sozu`. Do not commit this change.
>
> The package on crates.io has therefore neither `sozu connector acme`, nor `sozu connector issuer`, nor `sozu connector token`. Who wants these commands builds from the tree: `cargo build -p sozu --release --locked --features connector-acme,connector-http`.
>
> The archives, the Docker image, the RPM and the Arch package are not concerned: they are built from the tree, without these features.

> **Before the next release:** the account that publishes must own every crate of this list, or be in a team that does: `cargo owner --list <crate>` tells. On 2027-01-01, `poule` and `sozu-prometheus-connector` each had one owner on crates.io, a person, not the same for the two, and no team. `sozu-command-lib` and `sozu-proto` depend on `poule`, so nothing from step 3 on can be published when step 1 fails; `sozu` depends on the connector, so it cannot be published when step 5 fails. The owner of each one has to add the releaser, or a team that owns `sozu`: `cargo owner --add <login> <crate>`. The other crates of the list that are on crates.io had the releaser or one of their teams among their owners on that day.
>
> `sozu-proto` and `sozu-runtime-mio` were never published. Whoever publishes a crate first owns it alone: add the teams that own `sozu` right after (`cargo owner --add github:sozu-proxy:<team> <crate>`). A name on crates.io is for ever, so have these two confirmed before that.

Refresh both lockfiles through Cargo after the version changes:

```sh
cargo update --workspace
cargo update --manifest-path crates/testing/fuzz/Cargo.toml --workspace
cargo build --locked
```

Commit all changed manifests, both lockfiles, the RPM version and the changelog.

Wait for the GitHub Actions build to pass (<https://github.com/sozu-proxy/sozu/actions>).

## Pre-built binaries

After the tag triggers `.github/workflows/release.yml`, eight `sozu-${VERSION}-${TARGET}-${PROVIDER}.tar.gz` archives plus a `SHA256SUMS` file (signed with sigstore cosign keyless — `SHA256SUMS.sig` + `SHA256SUMS.pem`) land on a GitHub draft release alongside SLSA build provenance. The matrix covers three published targets (`x86_64-unknown-linux-{gnu,musl}`, `aarch64-unknown-linux-gnu`) crossed with three crypto providers — `crypto-aws-lc-rs` (default, all 3 published targets), `crypto-ring` (all 3 published targets), and `crypto-openssl` (gnu targets only — `rustls-openssl` needs a vendored OpenSSL on musl). There is no `fips` archive: `aws-lc-fips-sys`, which only that feature links, declares the licence `ISC AND (Apache-2.0 OR ISC) AND OpenSSL`, and publication is held pending a legal opinion ([#2195](https://github.com/sozu-proxy/sozu/issues/2195)). `fips` stays a feature to build from source, and CI goes on building it. `aarch64-unknown-linux-musl` is intentionally excluded from the prebuilt matrix: `jemalloc-sys 0.5.4+5.3.0-patched`'s autoconf cross-compile probe (host=aarch64-unknown-linux-musl, build=…-gnu) cannot link any of its three atomics test programs against the `musl-tools`-supplied `musl-gcc` wrapper on the arm64 runner, so jemalloc 5.3.0 falls through to `#error "Don't have atomics implemented on this platform."`. Re-introduce the cell once a real `aarch64-linux-musl-gcc` cross toolchain is wired into CI. Each tarball contains the stripped `sozu` binary, `LICENSE-AGPL3`, `LICENSE-LGPL3`, `THIRD-PARTY-LICENSES.txt`, `README.md`, `CHANGELOG.md`, the production-shaped `os-build/config.toml`, both shipped systemd units, and a `SOURCE.txt` corresponding-source pointer that records the target, the crypto provider and the Cargo features for the cell.

Every artefact built from this tree defaults to `crypto-aws-lc-rs`, and each keeps a ring opt-out: a source build (`cargo build -p sozu`; ring with `--no-default-features --features jemallocator,simd,crypto-ring`), the tarballs (the `-crypto-ring` tarballs stay in the matrix), the Docker image (`ARG CRYPTO_PROVIDER=crypto-aws-lc-rs`; ring with `--build-arg CRYPTO_PROVIDER=crypto-ring`), the RPM (`%bcond crypto_aws_lc_rs 1`; ring with `rpmbuild --without crypto_aws_lc_rs --with crypto_ring`) and the Arch package (`_crypto_provider='crypto-aws-lc-rs'` in the PKGBUILD). The builds with `crypto-aws-lc-rs` or `fips` also have the commands `sozu connector pki|pulsar` and `sozu exporter prometheus|pulsar`. Those with ring or OpenSSL do not, because these commands link aws-lc-rs. `crates/bin/tests/package_recipes.rs` holds the recipes to it. The release `build` step, the Dockerfile, the RPM spec and the PKGBUILD set `AWS_LC_SYS_USE_SYSTEM=0`, and the last three `AWS_LC_FIPS_SYS_USE_SYSTEM=0`: without them `aws-lc-sys` and `aws-lc-fips-sys` link a system AWS-LC that `OPENSSL_DIR` or pkg-config exposes and that passes their probe, instead of the AWS-LC of the locked crate version. They set `LIBZ_SYS_STATIC=1` for the same reason: without it the Pulsar commands make the binary load the `libz.so.1` of the system when the build machine has the development files of zlib.

`THIRD-PARTY-LICENSES.txt` has the licence texts of what the binary links. The release archives, the Docker image, the RPM and the Arch package each write theirs with `os-build/third_party_licenses.py`, from the features of their own build. A `fips` image or package has none, and the script refuses that feature ([#2195](https://github.com/sozu-proxy/sozu/issues/2195)). The `cargo audit` job writes the file of every archive on each pull request, so a dependency that needs a decision fails there and not on the tag: a crate without a text, a licence the script does not know, a licence in the comments of a source file that no text of its crate has. The message names the table of the script to complete. The Docker image and the archives also stop when the toolchain lacks the texts of its standard library; the RPM and the Arch package, built with the Rust of the distribution, say so in the file. When `rust-toolchain` moves, compare the texts of `os-build/licenses/` with those of the new Rust and raise `RUST` in the script: a musl build stops until then.

For stable tags (`X.Y.Z`), the workflow also pushes `clevercloud/sozu:${VERSION}` and `clevercloud/sozu:latest` to Docker Hub. RC tags (`X.Y.Z-rc.N`) are marked as GitHub prereleases and skip the `:latest` move; they also do not push a tagged Docker image. `workflow_dispatch` rebuilds of an existing stable tag publish only `clevercloud/sozu:${VERSION}` and do **not** move `clevercloud/sozu:latest`. A tag up to 2.3.8 predates the move of the crates under `crates/`: dispatch its rebuild from the tag itself (`gh workflow run release.yml --ref <tag> -f tag=<tag>`), so that the workflow and the tree agree on the paths. To deliberately move `:latest` you must push the corresponding git tag (force-push of an immutable tag is blocked by repo policy — bump the patch version instead).

The pre-existing `dockerhub` job in `.github/workflows/ci.yml` is gated off on tag pushes — version-pinned and `:latest` images come exclusively from the release workflow. A push to `main` produces the `clevercloud/sozu:${SHA}` alias. The merge queue builds the image without link-time optimisation and without pushing it, and a pull request does not build it.

Verify the Docker Hub tag, then click 'Publish' on the draft release.

## Following checks

Verify that the [Docker container](https://hub.docker.com/r/clevercloud/sozu/) was built correctly.

Update related projects to use the latest version of `sozu-command-lib`:

- [clever-operator](https://github.com/CleverCloud/clever-operator)
- [sozu-demo](https://github.com/sozu-proxy/sozu-demo)
- the `sozu-*-discovery` repositories under `CleverCloud`

[`crates/connectors/acme/`](crates/connectors/acme/) replaces the archived repository `sozu-proxy/sozu-acme`: there is nothing to update there.
