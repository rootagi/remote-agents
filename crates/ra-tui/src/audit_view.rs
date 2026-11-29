//! Remote `audit.jsonl` viewer lines for `/audit`.

use ra_proto::AuditEntry;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};

pub fn render_audit_entries(entries: &[AuditEntry]) -> Vec<Line<'static>> {
    let mut lines = vec![
        Line::from(vec![Span::styled(
            format!(" Remote Audit Trail ({} entries) ", entries.len()),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        )]),
        Line::from(""),
    ];

    if entries.is_empty() {
        lines.push(Line::from(Span::styled(
            "No audit records found for this session.",
            Style::default().fg(Color::DarkGray),
        )));
        return lines;
    }

    for entry in entries.iter().rev() {
        let action = format!("{:?}", entry.action);
        let sid = entry
            .session_id
            .map(|id| id.to_string()[..8].to_string())
            .unwrap_or_else(|| "-".into());
        let client_short = if entry.client_id.len() > 8 {
            &entry.client_id[..8]
        } else {
            &entry.client_id
        };
        lines.push(Line::from(vec![
            Span::styled(
                format!("[{}] ", entry.timestamp_ms),
                Style::default().fg(Color::DarkGray),
            ),
            Span::styled(
                format!("{action:<18} "),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!("sid:{sid} uid:{} cli:{client_short} ", entry.actor_uid),
                Style::default().fg(Color::Cyan),
            ),
            Span::raw(entry.detail.clone()),
        ]));
    }
    lines
}
