# `sozu top` — live operator TUI

`sozu top` is a btop/htop-style terminal dashboard for the Sōzu reverse
proxy. It surfaces metrics that Sōzu already emits (per-cluster, per-
backend, H2-flow, slab-saturation, recent control-plane events), in a
single screen with sparklines, sortable tables, and a colour-coded
event tail. The subcommand is gated behind the optional `tui` Cargo
feature so production binaries built without `--features tui` do not
pull `ratatui`, `crossterm`, or any other TUI dependency.

```bash
cargo build -p sozu --features tui --release
sozu --config /etc/sozu/config.toml top
sozu --version       # reports `+tui` when the subcommand is linked
```

## Architecture at a glance

- Four synchronous transport threads poll the master over the existing
  unix command socket, each on its own dedicated connection:
  - **Collector** sends `QueryMetrics` every `--refresh-ms`
    (default 1 s) and pushes each `AggregatedMetrics` into a
    bounded-1 channel with publish-or-skip-on-backpressure semantics.
  - **Events** subscribes to the control-plane event stream (backend
    up/down, cluster added/removed, certificate added/removed, …).
  - **Listeners** polls `ListListeners` every 5 s.
  - **Certs** polls `QueryCertificatesFromTheState` every 30 s.
  - On exit, the three polling threads leave their interval wait at
    once, so quitting never waits out the 5 s or 30 s cadence: the
    longest wait left is the events thread's 1 s bounded read, plus a
    round trip already in flight.
  - A thread whose connection is lost opens another one: at its next poll
    for the first three, a second later for the events. `sozu top` therefore
    goes on after a restart of Sōzu, without the events published meanwhile.
- A single UI thread owns the terminal, polls crossterm input on a
  30 fps cap, and synchronises frame output via DEC mode 2026
  (`BeginSynchronizedUpdate` / `EndSynchronizedUpdate`) so tmux and
  iTerm2 see one atomic paint per frame.
- The TUI auto-elevates the worker's metric cardinality to `Backend`
  by leasing it through a `SetMetricDetail` runtime verb. The lease
  is `client_id`-keyed, TTL-bounded (default 60 s, at most 300 s), and
  self-expires server-side if the TUI crashes — within TTL plus the
  worker's 5 s janitor cadence and 1 s poll timeout, without any further
  command — so a dead `sozu top` cannot permanently elevate cardinality. Renewal runs at half-TTL.
  A renewal that fails shows in the status bar, and the next one asks for a
  new lease on a new connection.

## Panes

Numbered tabs at the top of the screen; key digits map directly.

| Tab | Pane | Drives |
|-----|------|--------|
| `1` | OVERVIEW | Four sparklines (REQUESTS/SEC, p99 LATENCY, SERVICE TIME p99, SATURATION) with big numerals + trend glyphs (`▲ ▼ ●`). Each sparkline covers the last 60 samples whatever the terminal width (60 s at the default `--refresh-ms` of 1000), oldest sample on the left and newest on the right edge: a fresh session fills it from the right, a full ring spans the whole cell, and a cell narrower than 60 columns keeps the peak of the samples that share a column. SATURATION is the slab of the fullest worker. |
| `2` | CLUSTERS | Sortable per-cluster table (cluster_id, rps, err%, p50, p99, backends_available/total). The available backends are those of the worker that finds the fewest. Default sort: error-rate desc. |
| `3` | BACKENDS | Sortable per-backend table (cluster, backend, bw down/up, connections, p50, p99, requests). Default sort: bandwidth desc. |
| `4` | LISTENERS | HTTP / HTTPS / TCP / UDP listener inventory; refreshed every 5 s. |
| `5` | CERTS | The certificates of each HTTPS listener: address, name and end of the fingerprint, one row per name; refreshed every 30 s. The address is `-` when the main process is of a version that does not give it. |
| `6` | H2 | Active streams, ALPN H2 share, flow-control gauges, frame counters, and CVE flood-mitigation counters: every `h2.flood.violation.*` key the H2 flood detector emits (see [HTTP/2 flood mitigations](configure.md#http2-flood-mitigations)), plus `h2.flood.stream_refused`. |
| `7` | EVENTS | Colour-coded tail of `SubscribeEvents`. BACKEND_DOWN / NO_AVAILABLE_BACKENDS / WORKER_KILLED in hot, BACKEND_UP / CLUSTER_RECOVERED in cool, METRIC_DETAIL_CHANGED in accent. |

Threshold-driven row tinting is consistent across all panes:

- **Critical (hot, bold)**: p99 over `latency_p99_critical_ms` (500 ms
  default), 5xx ratio over `error_ratio_critical_pct` (1 %), all
  backends down for a cluster.
- **Pulse (background tint, 4 s)**: cluster appeared, cluster
  disappeared, backend went down. Pulses take precedence over the
  steady threshold tint so transitions catch the eye on rows that are
  already red. A cluster or a backend that leaves the metrics keeps its
  row for that time, marked `gone` and with its last values.

A 5-line big-text alert banner overlays the active pane when the
threshold table is critical, with a copyable side strip for tmux
scrollback and screen readers.

## Key bindings

| Key | Action |
|-----|--------|
| `1`-`7` | Jump to the numbered tab. |
| `Tab` / `Shift-Tab` | Cycle tabs forward / backward. |
| `s` / `F6` | Cycle the active sort column (CLUSTERS, BACKENDS). |
| `S` | Reverse the sort order (CLUSTERS, BACKENDS). |
| `p` / `P` / `F5` | Pause / resume the snapshot feed. |
| `F2` | Cycle the glyph mode (Block, Braille, TTY). |
| `:` / `F3` / `F4` | Open the command palette. |
| `?` / `F1` | Toggle the help overlay: a popup listing these key bindings and the palette commands, drawn over the active pane. |
| `Esc` | Cancel the palette, else close the help overlay, else remove the message of the status bar. |
| `q` / `Q` / `Ctrl-C` / `F10` | Quit. SIGINT / SIGTERM also restore the terminal cleanly, and `sozu top` leaves when its terminal is closed. |

The command palette (`:`) accepts `:overview`, `:cluster`, `:backend`,
`:listener`, `:cert`, `:h2` and `:event` to jump to a tab (the plural
forms and `:o :c :b :l :e` also work), `:help` / `:h` / `:?` to toggle the
help overlay, and `:quit` / `:q`. `Enter` applies, `Esc` cancels. Press
`?` instead of `F1` where the terminal emulator keeps `F1` for its own help
window.

The bottom function-key bar (`F1 Help · F2 Glyphs · F3 Find · F4 Filter
· F5 Pause · F6 Sort · F7 · F8 · F9 · F10 Quit`) leaves `F7`-`F9` as
reserved slots that do nothing yet; `F3` and `F4` both open the command
palette. On CLUSTERS and BACKENDS the right of the bar names the active
sort column.

The bar is also the status bar. A message takes its right-hand part for
10 seconds, or until `Esc`: an unknown palette command, a skin that does
not load, a metric detail lease that was refused, a poll that failed. A
poll that keeps failing says so at each attempt. Several messages at
startup share the line, and a narrow terminal cuts what does not fit.

## Cardinality (`SetMetricDetail` lease)

The TUI auto-applies a `Backend`-level lease on startup so the
BACKENDS / per-backend rows on CLUSTERS and OVERVIEW carry real
data. The lease appears as an `EventKind::METRIC_DETAIL_CHANGED` event
in the EVENTS pane. Override with `--detail process|frontend|cluster|
backend` or `--lease-ttl-seconds N`; `frontend` gives the metrics of
`process` today. Workers that pre-date the verb
(e.g. inherited from a prior master across an `UpgradeMain`) reply
with the standard `unknown request type` error; the remaining workers
still apply the lease normally, and the status bar says what the others
answered. Production deployments keep master
and workers in sync via the upgrade path, so this mixed-version state
is transient.

## Skins

`--skin <name>` (with `SOZU_TOP_SKIN` env override for k9s parity)
resolves a TOML skin file from one of:

1. `$XDG_CONFIG_HOME/sozu/skins/<name>.toml` (fallback `$HOME/.config/
   sozu/skins/<name>.toml`).
2. `/etc/sozu/skins/<name>.toml` for system-wide skins.

Schema (all `#RRGGBB` hex strings; `categorical` is optional and falls
back to the built-in Okabe-Ito + Viridis high-end palette). `categorical`
colours the names of the clusters on CLUSTERS and BACKENDS: a name always
gets the same colour of the list, on both panes, and a row with a critical
or a pulse tint keeps that tint.

```toml
primary   = "#e8e8f0"   # headings, focused tab, big-text numerals
secondary = "#b4b8c0"   # status text, function-key labels
accent    = "#56c0f0"   # active sort column, popups, palette prompt
cool      = "#39ad98"   # "all is well" sparkline tails
warm      = "#f5bf4f"   # mid-high sparkline tails
hot       = "#e8545a"   # alert peaks + row-critical
muted     = "#606470"   # tab labels not in focus, rule lines
categorical = [
    "#009e73", "#56b4e9", "#d55e00", "#cc79a7",
    "#f0e442", "#0072b2", "#e69f00", "#f7d13c", "#5ec961",
]
```

Path safety: `--skin` rejects names containing `..`, `/`, or `\` so
`--skin ../../etc/passwd` cannot escape the skins directory. On a
missing file or parse error the TUI surfaces a one-line diagnostic in
the status bar and falls back to the built-in palette.

## Glyphs

Three sparkline / bar ramp modes resolve via this cascade unless
`--glyphs braille|block|tty` is passed explicitly:

1. `TERM` is not set, or reports `dumb`, `linux`, `xterm-old`, or `*-mono*` →
   7-bit ASCII (`. , - = + * o #` for the trends of the H2 pane, a part of
   them for the sparklines).
2. `LC_ALL` / `LC_CTYPE` / `LANG` ends in `UTF-8`/`UTF8` AND is not
   `C` / `POSIX` / `C.UTF-8` → Braille mosaics
   (`⡀ ⡄ ⡆ ⡇ ⣇ ⣧ ⣷ ⣿`).
3. Otherwise: Unicode block elements (`▁ ▂ ▃ ▄ ▅ ▆ ▇ █`). Broadest
   Unicode-terminal compatibility without nerd-font dependency.

## Accessibility

The default Okabe-Ito categorical palette is colour-blind safe in
isolation and distinguishable across the three common dichromatic
types. Critical/warm/cool tiers are always backed up by a redundant
glyph (`▲ ▼ ●` on the OVERVIEW pane, `▲ ▼` on sortable column
headers) so the colour signal isn't load-bearing on its own.

## Mouse capture

Mouse is on by default. Some multiplexers mis-route SGR mouse events
to the underlying shell when the TUI exits; if that happens to you,
add `--no-mouse`. SIGINT / SIGTERM / panic all restore the terminal
via the `RawModeGuard::Drop` path (raw mode disabled, mouse capture
released, cursor shown, alt-screen left) so the shell stays usable
even after a hard crash.

## Test affordances

- `--tick-once` waits for the first metrics, draws one frame with them
  and exits. Useful for smoke tests and CI snapshots.
- `--snapshot N` renders `N` frames to stdout and exits. It takes no
  terminal control: no raw mode, no alternate screen, no mouse capture,
  no keyboard input, and a fixed 80x24 frame instead of the terminal's
  size. It therefore runs without a controlling terminal (CI, a pipe,
  `ssh -T`); stdout receives the frames' ANSI escape sequences.
- Neither draws a frame before it has metrics. When the main process sends
  none within 5 seconds and one `--refresh-ms`, they say why on the standard
  error and exit with a status other than 0.
- The `insta` snapshot tests under `crates/bin/src/ctl/top/snapshots/`
  draw the panes at 80x24 or 120x40; run with `cargo test
  -p sozu --features tui snapshot_tests`. Accept changes with
  `cargo insta review`.

## Operational footguns

- `--features tui` materially changes the binary size and dependency
  graph. Default `sozu` builds do not have it; this is by design.
- The TUI's cardinality lease elevates the worker's keyspace while
  running; the `EventKind::METRIC_DETAIL_CHANGED` audit trail lets
  StatsD scrapers see the change. The configured floor is restored
  on lease expiry (TTL) or explicit revoke (clean exit).
- `MetricDetail = Backend` can balloon the per-backend keyspace on
  high-cardinality fleets — every backend gets its own labelled time
  series at the StatsD / Prometheus sink. If you see operator-side
  metric pipelines saturate, override with `--detail cluster` and
  lease at the lower tier.
- The render loop looks at its input 30 times a second, and draws only when
  something on the screen changed.
- Transport layout: `sozu top` opens five connections to the command socket,
  one for each of its four transport threads and one for the cardinality
  lease, and a sixth to the events socket when `events_socket` is
  configured. That one closes at each main upgrade: the backend events come
  from the command socket, without the tags of the cluster nor the worker,
  until `sozu top` is connected to it again. Sized for a single operator on one terminal: each one also
  polls the metrics of every worker once per `--refresh-ms`.
- Privacy: `sozu top` writes `sozu top` as the reason of its lease in the
  audit log (text + JSON sinks). Another client that sends
  `SetMetricDetail` chooses its own text. Avoid embedding PII, customer
  IDs, or ticket references that should not leave the host's audit
  boundary. `client_id` and `reason` are length-capped server-side (64 / 256
  bytes) and stripped of `,`/`=`/control bytes before being rendered
  into the audit columns, so the values cannot smuggle adjacent KV
  columns into a SIEM that ingests on `, ` / `=`.
