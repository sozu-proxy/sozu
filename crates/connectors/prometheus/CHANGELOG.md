# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `sozu exporter prometheus` runs this exporter from the `sozu` binary. The crate
  has a library for it.
- `sozu_metrics_queries_count` counts the metrics queries sent to Sōzu, by
  `outcome`.

### Changed

- The crate moved from `CleverCloud/sozu-prometheus-connector` to the repository
  of Sōzu and takes its version number: the next version after 0.5.4 is the one
  of the next Sōzu.
- **Breaking.** `http_access_requests_count` and `http_access_requests_duration`
  lose their `host` label, and `method` is `OTHER` for a method that is not one
  of the nine of RFC 9110 and RFC 5789.
- `/metrics` sends Sōzu one query at a time and answers from the last outcome for
  `metrics-cache-ttl-seconds` (5 by default, 0 keeps nothing).
- Raised the Minimum Supported Rust Version from `1.95.0` to `1.98.0`, matching
  the Sōzu workspace's `rust-toolchain`.

### Fixed

- An error in a configuration file no longer quotes its text, which can hold a
  credential.
- The headers of a request and the configuration, with the `dsn` of Sentry, are
  no longer written in the spans, which go to the log and to Sentry.
- An invalid `dsn` stops the program with an error, not a panic.

## [0.5.4] - 2026-12-05

### Changed

- Upgraded `sozu-command-lib` `2.3.7` → `2.3.8` and `sozu-client` `0.7.0` →
  `0.7.2` to align the connector's protocol types with Sōzu 2.3.8, which adds
  the `ListenerHandoff` request and two `ServerConfig` fields. Since
  `sozu-client` `0.7.1`, an expired request deadline wins over already
  buffered `Processing` responses.
- Upgraded `clap` `4.6.7` → `4.6.10`, `mime` `0.3.17` → `0.3.18`, and
  `sentry` and `sentry-tracing` `0.49.5` → `0.49.6`, and refreshed the full
  lockfile through Cargo. Every other direct dependency is already at its
  latest release. The Sentry `ClientOptions` documentation links in
  `example.config.toml` and `src/svc/logging.rs` point at `0.49.6`.

### Fixed

- SIGTERM, which `systemctl stop` sends, takes the same graceful exit path as
  SIGINT (Ctrl-C): the connector logs `Gracefully halted`, drops the Sentry
  guard, which flushes pending events within Sentry's shutdown timeout, and
  exits with status 0, instead of being killed by the signal's default action.

## [0.5.3] - 2026-11-24

### Changed

- Upgraded `sozu-command-lib` `2.3.4` → `2.3.7` to align the connector's
  protocol types with Sōzu 2.3.7.
- Raised the Minimum Supported Rust Version from `1.93.1` to `1.95.0`, matching
  `sozu-command-lib 2.3.7`.

## [0.5.2] - 2026-11-05

### Changed

- Upgraded `sozu-command-lib` `2.3.1` → `2.3.3` and `sozu-client`
  `0.6.1` → `0.6.2` to align the connector's protocol types with Sōzu 2.3.3.
  The generic exporter continues to pass through the metrics Sōzu reports
  without a connector-side allow-list. Aggregate series remain present when
  `per-worker-metrics = true`; worker series are added with a `worker_id` label.
- Upgraded `sozu-command-lib` `2.3.3` → `2.3.4` and `sozu-client` `0.6.2` →
  `0.7.0`, along with `tokio` `1.53.3` → `1.54.1` and `sentry` and
  `sentry-tracing` `0.49.3` → `0.49.5`. Every other direct dependency is
  already at its latest release.
- Replaced the deprecated combined `sentry_tracing::layer()` with the span,
  breadcrumb and error layers configured to its default level selection:
  `INFO` and above spans become transactions, `WARN` and `INFO` events
  breadcrumbs, and `ERROR` events Sentry events.

## [0.5.1] - 2026-10-15

### Changed

- Upgraded `sozu-command-lib` `2.3.0` → `2.3.1` and `sozu-client`
  `0.6.0` → `0.6.1` to align the connector's protocol types with Sōzu 2.3.1.
  Deploy the Sōzu 2.3.1 runtime itself to obtain the worker configuration
  rollback fix when a frontend order is refused.
- Verified that Sōzu 2.3.1 preserves aggregate metrics in both connector modes
  and adds worker-labelled series only when `per-worker-metrics = true`.

## [0.5.0] - 2026-10-14

### Changed

- Upgraded `sozu-command-lib` `2.2.0` → `2.3.0` and `sozu-client`
  `0.5.1` → `0.6.0` for Sōzu 2.3 compatibility. The generic exporter
  continues to expose new Sōzu counters and gauges without a connector-side
  allow-list.
- Preserved aggregate series when `per-worker-metrics = true` by collecting the
  aggregate and worker breakdown with consecutive Sōzu queries.
- Updated every direct dependency to its latest stable release and refreshed
  the full lockfile through Cargo.
- Raised the Minimum Supported Rust Version from `1.91.0` to `1.93.1`, matching
  `sozu-command-lib 2.3.0`.

## [0.4.0] - 2026-07-16

### Added

- Support for the Sōzu 2.2 metric families introduced for TCP passthrough
  routing by TLS SNI and ALPN:
  - `tcp.sni_preread.routed`, `tcp.sni_preread.active`, and
    `tcp.sni_preread.duration`;
  - `tcp.sni_preread.rejected.{not_tls,malformed_record,malformed_handshake,fragmented,too_large,no_sni,ech_outer_absent,sni_unmatched,alpn_unmatched,proxy_header_invalid,front_closed}`;
  - `tcp.upgrade.sni_preread.failed`.
- Support for Sōzu's `http.frontend.transfer_encoding_smuggling` counter.
  Dotted Sōzu names continue to be exported with underscores and the existing
  `_total` suffix for aggregated proxy metrics or `_worker` suffix when
  per-worker metrics are enabled.

### Changed

- Upgraded `sozu-command-lib` `2.1.1` → `2.2.0` and `sozu-client`
  `0.5.0` → `0.5.1`, and refreshed all compatible dependencies.
- Updated the CI minimum Rust toolchain from `1.88.0` to `1.91.0`, matching
  `Cargo.toml`, `rust-toolchain`, and the Sōzu 2.2 dependency requirement.

## [0.3.0]

### Added

- Opt-in per-worker metrics, gated by the new `per-worker-metrics` configuration
  flag (kebab key, defaults to `false`). When enabled, per-worker series are
  exported with a `worker_id` label: worker proxy metrics under a distinct
  `_worker`-suffixed family, and per-worker cluster/backend metrics under the
  aggregated metric name with an added `worker_id` label. Default-off keeps the
  exported output byte-identical to `0.2.3`.
- `CHANGELOG.md` following the Keep a Changelog format.
- README section documenting the per-worker metrics, the `worker_id` label, and
  the PromQL selectors to pick aggregated (`{worker_id=""}`) versus per-worker
  (`{worker_id!=""}`) series without double-counting.

### Changed

- **Minimum Supported Rust Version raised to `1.88.0`** (from `1.80.0`), forced by
  `sozu-command-lib 2.1.0` and `sentry`/`sentry-tracing 0.48`.
- Upgraded `sozu-command-lib` `1.0.5` → `2.1.0` and `sozu-client` `0.4.3` → `0.5.0`.
  Following the Sōzu 2.x metrics rewrite, all new metric families (e.g. UDP, HTTP/2,
  per-cluster availability) flow through the generic export path automatically.
- Upgraded the remaining dependencies: `axum` `0.7` → `0.8`, `config` `0.14` → `0.15`,
  `clap` `4.4` → `4.6`, `prometheus` `0.13` → `0.14`, `sentry`/`sentry-tracing`
  `0.34` → `0.48`, `thiserror` `1` → `2`, and refreshed `tokio`, `tracing`,
  `tracing-subscriber`, `serde`, `serde_json` to their latest compatible releases.
- Following the Sōzu 2.x rename of several metrics, the connector now exports the
  new (underscored) names: `client_connections_percent` (was
  `client_connections_percentage`), `client_connections_max` (was
  `client_max_connections`), `buffer_in_use` (was `buffer_number`), and
  `http_redirect_template_compile_error` (was
  `http_301_redirect_template_compile_error`). Update dashboards and alerts
  accordingly.
- Per-cluster `Count`/`Time` metrics are now cumulative since worker start (Sōzu
  2.x semantics) instead of hourly. Wrap the corresponding counters in `rate()`
  in PromQL.
- Modernized the CI workflow: `actions/checkout@v4`, `dtolnay/rust-toolchain`
  (replacing the archived `actions-rs/*` actions), added `clippy -D warnings` and
  `rustfmt --check` gates, and pinned the MSRV matrix entry to `1.88.0`.

### Fixed

- Replaced the `unsafe { String::as_mut_vec() }` body assembly with a safe
  `String::into_bytes()` move.
- Corrected `example.config.toml`: the `[sentry]` block used `environment`, which
  does not deserialize into `SentryContext.env` and silently dropped the value;
  it now uses `env`.
- Fixed the `systemd` unit `Description` (it described an unrelated Pulsar
  consumer) and refreshed stale `docs.rs/sentry/0.31.3` documentation links to
  `0.48.2`.
- Fixed the `initialize_with_sentry` doctest, which referenced a non-existent
  crate (`functions_sdk`).
- Corrected the README configuration schema (real kebab `[sozu]` tables), the
  `/metrics` test URL, and removed the documentation of a never-implemented
  `aggregate-backend-metrics` flatten feature.

### Removed

- Dead `replace_dots_with_underscores` helper (no call sites).

[Unreleased]: https://github.com/sozu-proxy/sozu/commits/main/crates/connectors/prometheus
[0.5.4]: https://github.com/CleverCloud/sozu-prometheus-connector/compare/v0.5.3...v0.5.4
[0.5.3]: https://github.com/CleverCloud/sozu-prometheus-connector/compare/v0.5.2...v0.5.3
[0.5.2]: https://github.com/CleverCloud/sozu-prometheus-connector/compare/v0.5.1...v0.5.2
[0.5.1]: https://github.com/CleverCloud/sozu-prometheus-connector/compare/v0.5.0...v0.5.1
[0.5.0]: https://github.com/CleverCloud/sozu-prometheus-connector/compare/v0.4.0...v0.5.0
[0.4.0]: https://github.com/CleverCloud/sozu-prometheus-connector/compare/v0.3.1...v0.4.0
[0.3.0]: https://github.com/CleverCloud/sozu-prometheus-connector/releases/tag/v0.3.0
