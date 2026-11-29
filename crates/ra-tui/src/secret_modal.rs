//! In-TUI Model B OS keyring status & masked secret entry modal (`/secret`, `/auth`).
//! Secrets entered here are delivered only to the local keyring callback and never sent to remote.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_proto::BrokerLlmApi;
use ratatui::buffer::Buffer;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, Paragraph, Widget, Wrap};

#[derive(Debug, Clone)]
pub struct SecretModalState {
    pub providers: Vec<(BrokerLlmApi, bool)>,
    pub selected_idx: usize,
    pub editing: bool,
    pub input_buf: String,
    pub status_msg: Option<String>,
}

impl SecretModalState {
    pub fn new(providers: Vec<(BrokerLlmApi, bool)>) -> Self {
        Self {
            providers,
            selected_idx: 0,
            editing: false,
            input_buf: String::new(),
            status_msg: None,
        }
    }

    pub fn selected_provider(&self) -> Option<BrokerLlmApi> {
        self.providers.get(self.selected_idx).map(|(p, _)| *p)
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> SecretModalAction {
        if self.editing {
            match key.code {
                KeyCode::Esc => {
                    self.editing = false;
                    self.input_buf.clear();
                    SecretModalAction::None
                }
                KeyCode::Enter => {
                    let val = std::mem::take(&mut self.input_buf);
                    self.editing = false;
                    if val.trim().is_empty() {
                        SecretModalAction::None
                    } else if let Some(api) = self.selected_provider() {
                        SecretModalAction::SaveSecret {
                            api,
                            secret: val.trim().to_string(),
                        }
                    } else {
                        SecretModalAction::None
                    }
                }
                KeyCode::Backspace => {
                    self.input_buf.pop();
                    SecretModalAction::None
                }
                KeyCode::Char(c) if !key.modifiers.contains(KeyModifiers::CONTROL) => {
                    self.input_buf.push(c);
                    SecretModalAction::None
                }
                _ => SecretModalAction::None,
            }
        } else {
            match key.code {
                KeyCode::Esc | KeyCode::Char('q') => SecretModalAction::Close,
                KeyCode::Up | KeyCode::Char('k') => {
                    if !self.providers.is_empty() {
                        self.selected_idx = if self.selected_idx == 0 {
                            self.providers.len() - 1
                        } else {
                            self.selected_idx - 1
                        };
                    }
                    SecretModalAction::None
                }
                KeyCode::Down | KeyCode::Char('j') => {
                    if !self.providers.is_empty() {
                        self.selected_idx = (self.selected_idx + 1) % self.providers.len();
                    }
                    SecretModalAction::None
                }
                KeyCode::Enter => {
                    self.editing = true;
                    self.input_buf.clear();
                    SecretModalAction::None
                }
                KeyCode::Char('d') => {
                    if let Some(api) = self.selected_provider() {
                        SecretModalAction::DeleteSecret(api)
                    } else {
                        SecretModalAction::None
                    }
                }
                _ => SecretModalAction::None,
            }
        }
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        let width = area.width.clamp(40, 72);
        let height = area.height.clamp(8, 14);
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let modal = Rect::new(x, y, width, height);
        Clear.render(modal, buf);

        let block = Block::default()
            .title(" Model B Keyring (Local OS Vault Only) ")
            .borders(Borders::ALL)
            .border_style(Style::default().fg(Color::Magenta));
        let inner = block.inner(modal);
        block.render(modal, buf);

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Min(3),
                Constraint::Length(3),
                Constraint::Length(1),
            ])
            .split(inner);

        let rows: Vec<Line<'static>> = self
            .providers
            .iter()
            .enumerate()
            .map(|(i, (api, configured))| {
                let marker = if i == self.selected_idx { "› " } else { "  " };
                let badge = if *configured { "[stored]" } else { "[unset]" };
                let style = if i == self.selected_idx {
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default()
                };
                Line::from(vec![
                    Span::styled(format!("{marker}{:<12} ", api.api_key_env()), style),
                    Span::styled(
                        badge,
                        Style::default().fg(if *configured {
                            Color::Green
                        } else {
                            Color::DarkGray
                        }),
                    ),
                ])
            })
            .collect();
        Paragraph::new(rows).render(chunks[0], buf);

        let input_line = if self.editing {
            let masked = "•".repeat(self.input_buf.chars().count());
            format!("New secret: {masked}_")
        } else if let Some(msg) = &self.status_msg {
            msg.clone()
        } else {
            "Keys stay in your local OS keyring; never sent to remote.".to_string()
        };
        Paragraph::new(input_line)
            .wrap(Wrap { trim: false })
            .block(Block::default().borders(Borders::TOP))
            .render(chunks[1], buf);

        let hint = if self.editing {
            "Enter save · Esc cancel"
        } else {
            "↑/↓ select · Enter set key · d delete · Esc close"
        };
        Paragraph::new(Span::styled(hint, Style::default().fg(Color::DarkGray)))
            .render(chunks[2], buf);
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SecretModalAction {
    None,
    SaveSecret { api: BrokerLlmApi, secret: String },
    DeleteSecret(BrokerLlmApi),
    Close,
}
