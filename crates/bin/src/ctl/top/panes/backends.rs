//! BACKENDS pane — flat sortable table across every cluster's backends.
//!
//! Week-3 scope is a flat list; in-table cluster-scope filter (drill-down
//! from the CLUSTERS row) is week 4. The flat view already answers the
//! "which backend is on fire" question at a glance because the default
//! sort is bandwidth descending — the busiest backend lands at the top.

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table};

use super::super::app::{App, BackendSortKey, PulseKind};
use super::super::theme::Skin;
use super::sort_header;

pub fn render(f: &mut Frame<'_>, area: Rect, app: &App, skin: &Skin) {
    let rows = app.backend_rows();
    let count = rows.iter().filter(|row| !row.gone).count();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(format!(
            " BACKENDS · sort: {} {} · {} backend{} ",
            app.backend_sort.label(),
            app.backend_sort_direction().label(),
            count,
            if count == 1 { "" } else { "s" },
        ))
        .style(Style::default().fg(skin.muted));

    if rows.is_empty() {
        let inner = block.inner(area);
        f.render_widget(block, area);
        let body = Paragraph::new(
            "No per-backend metrics yet. Either no traffic has reached a backend, \
             or the worker is configured below `metrics.detail = backend`. The \
             SetMetricDetail lease auto-elevates when supported; check the EVENTS \
             pane (tab 7) for METRIC_DETAIL_CHANGED to confirm.",
        )
        .style(Style::default().fg(skin.secondary));
        f.render_widget(body, inner);
        return;
    }

    let direction = app.backend_sort_direction();
    let active = |key: BackendSortKey| app.backend_sort == key;
    let header = Row::new(vec![
        sort_header(
            "cluster",
            active(BackendSortKey::ClusterId),
            direction,
            skin,
        ),
        sort_header(
            "backend",
            active(BackendSortKey::BackendId),
            direction,
            skin,
        ),
        sort_header(
            "bw down/up Mbps",
            active(BackendSortKey::Bandwidth),
            direction,
            skin,
        ),
        sort_header("conn", active(BackendSortKey::Connections), direction, skin),
        sort_header("p50", active(BackendSortKey::LatencyP99), direction, skin),
        sort_header("p99", active(BackendSortKey::LatencyP99), direction, skin),
        sort_header("req", active(BackendSortKey::Requests), direction, skin),
    ])
    .style(
        Style::default()
            .fg(skin.primary)
            .add_modifier(Modifier::BOLD),
    );

    let body: Vec<Row<'_>> = rows
        .iter()
        .map(|row| {
            let critical = row.p99_ms as f64 >= app.thresholds.latency_p99_critical_ms;
            // Pulse takes precedence over the steady tint so transitions
            // catch the eye even on rows that are already red.
            let pulse = app.pulse.backend_pulse(&row.cluster_id, &row.backend_id);
            let row_style = match pulse {
                Some(PulseKind::WentDown) | Some(PulseKind::Disappeared) => skin.pulse_hot(),
                Some(PulseKind::Appeared) => skin.pulse_cool(),
                None if critical => skin.row_critical(),
                None => Style::default().fg(skin.secondary),
            };
            // The colour of the cluster on CLUSTERS, unless the row has a tint
            // of its own to show.
            let cluster_style = if pulse.is_none() && !critical {
                Style::default().fg(skin.category(&row.cluster_id))
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(row.cluster_id.clone()).style(cluster_style),
                Cell::from(row.backend_id.clone()),
                Cell::from(format!(
                    "{}/{}",
                    format_rate_bps(row.bw_in_bps),
                    format_rate_bps(row.bw_out_bps),
                )),
                Cell::from(if row.gone {
                    "gone".to_owned()
                } else {
                    format!("{}", row.connections)
                }),
                Cell::from(format!("{}", row.p50_ms)),
                Cell::from(format!("{}", row.p99_ms)),
                Cell::from(format!("{}", row.requests_total)),
            ])
            .style(row_style)
        })
        .collect();

    let widths = [
        Constraint::Min(18),
        Constraint::Min(20),
        Constraint::Length(16),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(8),
    ];
    let table = Table::new(body, widths).header(header).block(block);
    f.render_widget(table, area);
}

/// Render bytes/sec as a per-second bit rate scaled to the largest
/// unit the value crosses cleanly. Networking-convention base-1000 —
/// 1 Mbps = 1_000_000 bps — so the column matches what operators read
/// off nload / iftop / Grafana panels. Sub-millibit traffic collapses
/// to `0.00` rather than `0.001M` so the column stays compact.
fn format_rate_bps(bytes_per_sec: f64) -> String {
    let bps = bytes_per_sec.max(0.0) * 8.0;
    let gbps = bps / 1_000_000_000.0;
    let mbps = bps / 1_000_000.0;
    let kbps = bps / 1_000.0;
    if gbps >= 1.0 {
        format!("{gbps:.2}G")
    } else if mbps >= 0.1 {
        format!("{mbps:.2}")
    } else if kbps >= 1.0 {
        format!("{kbps:.1}K")
    } else if bps >= 1.0 {
        format!("{bps:.0}b")
    } else {
        "0.00".to_owned()
    }
}
