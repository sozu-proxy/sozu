//! Pane snapshot tests via `insta` + ratatui's `TestBackend`.
//!
//! Each pane is rendered against an `App` fixture into a `TestBackend` of a
//! fixed size, the resulting `Buffer` is converted to a plain `String`, and
//! `insta::assert_snapshot!` compares against the on-disk snapshot under
//! `crates/bin/src/ctl/top/snapshots/`.
//!
//! Three canonical sizes cover the realistic operator-terminal envelope:
//!
//! - 80x24  — htop's default and the lower-bound modern terminal.
//! - 120x40 — typical full-screen SSH session.
//! - 200x60 — multi-monitor pane / projector.
//!
//! Snapshots strip background-colour metadata: we only assert the
//! character grid + foreground style, since terminal-specific colour
//! rendering varies by emulator and would make snapshots brittle without
//! adding regression value.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use sozu_command_lib::proto::command::{
    AggregatedMetrics, BackendMetrics, ClusterMetrics, FilteredMetrics, ListenersList, Percentiles,
    filtered_metrics,
};
use sozu_lib::metrics::names;

use super::app::{ActiveTab, App, SPARKLINE_DEPTH};
use super::panes;
use super::render;
use super::theme::Skin;
use super::transport::{CertRow, CertsSnapshot, ListenersSnapshot, Snapshot};

/// Render `draw` into a `TestBackend` of the given size and return the
/// character grid as a `\n`-delimited string. Style and colour are
/// dropped — the snapshot file would otherwise track ANSI escape codes
/// that vary across ratatui patch releases without saying anything
/// useful about the rendered layout.
fn render_to_string<F>(width: u16, height: u16, app: &App, draw: F) -> String
where
    F: FnOnce(&mut ratatui::Frame<'_>, Rect, &App, &Skin),
{
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("TestBackend Terminal");
    let skin = Skin::default_dark();
    terminal
        .draw(|f| draw(f, f.area(), app, &skin))
        .expect("draw");
    let buffer = terminal.backend().buffer().clone();
    let area = *buffer.area();
    let mut out = String::with_capacity((area.width as usize + 1) * area.height as usize);
    for y in 0..area.height {
        for x in 0..area.width {
            // `buffer[(x, y)]` is a `Cell`; `.symbol()` returns the
            // grapheme cluster (default " " for an empty cell).
            out.push_str(buffer[(x, y)].symbol());
        }
        // Trim trailing spaces per line so the snapshot file is smaller
        // and operator diffs are easier to read.
        while out.ends_with(' ') {
            out.pop();
        }
        out.push('\n');
    }
    out
}

/// Build a synthetic `AggregatedMetrics` payload at a synthetic `tick`.
/// Three clusters, two backends each, a smattering of gauges and
/// counters that trip the threshold table without firing the alert
/// banner. Cumulative counters scale linearly with `tick` so two
/// ingestions at `tick=0` then `tick=1` (one second apart) make the
/// `RateCalculator` emit a stable delta matching the cumulative
/// scaling — the snapshot then shows realistic Mbps / req-per-s
/// values rather than a flat 0 from a first-observation `None`.
fn fixture_metrics_at(tick: u64) -> AggregatedMetrics {
    let tick = tick as i64;
    let mut proxying: BTreeMap<String, FilteredMetrics> = BTreeMap::new();
    proxying.insert(names::slab::USAGE_PERCENT.into(), gauge(45));
    proxying.insert(names::client::CONNECTIONS.into(), gauge(312));
    proxying.insert(names::http::ACTIVE_REQUESTS.into(), gauge(87));
    proxying.insert(names::h2::CONNECTION_ACTIVE_STREAMS.into(), gauge(24));
    proxying.insert(names::http::ALPN_H2.into(), count(1_000 + 100 * tick));
    proxying.insert(names::http::ALPN_HTTP11.into(), count(500 + 50 * tick));
    proxying.insert(names::h2::CONNECTION_WINDOW_BYTES.into(), gauge(65_535));
    proxying.insert(
        names::h2::CONNECTION_PENDING_WINDOW_UPDATES.into(),
        gauge(0),
    );
    proxying.insert(names::h2::FLOW_CONTROL_STALL.into(), count(2));
    proxying.insert(names::h2::FRAMES_TX_WINDOW_UPDATE.into(), count(42));
    proxying.insert(names::h2::FRAMES_TX_RST_STREAM.into(), count(0));
    proxying.insert(names::h2::FRAMES_TX_GOAWAY.into(), count(0));
    proxying.insert(names::h2::HEADERS_REJECTED_BUDGET_OVERRUN.into(), count(0));
    proxying.insert(
        names::event_loop::SERVICE_TIME.into(),
        percentiles(3, 8, 12),
    );

    let mut clusters: BTreeMap<String, ClusterMetrics> = BTreeMap::new();
    for (i, id) in ["api-prod", "static-cdn", "queue-worker"]
        .iter()
        .enumerate()
    {
        let mut cluster: BTreeMap<String, FilteredMetrics> = BTreeMap::new();
        let i64_i = i as i64;
        cluster.insert(
            names::backend::REQUESTS.into(),
            count((1_000 + i64_i * 500) * tick),
        );
        cluster.insert(names::http_status::S500.into(), count(2 + i64_i));
        cluster.insert(names::http_status::S503.into(), count(1));
        cluster.insert(
            names::backend::RESPONSE_TIME.into(),
            percentiles(20, 80, 180 + i as u64 * 20),
        );
        cluster.insert(names::cluster::TOTAL_BACKENDS.into(), gauge(2));
        cluster.insert(
            names::cluster::AVAILABLE_BACKENDS.into(),
            gauge(if i == 2 { 0 } else { 2 }),
        );
        let tick_u64 = tick as u64;
        let backends = vec![
            backend_metrics(
                format!("{id}-1"),
                125_000 * (i as u64 + 1) * tick_u64,
                30,
                110,
            ),
            backend_metrics(
                format!("{id}-2"),
                250_000 * (i as u64 + 1) * tick_u64,
                35,
                120,
            ),
        ];
        clusters.insert((*id).into(), ClusterMetrics { cluster, backends });
    }

    AggregatedMetrics {
        main: BTreeMap::new(),
        workers: BTreeMap::new(),
        clusters,
        proxying,
    }
}

fn fixture_listeners() -> ListenersList {
    ListenersList {
        http_listeners: BTreeMap::new(),
        https_listeners: BTreeMap::new(),
        tcp_listeners: BTreeMap::new(),
        udp_listeners: BTreeMap::new(),
    }
}

fn gauge(v: u64) -> FilteredMetrics {
    FilteredMetrics {
        inner: Some(filtered_metrics::Inner::Gauge(v)),
    }
}

fn count(v: i64) -> FilteredMetrics {
    FilteredMetrics {
        inner: Some(filtered_metrics::Inner::Count(v)),
    }
}

fn percentiles(p50: u64, p90: u64, p99: u64) -> FilteredMetrics {
    FilteredMetrics {
        inner: Some(filtered_metrics::Inner::Percentiles(Percentiles {
            samples: 1_000,
            p_50: p50,
            p_90: p90,
            p_99: p99,
            p_99_9: p99 * 2,
            p_99_99: p99 * 3,
            p_99_999: p99 * 4,
            p_100: p99 * 5,
            sum: 1_000 * p50,
        })),
    }
}

fn backend_metrics(id: String, bytes: u64, p50: u64, p99: u64) -> BackendMetrics {
    let mut metrics: BTreeMap<String, FilteredMetrics> = BTreeMap::new();
    // `BYTES_IN` / `BYTES_OUT` are the per-backend backend-socket
    // counters published by `record_backend_metrics!`; the BACKENDS pane
    // reads them as "bw down/up". `BACK_BYTES_IN` / `BACK_BYTES_OUT` are
    // emitted as no-label proxy counters and never land per-backend, so
    // the fixture must not pretend otherwise.
    metrics.insert(names::backend::BYTES_IN.into(), count(bytes as i64));
    metrics.insert(names::backend::BYTES_OUT.into(), count((bytes * 4) as i64));
    metrics.insert(names::backend::CONNECTIONS_PER_BACKEND.into(), gauge(12));
    metrics.insert(
        names::backend::RESPONSE_TIME.into(),
        percentiles(p50, p50 + 30, p99),
    );
    metrics.insert(names::backend::REQUESTS.into(), count(bytes as i64 / 4));
    BackendMetrics {
        backend_id: id,
        metrics,
    }
}

/// Fresh fixture App at OVERVIEW with two synthetic snapshots already
/// ingested, one second apart. The `RateCalculator` returns `None` on
/// the first observation, so a single ingestion would show a flat 0 in
/// every rate-derived column (cluster RPS, backend bandwidth) — the
/// double ingest exercises the rate path so the snapshot reflects real
/// per-second values.
fn fixture_app() -> App {
    let mut app = App::new();
    let t0 = Instant::now();
    app.ingest_snapshot(&Snapshot {
        metrics: fixture_metrics_at(0),
        received_at: t0,
    });
    app.ingest_snapshot(&Snapshot {
        metrics: fixture_metrics_at(1),
        received_at: t0 + Duration::from_secs(1),
    });
    app.ingest_listeners(ListenersSnapshot {
        list: fixture_listeners(),
    });
    app
}

// ── OVERVIEW pane ─────────────────────────────────────────────────────

#[test]
fn snapshot_overview_80x24() {
    let app = fixture_app();
    let out = render_to_string(80, 24, &app, |f, area, app, skin| {
        panes::overview::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

#[test]
fn snapshot_overview_120x40() {
    let app = fixture_app();
    let out = render_to_string(120, 40, &app, |f, area, app, skin| {
        panes::overview::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

/// `App` at OVERVIEW whose four sparkline rings are full of non-zero
/// samples: more ingests than the ring holds, so the first (zero, no
/// baseline) rate sample has rolled off and every column of a
/// time-window-wide sparkline has a sample to show.
fn full_ring_app() -> App {
    let mut app = App::new();
    let t0 = Instant::now();
    for tick in 0..(SPARKLINE_DEPTH as u64 + 5) {
        app.ingest_snapshot(&Snapshot {
            metrics: fixture_metrics_at(tick),
            received_at: t0 + Duration::from_secs(tick),
        });
    }
    app
}

/// The four sparkline areas of the OVERVIEW grid at `area`: the 2x2
/// cells, each minus its border and its two header lines.
fn overview_sparkline_areas(area: Rect) -> Vec<Rect> {
    let half = [Constraint::Percentage(50), Constraint::Percentage(50)];
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints(half)
        .split(area);
    let mut areas = Vec::new();
    for row in rows.iter() {
        for cell in Layout::default()
            .direction(Direction::Horizontal)
            .constraints(half)
            .split(*row)
            .iter()
        {
            let inner = Rect::new(
                cell.x + 1,
                cell.y + 1,
                cell.width.saturating_sub(2),
                cell.height.saturating_sub(2),
            );
            areas.push(Rect::new(
                inner.x,
                inner.y + 2,
                inner.width,
                inner.height.saturating_sub(2),
            ));
        }
    }
    areas
}

/// With a full ring the sparkline covers its whole cell: the first and
/// the last inner columns carry a bar, and so does every column between
/// (all four series are constant and non-zero, so any blank column is a
/// gap in the time axis, not a quiet sample).
fn assert_full_ring_fills_sparkline_width(width: u16, height: u16) {
    let app = full_ring_app();
    let out = render_to_string(width, height, &app, |f, area, app, skin| {
        panes::overview::render(f, area, app, skin)
    });
    let grid: Vec<Vec<char>> = out.lines().map(|l| l.chars().collect()).collect();
    let glyph = |x: u16, y: u16| {
        grid.get(y as usize)
            .and_then(|row| row.get(x as usize))
            .copied()
            .unwrap_or(' ')
    };
    let areas = overview_sparkline_areas(Rect::new(0, 0, width, height));
    assert_eq!(areas.len(), 4);
    for (i, spark) in areas.iter().enumerate() {
        assert!(
            spark.width > 0 && spark.height > 0,
            "sparkline {i}: {spark:?}"
        );
        let non_blank = |x: u16| (spark.top()..spark.bottom()).any(|y| glyph(x, y) != ' ');
        assert!(
            non_blank(spark.left()),
            "{width}x{height}, sparkline {i}: first inner column is blank\n{out}"
        );
        assert!(
            non_blank(spark.right() - 1),
            "{width}x{height}, sparkline {i}: last inner column is blank\n{out}"
        );
        let blank: Vec<u16> = (spark.left()..spark.right())
            .filter(|x| !non_blank(*x))
            .collect();
        assert!(
            blank.is_empty(),
            "{width}x{height}, sparkline {i}: blank columns {blank:?}\n{out}"
        );
    }
}

#[test]
fn overview_full_ring_fills_sparkline_width_120x40() {
    assert_full_ring_fills_sparkline_width(120, 40);
}

#[test]
fn overview_full_ring_fills_sparkline_width_200x60() {
    assert_full_ring_fills_sparkline_width(200, 60);
}

#[test]
fn overview_full_ring_fills_sparkline_width_240x60() {
    // 118 inner columns per cell: the size the bug was reported at
    // (a 60-sample ring reached only the right half of the cell).
    assert_full_ring_fills_sparkline_width(240, 60);
}

/// The time axis runs oldest to newest, left to right: a ring that only
/// rises draws bars that only grow from the left edge to the right one.
#[test]
fn overview_sparkline_runs_oldest_to_newest_left_to_right_120x40() {
    let mut app = App::new();
    for pct in 41..=100 {
        app.overview.saturation_pct.push(pct);
    }
    let out = render_to_string(120, 40, &app, |f, area, app, skin| {
        panes::overview::render(f, area, app, skin)
    });
    let grid: Vec<Vec<char>> = out.lines().map(|l| l.chars().collect()).collect();
    // SATURATION is the bottom-right cell; its scale is fixed at 100 %.
    let spark = overview_sparkline_areas(Rect::new(0, 0, 120, 40))[3];
    let bar_height = |x: u16| {
        (spark.top()..spark.bottom())
            .filter(|y| grid[*y as usize].get(x as usize).is_some_and(|c| *c != ' '))
            .count()
    };
    let heights: Vec<usize> = (spark.left()..spark.right()).map(bar_height).collect();
    assert!(
        heights.windows(2).all(|w| w[0] <= w[1]),
        "bars must not shrink towards the newest sample: {heights:?}\n{out}"
    );
    assert!(
        heights.first() < heights.last(),
        "oldest (41 %) is left of newest (100 %): {heights:?}\n{out}"
    );
    assert_eq!(heights.last().copied(), Some(spark.height as usize));
}

/// On a cell narrower than the ring, the last column shows the peak of the
/// newest samples sharing it, so the sparkline colour follows that bar and
/// not the raw newest sample: a ring ending `[.., 90, 10]` draws a 90 % bar
/// and must take the hot colour, not the cool one a lone 10 % would give.
#[test]
fn overview_sparkline_colour_follows_the_last_drawn_column_on_a_narrow_cell() {
    let mut app = App::new();
    for _ in 0..(SPARKLINE_DEPTH - 2) {
        app.overview.saturation_pct.push(50);
    }
    app.overview.saturation_pct.push(90);
    app.overview.saturation_pct.push(10);

    // 64 columns: SATURATION's cell is 32 wide, 30 inside its border, so
    // every column covers two samples and the last one covers 90 and 10.
    let (width, height) = (64u16, 20u16);
    let spark = overview_sparkline_areas(Rect::new(0, 0, width, height))[3];
    assert_eq!(spark.width, 30, "fixture must put two samples per column");

    let skin = Skin::default_dark();
    let mut terminal = Terminal::new(TestBackend::new(width, height)).expect("TestBackend");
    terminal
        .draw(|f| panes::overview::render(f, f.area(), &app, &skin))
        .expect("draw");
    let buffer = terminal.backend().buffer();
    let bottom_of_last_column = &buffer[(spark.right() - 1, spark.bottom() - 1)];
    assert_ne!(bottom_of_last_column.symbol(), " ", "the 90 % bar is drawn");
    assert_eq!(bottom_of_last_column.fg, skin.hot);
}

// ── CLUSTERS pane ─────────────────────────────────────────────────────

#[test]
fn snapshot_clusters_80x24() {
    let app = fixture_app();
    let out = render_to_string(80, 24, &app, |f, area, app, skin| {
        panes::clusters::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

#[test]
fn snapshot_clusters_empty_120x40() {
    // No `last_metrics` — the empty-state copy must render legibly so
    // operators see why the table is blank.
    let app = App::new();
    let out = render_to_string(120, 40, &app, |f, area, app, skin| {
        panes::clusters::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

// ── CERTS pane ────────────────────────────────────────────────────────

fn certs_app(rows: &[(Option<&str>, &str, &str)]) -> App {
    let mut app = App::new();
    app.ingest_certs(CertsSnapshot {
        rows: rows
            .iter()
            .map(|(address, domain, fingerprint)| CertRow {
                address: address.map(|address| address.parse().expect("an address")),
                domain: (*domain).to_owned(),
                fingerprint: fingerprint.repeat(32),
            })
            .collect(),
    });
    app
}

#[test]
fn snapshot_certs_80x24() {
    let app = certs_app(&[
        (Some("0.0.0.0:8443"), "example.com", "a1"),
        (Some("0.0.0.0:8443"), "www.example.com", "a1"),
        (Some("[::1]:8443"), "*.example.org", "b2"),
        (Some("[::1]:8443"), "example.com", "a1"),
        (Some("[::1]:8443"), "www.example.com", "a1"),
    ]);
    let out = render_to_string(80, 24, &app, |f, area, app, skin| {
        panes::certs::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

/// A main process of an older version does not say which listeners hold a
/// certificate. No address is better than one that looks real.
#[test]
fn a_certificate_without_an_address_shows_none() {
    let app = certs_app(&[(None, "example.com", "a1")]);
    let out = render_to_string(80, 24, &app, |f, area, app, skin| {
        panes::certs::render(f, area, app, skin)
    });
    let row = out
        .lines()
        .find(|line| line.contains("example.com"))
        .expect("the row of the certificate");
    assert!(row.starts_with("│- "), "{row}");
}

// ── BACKENDS pane ─────────────────────────────────────────────────────

#[test]
fn snapshot_backends_120x40() {
    let app = fixture_app();
    let out = render_to_string(120, 40, &app, |f, area, app, skin| {
        panes::backends::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

/// The name of a cluster has its colour of the palette, the same on both
/// panes, except on a row whose tint says something.
#[test]
fn a_cluster_name_has_its_colour_unless_the_row_is_critical() {
    let app = fixture_app();
    let skin = Skin::default_dark();
    let colour_of = |name: &str, on_clusters: bool| {
        let mut terminal = Terminal::new(TestBackend::new(120, 40)).expect("TestBackend");
        terminal
            .draw(|f| {
                if on_clusters {
                    panes::clusters::render(f, f.area(), &app, &skin)
                } else {
                    panes::backends::render(f, f.area(), &app, &skin)
                }
            })
            .expect("draw");
        let buffer = terminal.backend().buffer();
        let row = (0..40)
            .find(|y| {
                let line: String = (1..100).map(|x| buffer[(x, *y)].symbol()).collect();
                line.starts_with(name)
            })
            .expect("a row for the cluster");
        // The column after the name belongs to the row.
        (buffer[(1, row)].fg, buffer[(100, row)].fg)
    };
    for name in ["api-prod", "static-cdn"] {
        let colour = skin.category(name);
        assert_eq!(colour_of(name, true), (colour, skin.secondary), "{name}");
        assert_eq!(colour_of(name, false), (colour, skin.secondary), "{name}");
    }
    // Every backend of this one is down.
    assert_eq!(colour_of("queue-worker", true), (skin.hot, skin.hot));
}

/// A cluster and a backend that left the metrics are still in their tables,
/// marked `gone`, and the count of the title leaves them out.
#[test]
fn a_removed_cluster_and_its_backends_are_shown_as_gone() {
    let mut app = fixture_app();
    let received_at = app.last_snapshot_at.expect("two snapshots") + Duration::from_secs(1);
    let mut metrics = fixture_metrics_at(2);
    metrics.clusters.remove("static-cdn");
    app.ingest_snapshot(&Snapshot {
        metrics,
        received_at,
    });

    type Pane = fn(&mut ratatui::Frame<'_>, Rect, &App, &Skin);
    let panes: [(Pane, &str); 2] = [
        (panes::clusters::render, "2 clusters"),
        (panes::backends::render, "4 backends"),
    ];
    for (pane, count) in panes {
        let out = render_to_string(120, 40, &app, pane);
        assert!(out.contains(count), "{count}:\n{out}");
        for line in out.lines() {
            assert_eq!(
                line.contains("static-cdn"),
                line.contains("gone"),
                "{line}\n{out}"
            );
        }
        assert!(out.contains("static-cdn"), "{out}");
    }
}

// ── LISTENERS pane ────────────────────────────────────────────────────

#[test]
fn snapshot_listeners_empty_80x24() {
    let app = fixture_app(); // empty `ListenersList`, exercises empty-state copy
    let out = render_to_string(80, 24, &app, |f, area, app, skin| {
        panes::listeners::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

// ── H2 pane ───────────────────────────────────────────────────────────

#[test]
fn snapshot_h2_120x40() {
    let app = fixture_app();
    let out = render_to_string(120, 40, &app, |f, area, app, skin| {
        panes::h2::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

/// The streams table and the flow-control table are drawn whole, also on a small
/// terminal, where the flood mitigations keep their first row.
#[test]
fn the_h2_pane_cuts_no_row_of_its_first_two_tables() {
    let mut app = fixture_app();
    app.active_tab = ActiveTab::H2;
    for (width, height) in [(120, 40), (80, 24)] {
        let out = render_frame(width, height, &app);
        for label in [
            "active H2 streams",
            "active streams",
            "H2 connections accepted",
            "HTTP/1.1 accepted",
            "client.connections (gauge)",
            "connection.window_bytes",
            "pending_window_updates",
            "flow_control_stall",
            "frames.tx.window_update",
            "frames.tx.rst_stream",
            "frames.tx.goaway",
            "headers.rejected.budget_overrun",
            "rst_stream_pre_response_lifet",
        ] {
            assert!(
                out.contains(label),
                "{label} at {width}x{height}, got:\n{out}"
            );
        }
    }
}

// ── EVENTS pane (empty) ───────────────────────────────────────────────

#[test]
fn snapshot_events_empty_80x24() {
    let app = App::new();
    let out = render_to_string(80, 24, &app, |f, area, app, skin| {
        panes::events::render(f, area, app, skin)
    });
    insta::assert_snapshot!(out);
}

// ── Help overlay (full frame) ─────────────────────────────────────────

/// Render the whole `sozu top` frame (tabs, pane, F-key bar and, when
/// `help_visible`, the help overlay) rather than a single pane.
fn render_frame(width: u16, height: u16, app: &App) -> String {
    render_to_string(width, height, app, |f, _area, app, skin| {
        render::draw(f, app, skin)
    })
}

/// A string only the help overlay draws: the F-key bar already carries
/// "F1 Help" and "F10 Quit", so those cannot prove the overlay is up.
const HELP_TITLE: &str = "Key bindings";

#[test]
fn help_overlay_is_absent_by_default() {
    for (w, h) in [(80, 24), (120, 40)] {
        let app = fixture_app();
        let out = render_frame(w, h, &app);
        assert!(
            !out.contains(HELP_TITLE),
            "{w}x{h}: help overlay drawn while help_visible is false:\n{out}"
        );
    }
}

#[test]
fn help_overlay_lists_the_bindings_when_visible() {
    for (w, h) in [(80, 24), (120, 40)] {
        let mut app = fixture_app();
        app.help_visible = true;
        let out = render_frame(w, h, &app);
        // The last row of each section is a clipping probe: "Ctrl-C" ends
        // the key table and ":quit" the palette, so a popup cut short by
        // the frame fails here instead of passing silently.
        for needle in [
            HELP_TITLE, "F1", "F10", "Quit", "Esc", "Ctrl-C", ":help", ":quit",
        ] {
            assert!(
                out.contains(needle),
                "{w}x{h}: help overlay is missing {needle:?}:\n{out}"
            );
        }
    }
}

#[test]
fn help_overlay_leaves_the_function_key_bar_visible() {
    let mut app = fixture_app();
    app.help_visible = true;
    let out = render_frame(80, 24, &app);
    let last = out.lines().last().expect("at least one line");
    // Only what the 80-column bar really draws: it is truncated after
    // "F8", so "F10 Quit" never reaches this row (a separate, older issue).
    assert!(
        last.contains("F1") && last.contains("Help") && last.contains("Pause"),
        "the F-key bar must stay readable under the overlay: {last:?}\n{out}"
    );
}

#[test]
fn help_overlay_degrades_on_tiny_terminals() {
    // No panic and nothing drawn outside the buffer, down to a 1x1 frame.
    for (w, h) in [(20, 5), (40, 10), (10, 3), (3, 3), (1, 1)] {
        let mut app = fixture_app();
        app.help_visible = true;
        let _ = render_frame(w, h, &app);
    }
}

#[test]
fn snapshot_help_overlay_80x24() {
    let mut app = fixture_app();
    app.help_visible = true;
    insta::assert_snapshot!(render_frame(80, 24, &app));
}

// ── Status bar (last line of the full frame) ──────────────────────────

fn last_line(width: u16, app: &App) -> String {
    let out = render_frame(width, 24, app);
    out.lines().last().expect("at least one line").to_owned()
}

#[test]
fn the_status_bar_shows_what_the_operator_should_know() {
    let mut app = fixture_app();
    let quiet = last_line(80, &app);
    app.set_status("skin `x` not found; using default".to_owned());
    for width in [80, 120, 200] {
        let line = last_line(width, &app);
        assert!(line.contains("skin `x` not found; using default"), "{line}");
        assert!(line.contains("F1  Help"), "the keys keep the left: {line}");
    }
    app.dismiss_notice();
    assert_eq!(last_line(80, &app), quiet);
}

#[test]
fn an_unknown_palette_command_shows_at_80_columns_and_before_the_status() {
    let mut app = fixture_app();
    app.set_status("no lease".to_owned());
    app.open_palette();
    app.palette_input = tui_input::Input::new("nope".to_owned());
    app.apply_palette();
    let line = last_line(80, &app);
    assert!(line.contains("unknown command: :nope"), "{line}");
    assert!(!line.contains("no lease"), "{line}");
}

/// The message may quote a file or another process: it keeps to its line, to
/// the width of the terminal and to printable characters.
#[test]
fn a_message_that_does_not_fit_is_cut() {
    let mut app = fixture_app();
    app.set_status(format!("first\nsecond\u{1b}[31m {}", "宽".repeat(300)));
    for width in [0u16, 1, 2, 3, 4, 5, 20, 80, 81, 200] {
        let out = render_frame(width.max(1), 24, &app);
        let line = out.lines().last().expect("at least one line");
        assert!(!line.contains('\u{1b}'), "{line:?}");
        if width >= 20 {
            assert!(line.contains("first second"), "{line:?}");
            assert!(line.trim_end().ends_with('…'), "{line:?}");
        }
    }
}

/// The bar names the sort column of the pane on the screen, and none on a pane
/// that does not sort.
#[test]
fn the_status_bar_names_the_sort_column_of_the_active_pane() {
    let mut app = fixture_app();
    app.backend_sort = app.backend_sort.cycle();
    assert_ne!(app.backend_sort.label(), app.cluster_sort.label());
    for width in [80, 140] {
        for (tab, label) in [
            (ActiveTab::Clusters, Some(app.cluster_sort.label())),
            (ActiveTab::Backends, Some(app.backend_sort.label())),
            (ActiveTab::Overview, None),
            (ActiveTab::H2, None),
        ] {
            app.active_tab = tab;
            let line = last_line(width, &app);
            match label {
                Some(label) => assert!(
                    line.trim_end().ends_with(&format!("sort: {label}")),
                    "{tab:?} at {width}: {line}"
                ),
                None => assert!(!line.contains("sort: "), "{tab:?} at {width}: {line}"),
            }
        }
    }
}
