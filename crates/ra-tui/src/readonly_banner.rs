//! Read-only observer banner and takeover guard for multi-client sessions.

use ra_proto::AttachmentRole;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

#[derive(Debug, Clone)]
pub struct ReadOnlyGuard {
    pub role: AttachmentRole,
    pub controller_id: Option<String>,
    pub takeover_toast: Option<String>,
}

impl Default for ReadOnlyGuard {
    fn default() -> Self {
        Self {
            role: AttachmentRole::Controller,
            controller_id: None,
            takeover_toast: None,
        }
    }
}

impl ReadOnlyGuard {
    pub fn is_read_only(&self) -> bool {
        self.role == AttachmentRole::Observer
    }

    pub fn banner_line(&self) -> Option<Line<'static>> {
        if !self.is_read_only() {
            return self.takeover_toast.as_ref().map(|msg| {
                Line::from(vec![
                    Span::styled(
                        " [notice] ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(msg.clone()),
                ])
            });
        }
        let owner = self.controller_id.as_deref().unwrap_or("another client");
        Some(Line::from(vec![
            Span::styled(
                " Read-Only Mode ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(
                format!(" — watching {owner} | Press Ctrl+K or /takeover to assume control"),
                Style::default().fg(Color::Yellow),
            ),
        ]))
    }

    pub fn render_banner(&self, area: Rect, buf: &mut Buffer) {
        if area.height == 0 || area.width == 0 {
            return;
        }
        if let Some(line) = self.banner_line() {
            Paragraph::new(line).render(area, buf);
        }
    }
}
