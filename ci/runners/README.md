# Sōzu self-hosted GitHub Actions runner image

**No workflow uses this directory.** It describes the runners that ran on a Clever Kubernetes
Engine (CKE) cluster, under the labels `sozu-general` and `sozu-bench`. The cluster was deleted, and
[#1948](https://github.com/sozu-proxy/sozu/pull/1948) moved the jobs away on 2026-12-03. The
self-hosted jobs of today ask for the label `clever-sozu`, whose machines are not described in this
repository: the comment "Where a job runs" in `.github/workflows/ci.yml` says which jobs of that workflow they
take, and `benchmarks.yml`, `grpc-e2e.yml` and `simulation-sweep.yml` use them too.
What follows describes those CKE runners, and the jobs of today that need a GitHub-hosted machine.

`Dockerfile` extends the upstream Actions Runner Controller (ARC) default runner image
(`ghcr.io/actions/actions-runner:latest`, runner UID `1001`, home `/home/runner`) with the
system packages and Rust toolchains that the pipeline jobs of `.github/workflows/ci.yml`
installed on every run: `protobuf-compiler`, `cmake`, h2spec `2.6.0`, and the four toolchains
`1.98.0` (default, matches `rust-toolchain`), `stable`, `beta`, and `nightly` (with `clippy` on
all four and `rustfmt` on `nightly`). Baking these in removes that per-run install cost from
every CI job that ran on the CKE-hosted runners. The image also has Go, which builds the FIPS
module of AWS-LC for the `fips` feature.

## What does not run on these runners

Four process-level suites, `upgrade_fd_inheritance_e2e`, `mutable_commands_runtime_e2e`
(including its published 2.3.1 case), `protected_health_check_refusal_e2e` (including its
published 2.3.1 refusal case) and `main_upgrade_compatibility_matrix_e2e`, read
`/proc/<main pid>/...` of the hardened (non-dumpable) main, which only a root of a user namespace
can do. The protected health-check suite needs the
same observer to prove that a header value read from a `value_file` leaves no trace in the
output, logs, listings or saved state of the main and its workers. Each compiled test executable
therefore runs as root of a private user namespace in the `proc-observer-e2e`
and `proc-observer-full` jobs of `.github/workflows/ci.yml`, on GitHub-hosted `ubuntu-latest`
VMs over the nine cells of `pipeline` and `pipeline-full`. Cargo and the checkout stay owned by the normal runner user. Each executable crosses
three stages, `sudo setpriv --reuid <uid> --regid <gid> --clear-groups --inh-caps +sys_admin
--ambient-caps +sys_admin unshare --user --map-root-user -- <ELF>`:

1. Host root runs `setpriv`, which uses PR_SET_KEEPCAPS while switching to the recorded runner
   UID and GID with no supplementary groups and temporarily retains root's permitted/effective set
   internally. After it raises inheritable and ambient `CAP_SYS_ADMIN` and execs `unshare`, that
   exec receives only `CAP_SYS_ADMIN` as permitted, effective, inheritable and ambient; the
   bounding set is untouched. Ubuntu's AppArmor user namespace policy exempts an unconfined
   process holding that capability in its current user namespace, so the runner identity may
   create the namespace, and `unshare` uses it for the outer namespace.
2. `unshare --user --map-root-user` creates a private user namespace and, seeing the runner
   identity as its effective UID and GID, writes the simple single-extent self-map of that
   identity to namespace `0:0` itself, so no `newuidmap`/`newgidmap` helper (Ubuntu `uidmap`) and
   no subordinate-ID authorization is involved. The runner-owned executable stays reachable.
   Creating the namespace replaces the credentials and clears the ambient set, so no
   `CAP_SYS_ADMIN` remains valid in the initial namespace.
3. The compiled ELF runs as namespace root and receives only capabilities bound to that new child
   user namespace, such as `CAP_SYS_PTRACE`.

A fail-closed `Probe the observer user namespace boundary` step verifies this boundary on the
hosted runner before any Cargo command: a runner-owned temporary executable in the checkout must
run through the same wrapper as namespace UID and GID `0` under exactly one `0 <runner id> 1`
extent in each of `/proc/self/uid_map` and `/proc/self/gid_map`, then run a nested `unshare --user
--map-current-user` whose shell must again be UID and GID `0`, and is removed on every exit. No host
AppArmor, sysctl, seccomp, file capability, subordinate-ID setting, nor checkout or target ownership
or mode is changed; the probe's temporary script is chmod 0700.
`--map-current-user` under a bare `sudo` would map host root instead and leave
the runner-owned path inaccessible. The FD fixture spawns the main directly, so its own test
process is the observer; the mutable-commands fixture also launches its mains through its own
nested `unshare --user --map-current-user`, which is distinct from the outer mapping and
unchanged. The CKE pods' current environment refuses user namespace creation;
which component of its kernel policy does so is not established, so none is named here.

`os-build/systemd/test-hardening.sh` does not run here either. It installs the packaged
`sozu.service` with the opt-in `hardening.conf` drop-in and drives it through `systemctl`, which
needs `sudo` and systemd as PID 1. The `systemd-hardening` job of `.github/workflows/ci.yml` runs
it on a GitHub-hosted `ubuntu-latest` VM, with a binary it compiles there.

The `kawa-aarch64` job of `ci.yml`, which needs an ARM machine, and the jobs of
`.github/workflows/protocol-services.yml` run on GitHub-hosted machines too.

## Image reference

```
clevercloud/sozu-ci-runner@sha256:ced2e7e53baecea7d44c610502ed83976d0880adf650600d7def9196fc06af21
```

The image is on Docker Hub. Both scale-set manifests, `ci/runners/arc/values-general.yaml` and
`ci/runners/arc/values-bench.yaml`, name it by this digest in `template.spec.containers[0].image`, so
a new build changes nothing until they name its digest. No workflow builds it: a maintainer built
and pushed it by hand. The upstream base image
(`ghcr.io/actions/actions-runner:latest`) is a mutable `latest` tag, so a rebuild can pick
up an unreviewed upstream change; pinning it to a digest is a possible future hardening step, not
done here.

Built size is large — `docker images sozu-ci-runner:local` reports roughly 6 GB, mostly the four
Rust toolchains. Budget node disk and image-pull time accordingly when sizing the runner nodes
that will pull this image.

## Rebuilding locally

```bash
docker build -t sozu-ci-runner:local -f ci/runners/Dockerfile ci/runners
```

Smoke-test the toolchains after a rebuild:

```bash
docker run --rm sozu-ci-runner:local bash -lc \
  'set -e; for tc in 1.98.0 stable beta nightly; do rustup run $tc rustc --version; done; \
   cargo clippy --version; cargo +nightly fmt --version; h2spec --version; protoc --version; cmake --version'
```

Expected: four `rustc X.Y.Z` lines (one per toolchain, `1.98.0` exact for the default), plus
clippy/fmt/h2spec/protoc/cmake version output, with no error.

## Pushing to Docker Hub

Pushing requires a Docker Hub account with write access to the `clevercloud` organisation. Never
hardcode its credentials in this repository or in the image.

```bash
docker login -u <your-docker-hub-username>
docker tag sozu-ci-runner:local clevercloud/sozu-ci-runner:latest
docker push clevercloud/sozu-ci-runner:latest
```

`docker push` prints the digest of the image. Write it in the two manifests of `ci/runners/arc/`.

## Docker-in-Docker: explicitly out of scope here

This image deliberately does **not** bundle a Docker daemon, `dind`, or a Docker CLI beyond what
the base ARC image already ships. Upstream ARC discourages baking Docker-in-Docker into the
runner image itself (see `actions/actions-runner-controller`'s
`docs/deploying-alternative-runners.md`).

`.github/workflows/release.yml` has a `docker-release` job that builds and pushes
`clevercloud/sozu:*` to Docker Hub via `docker/setup-buildx-action`, `docker/login-action`, and
`docker/build-push-action`. For that job to run on a self-hosted CKE runner, the `sozu-general`
ARC scale-set values (not covered by this change) need `containerMode: dind` (or an equivalent
docker-socket/sidecar setup) — this runner image itself stays Docker-free.
