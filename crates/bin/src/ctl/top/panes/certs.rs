//! CERTS pane: the TLS certificates of each HTTPS listener.
//!
//! Pulled from `QueryCertificatesFromTheState` on a 30 s ticker (cert
//! lifecycle is operator-paced; every transition also lands as a
//! `CERTIFICATE_ADDED` / `CERTIFICATE_REMOVED` / `CERTIFICATE_REPLACED`
//! event on the EVENTS pane). Each row is one name of one certificate on one
//! listener: the address, the name, and the end of the fingerprint, which the
//! operator can match against `sozu certificate list`.

use std::collections::BTreeSet;

use ratatui::Frame;
use ratatui::layout::{Constraint, Rect};
use ratatui::style::{Modifier, Style};
use ratatui::widgets::{Block, BorderType, Borders, Cell, Paragraph, Row, Table};

use super::super::app::App;
use super::super::theme::Skin;

pub fn render(f: &mut Frame<'_>, area: Rect, app: &App, skin: &Skin) {
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .title(format!(
            " CERTS · refresh 30 s · {} ",
            app.last_certs
                .as_ref()
                .map(|_| "live".to_owned())
                .unwrap_or_else(|| "no snapshot yet".into())
        ))
        .style(Style::default().fg(skin.muted));

    let certs = match app.last_certs.as_ref() {
        Some(c) => &c.rows,
        None => {
            let inner = block.inner(area);
            f.render_widget(block, area);
            f.render_widget(
                Paragraph::new(
                    "Polling QueryCertificatesFromTheState every 30 s. First snapshot \
                     lands shortly after `sozu top` starts; check the EVENTS pane (tab \
                     7) for CERTIFICATE_ADDED / REMOVED / REPLACED transitions in the \
                     meantime.",
                )
                .style(Style::default().fg(skin.secondary)),
                inner,
            );
            return;
        }
    };

    // Fingerprint suffix only: long hex digests bury the domain column on
    // narrow terminals and the operator can always match against `sozu
    // certificate list` for the full hash.
    let rows: Vec<Row<'_>> = certs
        .iter()
        .map(|row| {
            let cut = row.fingerprint.len().saturating_sub(12);
            let fp_suffix = match row.fingerprint.get(cut..) {
                Some(suffix) if cut > 0 => format!("…{suffix}"),
                _ => row.fingerprint.to_owned(),
            };
            Row::new(vec![
                Cell::from(
                    row.address
                        .map_or_else(|| "-".to_owned(), |address| address.to_string()),
                ),
                Cell::from(row.domain.to_owned()),
                Cell::from(fp_suffix),
            ])
            .style(Style::default().fg(skin.secondary))
        })
        .collect();
    let total_certs = certs
        .iter()
        .map(|row| &row.fingerprint)
        .collect::<BTreeSet<_>>()
        .len();

    if rows.is_empty() {
        let inner = block.inner(area);
        f.render_widget(block, area);
        f.render_widget(
            Paragraph::new("No certificates loaded.").style(Style::default().fg(skin.secondary)),
            inner,
        );
        return;
    }

    let header = Row::new(vec![
        Cell::from(format!("address · {total_certs} cert(s)")),
        Cell::from(format!("domain (SNI) · {} row(s)", certs.len())),
        Cell::from("fingerprint (suffix)"),
    ])
    .style(
        Style::default()
            .fg(skin.primary)
            .add_modifier(Modifier::BOLD),
    );
    let widths = [
        Constraint::Min(28),
        Constraint::Min(28),
        Constraint::Length(20),
    ];
    let table = Table::new(rows, widths).header(header).block(block);
    f.render_widget(table, area);
}
