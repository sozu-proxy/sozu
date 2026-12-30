# Runtime: a stable Alpine release, deliberately not pinned by digest so a
# rebuild picks up the release's security updates. The builder's musl target
# links statically (`crt-static`), so this release need not match the
# builder's, and `ALPINE_VERSION` selects only the runtime stage.
ARG ALPINE_VERSION=3.24

# Builder: the official Rust image at the toolchain pinned in `rust-toolchain`,
# on a stable Alpine release, pinned by digest. It replaces `alpine:edge` and
# its rolling `rust`/`cargo` packages: on 2026-10-02 edge shipped
# `rust 1.99.0-r0` with a broken standard library ("only metadata stub found
# for `rlib` dependency `std`"), and the image build on `main` failed until
# Alpine published `1.99.0-r1`. The toolchain now moves only when this line
# does. Raise it together with `rust-toolchain`, every `rust-version`, the
# workflow pins and `RUST` in `os-build/third_party_licenses.py`, without which
# this build stops; take the new digest from
# `docker buildx imagetools inspect rust:<version>-alpine<release>`.
FROM rust:1.98.0-alpine3.23@sha256:4743b6231029d726d7a0f81d730a7c9f4eff23225a4499c01e275efb5e260235 AS builder

# The image's toolchain must be the one `rust-toolchain` names: fail instead
# of letting rustup download another one behind the build's back.
ENV RUSTUP_AUTO_INSTALL=0

RUN apk add --no-cache \
  build-base \
  cmake \
  pkgconf \
  protobuf \
  protobuf-dev \
  python3

# The provider defaults to `crypto-aws-lc-rs`, as the `sozu` binary's Cargo
# default does; `--build-arg CRYPTO_PROVIDER=crypto-ring` builds a ring-only
# image. The build below passes `--no-default-features`, so exactly the named
# provider is compiled. A non-FIPS aws-lc-sys builds AWS-LC with `build-base`'s
# C compiler and its pregenerated bindings for `x86_64-unknown-linux-musl` and
# `aarch64-unknown-linux-musl`; `cmake` stays installed as its fallback.
ARG CRYPTO_PROVIDER=crypto-aws-lc-rs

# Provider-specific build dependencies: `crypto-openssl` links OpenSSL
# statically, and `fips` builds aws-lc's FIPS module, whose CMake build needs
# Go and Perl.
RUN case "${CRYPTO_PROVIDER}" in \
  crypto-openssl) apk add --no-cache openssl-dev openssl-libs-static ;; \
  fips) apk add --no-cache go perl ;; \
  esac

# aws-lc-sys and aws-lc-fips-sys link a system AWS-LC instead of building the
# vendored one whenever `OPENSSL_DIR` or pkg-config points at an install that
# passes their probe; `0` skips that detection, so the image always carries
# the AWS-LC of the locked crate version. `LIBZ_SYS_STATIC=1` does the same for
# zlib, which the Pulsar commands need.
ENV AWS_LC_SYS_USE_SYSTEM=0 \
  AWS_LC_FIPS_SYS_USE_SYSTEM=0 \
  LIBZ_SYS_STATIC=1

COPY . /usr/src/sozu
WORKDIR /usr/src/sozu

# `-p`, not a bare `mkdir`: `COPY . /usr/src/sozu` above brings in whatever the
# build context holds, and `.dockerignore` excludes only `.git` and `target`.
# A tracked file under `.cargo/` therefore creates this directory before the
# step runs, and a bare `mkdir` fails the build with "File exists". The repo
# tracks none today, but it did while a `cargo audit` advisory exception lived
# there, and `-p` costs nothing.
RUN mkdir -p .cargo
RUN cargo vendor --locked >.cargo/config.toml

# Unset, both leave the release profile of `Cargo.toml` as it is, which is what
# a published image is built with. The merge queue turns link-time optimisation
# off, most of the time of this build (`dockerhub` in `.github/workflows/ci.yml`).
ARG CARGO_PROFILE_RELEASE_LTO
ARG CARGO_PROFILE_RELEASE_CODEGEN_UNITS

# `-p sozu`: Cargo unifies features over the packages it builds together, and
# `sozu-e2e`, another default member, turns on the test hooks of `sozu-lib`.
#
# The connector and exporter commands link aws-lc-rs, so only the images that
# have it as their provider get them.
#
# `target/licenses/` is what the image ships of the licences: those of Sōzu, and the texts of
# what the binary links, written from the features of the build. An image with `fips`
# has only the former: https://github.com/sozu-proxy/sozu/issues/2195.
RUN case "${CRYPTO_PROVIDER}" in \
  crypto-aws-lc-rs | fips) commands=,connector-pki,connector-pulsar,exporter-prometheus,exporter-pulsar ;; \
  crypto-ring | crypto-openssl) commands= ;; \
  *) echo "unknown CRYPTO_PROVIDER: ${CRYPTO_PROVIDER}" >&2; exit 1 ;; \
  esac; \
  cargo build -p sozu --release --frozen --no-default-features \
    --features "jemallocator,simd,${CRYPTO_PROVIDER}${commands}" && \
  mkdir target/licenses && cp LICENSE crates/command/LICENSE-LGPL3 target/licenses/ && \
  { [ "${CRYPTO_PROVIDER}" = fips ] || python3 os-build/third_party_licenses.py --require-complete \
    --features "jemallocator,simd,${CRYPTO_PROVIDER}${commands}" \
    --output target/licenses/THIRD-PARTY-LICENSES.txt; }

FROM alpine:${ALPINE_VERSION} AS bin

EXPOSE 80
EXPOSE 443

VOLUME /etc/sozu
VOLUME /run/sozu

RUN mkdir -p /var/lib/sozu

RUN apk update && apk add --no-cache \
  llvm-libunwind \
  libgcc \
  ca-certificates

COPY --from=builder /usr/src/sozu/target/release/sozu /usr/local/bin/sozu
COPY --from=builder /usr/src/sozu/target/licenses/ /usr/share/licenses/sozu/
COPY os-build/config.toml /etc/sozu/config.toml

ENTRYPOINT ["/usr/local/bin/sozu"]
CMD ["start", "-c", "/etc/sozu/config.toml"]
