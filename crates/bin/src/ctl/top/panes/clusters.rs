//! CLUSTERS pane — sortable table of clusters with one row per cluster_id.
//! Default sort: 5xx error rate descending, then RPS — operators want the
//! unhealthy clusters at the top so the eye lands on them first.
//!
//! A cluster that appears is tinted, and one that disappears keeps its row,
//! marked `gone`, for as long: see [`crate::ctl::top::app::PulseTracker`].

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Row, Table};

use super::super::app::{App, ClusterSortKey, PulseKind};
use super::super::theme::Skin;
use super::sort_header;

pub fn render(f: &mut Frame<'_>, area: Rect, app: &App, skin: &Skin) {
    let rows = app.cluster_rows();
    let count = rows.iter().filter(|row| !row.gone).count();
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(format!(
            " CLUSTERS · sort: {} {} · {} cluster{} ",
            app.cluster_sort.label(),
            app.cluster_sort_direction().label(),
            count,
            if count == 1 { "" } else { "s" },
        ))
        .style(Style::default().fg(skin.muted));

    if rows.is_empty() {
        let inner = block.inner(area);
        f.render_widget(block, area);
        let body = ratatui::widgets::Paragraph::new(
            "No cluster metrics yet. The first poll lands within --refresh-ms; \
             if the screen stays empty, ensure the worker has \
             `metrics.detail = backend` (or auto-elevation via the \
             SetMetricDetail lease has acknowledged).",
        )
        .style(Style::default().fg(skin.secondary));
        f.render_widget(body, inner);
        return;
    }

    let direction = app.cluster_sort_direction();
    let active = |key: ClusterSortKey| app.cluster_sort == key;
    let header = Row::new(vec![
        sort_header(
            "cluster_id",
            active(ClusterSortKey::ClusterId),
            direction,
            skin,
        ),
        sort_header("rps", active(ClusterSortKey::Rps), direction, skin),
        sort_header("err %", active(ClusterSortKey::ErrorRate), direction, skin),
        sort_header("p50", active(ClusterSortKey::LatencyP99), direction, skin),
        sort_header("p99", active(ClusterSortKey::LatencyP99), direction, skin),
        sort_header(
            "backends",
            active(ClusterSortKey::BackendsAvailable),
            direction,
            skin,
        ),
    ])
    .style(
        Style::default()
            .fg(skin.primary)
            .add_modifier(Modifier::BOLD),
    );

    let body: Vec<Row<'_>> = rows
        .iter()
        .map(|row| {
            let row_critical = row.error_rate_pct >= app.thresholds.error_ratio_critical_pct
                || row.p99_ms as f64 >= app.thresholds.latency_p99_critical_ms
                || (row.backends_total > 0 && row.backends_available == 0);
            // Pulse takes precedence over the steady "critical" tint so a
            // transition catches the eye even on a row that's already red.
            let pulse = app.pulse.cluster_pulse(&row.cluster_id);
            let row_style = match pulse {
                Some(PulseKind::Disappeared) | Some(PulseKind::WentDown) => skin.pulse_hot(),
                Some(PulseKind::Appeared) => skin.pulse_cool(),
                None if row_critical => skin.row_critical(),
                None => Style::default().fg(skin.secondary),
            };
            // A name keeps its colour from tick to tick, unless the row has a
            // tint of its own to show.
            let name_style = if pulse.is_none() && !row_critical {
                Style::default().fg(skin.category(&row.cluster_id))
            } else {
                Style::default()
            };
            Row::new(vec![
                Cell::from(row.cluster_id.clone()).style(name_style),
                Cell::from(format!("{} req/s", format_rate_count(row.rps))),
                Cell::from(format!("{:.2}", row.error_rate_pct)),
                Cell::from(format!("{}", row.p50_ms)),
                Cell::from(format!("{}", row.p99_ms)),
                Cell::from(if row.gone {
                    "gone".to_owned()
                } else {
                    format!("{}/{}", row.backends_available, row.backends_total)
                }),
            ])
            .style(row_style)
        })
        .collect();

    let widths = [
        Constraint::Min(20),
        Constraint::Length(14),
        Constraint::Length(8),
        Constraint::Length(6),
        Constraint::Length(6),
        Constraint::Length(10),
    ];
    let table = Table::new(body, widths).header(header).block(block);
    f.render_widget(table, area);
}

/// Compact representation of a per-second request rate. Auto-scales
/// to K / M / G base-1000 so a high-traffic cluster's "1.2M req/s"
/// stays in a single cell width.
fn format_rate_count(rate: u64) -> String {
    let n = rate as f64;
    if n >= 1_000_000_000.0 {
        format!("{:.2}G", n / 1_000_000_000.0)
    } else if n >= 1_000_000.0 {
        format!("{:.2}M", n / 1_000_000.0)
    } else if n >= 1_000.0 {
        format!("{:.1}K", n / 1_000.0)
    } else {
        format!("{rate}")
    }
}
