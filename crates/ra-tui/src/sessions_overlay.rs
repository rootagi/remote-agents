//! Multi-host /sessions (`Ctrl+S`) and /hosts switcher modal.

use crossterm::event::{KeyCode, KeyEvent};
use ra_proto::SessionSummary;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SessionsOverlayState {
    pub host_alias: String,
    pub active_session_id: Uuid,
    pub sessions: Vec<SessionSummary>,
    pub selected_idx: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionsOverlayAction {
    None,
    AttachReadOnly(Uuid),
    AttachTakeover(Uuid),
    Close,
}

impl SessionsOverlayState {
    pub fn new(host_alias: String, active_session_id: Uuid, sessions: Vec<SessionSummary>) -> Self {
        let selected_idx = sessions
            .iter()
            .position(|s| s.ra_session_id == active_session_id)
            .unwrap_or(0);
        Self {
            host_alias,
            active_session_id,
            sessions,
            selected_idx,
        }
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SessionsOverlayAction {
        match key.code {
            KeyCode::Esc | KeyCode::Char('q') => SessionsOverlayAction::Close,
            KeyCode::Up | KeyCode::Char('k') => {
                if !self.sessions.is_empty() {
                    self.selected_idx = if self.selected_idx == 0 {
                        self.sessions.len() - 1
                    } else {
                        self.selected_idx - 1
                    };
                }
                SessionsOverlayAction::None
            }
            KeyCode::Down | KeyCode::Char('j') => {
                if !self.sessions.is_empty() {
                    self.selected_idx = (self.selected_idx + 1) % self.sessions.len();
                }
                SessionsOverlayAction::None
            }
            KeyCode::Enter => {
                if let Some(s) = self.sessions.get(self.selected_idx) {
                    SessionsOverlayAction::AttachTakeover(s.ra_session_id)
                } else {
                    SessionsOverlayAction::Close
                }
            }
            KeyCode::Char('r') => {
                if let Some(s) = self.sessions.get(self.selected_idx) {
                    SessionsOverlayAction::AttachReadOnly(s.ra_session_id)
                } else {
                    SessionsOverlayAction::Close
                }
            }
            _ => SessionsOverlayAction::None,
        }
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let width = area.width.clamp(48, 92);
        let height = area.height.clamp(8, 18);
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let modal = Rect::new(x, y, width, height);
        Clear.render(modal, buf);

        let block = Block::default()
            .title(format!(" Sessions on {} ", self.host_alias))
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Cyan));
        let inner = block.inner(modal);
        block.render(modal, buf);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([Constraint::Min(3), Constraint::Length(1)])
            .split(inner);

        if self.sessions.is_empty() {
            Paragraph::new("No sessions found.").render(chunks[0], buf);
        } else {
            let max_rows = usize::from(chunks[0].height);
            let start = self.selected_idx.saturating_sub(max_rows.saturating_sub(1));
            let lines: Vec<Line<'static>> = self
                .sessions
                .iter()
                .enumerate()
                .skip(start)
                .take(max_rows)
                .map(|(i, s)| {
                    let marker = if i == self.selected_idx { "› " } else { "  " };
                    let active = if s.ra_session_id == self.active_session_id {
                        "* "
                    } else {
                        "  "
                    };
                    let id_short = &s.ra_session_id.to_string()[..8];
                    let style = if i == self.selected_idx {
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD)
                    } else {
                        Style::default()
                    };
                    Line::from(vec![
                        Span::styled(
                            format!(
                                "{marker}{active}{id_short} [{:?}] {} ",
                                s.status, s.agent_id
                            ),
                            style,
                        ),
                        Span::styled(
                            s.workspace_cwd.clone(),
                            Style::default().fg(Color::DarkGray),
                        ),
                    ])
                })
                .collect();
            Paragraph::new(lines).render(chunks[0], buf);
        }

        Paragraph::new(Span::styled(
            "↑/↓ select · Enter attach+takeover · r attach read-only · Esc close",
            Style::default().fg(Color::DarkGray),
        ))
        .render(chunks[1], buf);
    }
}
