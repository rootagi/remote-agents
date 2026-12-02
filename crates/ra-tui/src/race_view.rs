//! Fullscreen owned-screen Race Arena scoreboard, syntax-highlighted diff previewer,
//! and winner selector built on the exact same `ra-tui::tui::Tui` engine and visual
//! language as `RemoteSessionWidget`.

use anyhow::Result;
use crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseEvent, MouseEventKind};
use futures::StreamExt;
use ra_proto::{RemoteGitDiffSummary, RemoteGitFileDiff};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget, Wrap};

use crate::git_diff_view::render_remote_git_diff_lines;
use crate::style::{accent_color, secondary_text_style};
use crate::tui::{self, TuiEvent};

/// High-level race metadata displayed in the rounded header card.
#[derive(Debug, Clone)]
pub struct RaceArenaSummary {
    pub host: String,
    pub workspace: String,
    pub prompt: String,
    pub verify_command: Option<String>,
}

/// Contestant entry rendered in the Race Arena scoreboard and diff preview pane.
#[derive(Debug, Clone)]
pub struct RaceContestantView {
    pub agent_id: String,
    pub branch: Option<String>,
    pub verify_passed: Option<bool>,
    pub verify_exit_code: Option<i32>,
    pub verify_output: Option<String>,
    pub changed_files: u32,
    pub added: u32,
    pub removed: u32,
    pub diff_summary: Option<RemoteGitDiffSummary>,
    pub unified_diff: String,
    pub duration_ms: u64,
    pub error: Option<String>,
}

/// Action returned by `RaceArenaState::handle_key`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RacePickerAction {
    Continue,
    ApplyWinner(usize),
    Cancel,
}

/// Pure, deterministic, backend-agnostic Race Arena UI state (testable with `TestBackend`).
pub struct RaceArenaState {
    summary: RaceArenaSummary,
    contestants: Vec<RaceContestantView>,
    selected_idx: usize,
    diff_scroll: u16,
}

impl RaceArenaState {
    #[must_use]
    pub fn new(summary: RaceArenaSummary, contestants: Vec<RaceContestantView>) -> Self {
        Self {
            summary,
            contestants,
            selected_idx: 0,
            diff_scroll: 0,
        }
    }

    #[must_use]
    pub fn selected_idx(&self) -> usize {
        self.selected_idx
    }

    #[must_use]
    pub fn diff_scroll(&self) -> u16 {
        self.diff_scroll
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> RacePickerAction {
        if key.kind == KeyEventKind::Release {
            return RacePickerAction::Continue;
        }
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _)
            | (KeyCode::Char('q'), KeyModifiers::NONE)
            | (KeyCode::Char('c'), KeyModifiers::CONTROL) => RacePickerAction::Cancel,
            (KeyCode::Enter, KeyModifiers::NONE) => {
                if self.contestants.is_empty() {
                    RacePickerAction::Cancel
                } else {
                    RacePickerAction::ApplyWinner(self.selected_idx)
                }
            }
            (KeyCode::Up, _) => {
                if self.selected_idx > 0 {
                    self.selected_idx -= 1;
                    self.diff_scroll = 0;
                }
                RacePickerAction::Continue
            }
            (KeyCode::Down, _) => {
                if self.selected_idx + 1 < self.contestants.len() {
                    self.selected_idx += 1;
                    self.diff_scroll = 0;
                }
                RacePickerAction::Continue
            }
            (KeyCode::Char(c), KeyModifiers::NONE) if c.is_ascii_digit() && c != '0' => {
                let idx = (c as u8 - b'1') as usize;
                if idx < self.contestants.len() {
                    self.selected_idx = idx;
                    self.diff_scroll = 0;
                }
                RacePickerAction::Continue
            }
            (KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.diff_scroll = self.diff_scroll.saturating_add(1);
                RacePickerAction::Continue
            }
            (KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.diff_scroll = self.diff_scroll.saturating_sub(1);
                RacePickerAction::Continue
            }
            (KeyCode::PageDown, _) | (KeyCode::Char('d'), KeyModifiers::CONTROL) => {
                self.diff_scroll = self.diff_scroll.saturating_add(12);
                RacePickerAction::Continue
            }
            (KeyCode::PageUp, _) | (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                self.diff_scroll = self.diff_scroll.saturating_sub(12);
                RacePickerAction::Continue
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) | (KeyCode::Home, _) => {
                self.diff_scroll = 0;
                RacePickerAction::Continue
            }
            _ => RacePickerAction::Continue,
        }
    }

    pub fn handle_mouse(&mut self, mouse: MouseEvent) {
        match mouse.kind {
            MouseEventKind::ScrollDown => {
                self.diff_scroll = self.diff_scroll.saturating_add(3);
            }
            MouseEventKind::ScrollUp => {
                self.diff_scroll = self.diff_scroll.saturating_sub(3);
            }
            _ => {}
        }
    }

    pub fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let border = secondary_text_style();
        let label_style = secondary_text_style();
        let value_style = Style::default().fg(Color::White);
        let accent = accent_color();

        let statusline_h = u16::from(area.height >= 1);
        let content_bottom = area.bottom().saturating_sub(statusline_h);
        let mut y = area.y;

        // 1. Rounded header card matching `build_session_welcome_cell`
        let mut header_lines = vec![
            Line::from(vec![
                Span::styled("╭─ ", border),
                Span::styled(
                    format!("remote-agents v{}", env!("CARGO_PKG_VERSION")),
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    " · Race Arena",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
            ]),
            Line::from(vec![
                Span::styled("│ ", border),
                Span::styled("host:      ", label_style),
                Span::styled(self.summary.host.clone(), Style::default().fg(Color::Cyan)),
                Span::styled(" · ", border),
                Span::styled(self.summary.workspace.clone(), value_style),
            ]),
            Line::from(vec![
                Span::styled("│ ", border),
                Span::styled("prompt:    ", label_style),
                Span::styled(
                    truncate_single_line(
                        &self.summary.prompt,
                        usize::from(area.width).saturating_sub(16),
                    ),
                    value_style,
                ),
            ]),
        ];
        if let Some(verify) = &self.summary.verify_command {
            header_lines.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled("verify:    ", label_style),
                Span::styled(verify.clone(), Style::default().fg(Color::Yellow)),
            ]));
        }
        header_lines.push(Line::from(vec![
            Span::styled("╰─ ", border),
            Span::styled(
                format!(
                    "{} contestant(s) ranked by verify status & speed",
                    self.contestants.len()
                ),
                border,
            ),
        ]));

        let header_h = (header_lines.len() as u16).min(content_bottom.saturating_sub(y));
        if header_h > 0 {
            Paragraph::new(header_lines).render(Rect::new(area.x, y, area.width, header_h), buf);
            y = y.saturating_add(header_h);
        }

        // Blank separator line
        if y < content_bottom {
            y = y.saturating_add(1);
        }

        // 2. Ranked contestant scoreboard table
        let mut table_lines = vec![Line::from(Span::styled(
            format!(
                "  {:<3} {:<16} {:<8} {:<20} {:<9} Status",
                "#", "Agent", "Verify", "Diff", "Time"
            ),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ))];

        for (idx, c) in self.contestants.iter().enumerate() {
            let selected = idx == self.selected_idx;
            let prefix = if selected { "▸ " } else { "  " };
            let row_bg = if selected {
                Style::default().bg(Color::DarkGray)
            } else {
                Style::default()
            };

            let (verify_lbl, verify_fg) = match c.verify_passed {
                Some(true) => ("PASS    ", Color::Green),
                Some(false) => ("FAIL    ", Color::Red),
                None => ("N/A     ", Color::DarkGray),
            };
            let diff_col = format!("+{} -{} ({}f)", c.added, c.removed, c.changed_files);
            let time_col = format!("{:.1}s", c.duration_ms as f64 / 1000.0);
            let (status_col, status_fg) = match &c.error {
                Some(err) => (format!("ERR: {err}"), Color::Red),
                None => (
                    c.branch.as_deref().unwrap_or("ready").to_string(),
                    Color::Gray,
                ),
            };

            table_lines.push(Line::from(vec![
                Span::styled(
                    format!("{prefix}{:<3} ", idx + 1),
                    row_bg
                        .fg(if selected { accent } else { Color::DarkGray })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(
                    format!("{:<16} ", c.agent_id),
                    row_bg
                        .fg(if selected { Color::White } else { Color::Gray })
                        .add_modifier(if selected {
                            Modifier::BOLD
                        } else {
                            Modifier::empty()
                        }),
                ),
                Span::styled(
                    verify_lbl.to_string(),
                    row_bg.fg(verify_fg).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" ", row_bg),
                Span::styled(format!("{diff_col:<20} "), row_bg.fg(Color::White)),
                Span::styled(format!("{time_col:<9} "), row_bg.fg(Color::DarkGray)),
                Span::styled(status_col, row_bg.fg(status_fg)),
            ]));
        }

        let max_table_h = content_bottom.saturating_sub(y).min(10);
        let table_h = (table_lines.len() as u16).min(max_table_h);
        if table_h > 0 {
            Paragraph::new(table_lines).render(Rect::new(area.x, y, area.width, table_h), buf);
            y = y.saturating_add(table_h);
        }

        // 3. Diff & verify preview pane for the selected contestant
        if y < content_bottom {
            let title = if let Some(c) = self.contestants.get(self.selected_idx) {
                format!(
                    "─── Preview #{} ({}) ───",
                    self.selected_idx + 1,
                    c.agent_id
                )
            } else {
                "─── Preview ───".to_string()
            };
            let fill_len = usize::from(area.width).saturating_sub(title.chars().count());
            let divider = format!("{title}{}", "─".repeat(fill_len));
            Line::from(Span::styled(divider, border))
                .render(Rect::new(area.x, y, area.width, 1), buf);
            y = y.saturating_add(1);
        }

        let preview_h = content_bottom.saturating_sub(y);
        if preview_h > 0 {
            let preview_lines = self.build_preview_lines(usize::from(area.width).max(20));
            Paragraph::new(preview_lines)
                .wrap(Wrap { trim: false })
                .scroll((self.diff_scroll, 0))
                .render(Rect::new(area.x, y, area.width, preview_h), buf);
        }

        // 4. Bottom statusline (matches `RemoteTelemetry::statusline_line` palette)
        if statusline_h > 0 {
            let status_y = area.bottom().saturating_sub(1);
            let status_line = Line::from(vec![
                Span::styled(
                    " [Race Arena]",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" · ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "↑↓ / 1-9",
                    Style::default().fg(accent).add_modifier(Modifier::BOLD),
                ),
                Span::styled(" select · ", Style::default().fg(Color::DarkGray)),
                Span::styled("j/k PgUp/PgDn", Style::default().fg(Color::White)),
                Span::styled(" scroll diff · ", Style::default().fg(Color::DarkGray)),
                Span::styled(
                    "Enter",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
                Span::styled(" apply winner · ", Style::default().fg(Color::DarkGray)),
                Span::styled("Esc/q", Style::default().fg(Color::Yellow)),
                Span::styled(
                    " exit without applying",
                    Style::default().fg(Color::DarkGray),
                ),
            ]);
            status_line.render(Rect::new(area.x, status_y, area.width, 1), buf);
        }
    }

    fn build_preview_lines(&self, width: usize) -> Vec<Line<'static>> {
        let Some(c) = self.contestants.get(self.selected_idx) else {
            return vec![Line::from(Span::styled(
                "No contestants available.",
                secondary_text_style(),
            ))];
        };

        let mut lines = Vec::new();
        if let Some(err) = &c.error {
            lines.push(Line::from(vec![
                Span::styled(
                    "Error: ",
                    Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
                ),
                Span::styled(err.clone(), Style::default().fg(Color::Red)),
            ]));
            lines.push(Line::from(""));
        }

        if let Some(summary) = &c.diff_summary {
            lines.extend(render_remote_git_diff_lines(
                summary,
                &self.summary.workspace,
                width,
            ));
        } else if !c.unified_diff.trim().is_empty() {
            let fallback = RemoteGitDiffSummary {
                branch: c.branch.clone(),
                changed_files: c.changed_files.max(1),
                added: c.added,
                removed: c.removed,
                files: vec![RemoteGitFileDiff {
                    path: c.branch.clone().unwrap_or_else(|| c.agent_id.clone()),
                    status: "M".to_string(),
                    added: c.added,
                    removed: c.removed,
                    unified_diff: c.unified_diff.clone(),
                }],
            };
            lines.extend(render_remote_git_diff_lines(
                &fallback,
                &self.summary.workspace,
                width,
            ));
        } else {
            lines.push(Line::from(Span::styled(
                "No workspace diff produced by this contestant.",
                secondary_text_style(),
            )));
        }

        if let Some(verify_out) = &c.verify_output
            && !verify_out.trim().is_empty()
        {
            lines.push(Line::from(""));
            let badge_color = if c.verify_passed == Some(true) {
                Color::Green
            } else {
                Color::Red
            };
            lines.push(Line::from(Span::styled(
                format!(" Verify Output (exit {:?}) ", c.verify_exit_code),
                Style::default()
                    .fg(badge_color)
                    .add_modifier(Modifier::BOLD),
            )));
            for out_line in verify_out.lines().take(200) {
                lines.push(Line::from(Span::styled(
                    format!("  {out_line}"),
                    Style::default().fg(Color::Gray),
                )));
            }
        }

        lines
    }
}

fn truncate_single_line(text: &str, max_chars: usize) -> String {
    let single = text.replace(['\r', '\n'], " ");
    let trimmed = single.trim();
    if max_chars < 4 {
        return trimmed.chars().take(max_chars).collect();
    }
    let count = trimmed.chars().count();
    if count <= max_chars {
        trimmed.to_string()
    } else {
        let mut out: String = trimmed.chars().take(max_chars - 1).collect();
        out.push('…');
        out
    }
}

/// Launch the fullscreen owned-screen `ra-tui` Race Arena scoreboard & diff picker.
/// Returns `Ok(Some(idx))` when the user presses `Enter` to apply a winning contestant,
/// or `Ok(None)` when exiting without applying (`Esc` / `q` / `Ctrl+C`).
pub async fn run_race_picker_tui(
    summary: RaceArenaSummary,
    contestants: Vec<RaceContestantView>,
    inline_mode: bool,
) -> Result<Option<usize>> {
    let initialized = tui::init()?;
    let mut tui = tui::Tui::new(
        initialized.terminal,
        initialized.enhanced_keys_supported,
        initialized.stderr_guard,
    );

    if !inline_mode {
        tui.set_owned_screen(true)?;
    }

    let mut state = RaceArenaState::new(summary, contestants);
    let result = run_race_loop(&mut tui, &mut state).await;

    let _ = tui.leave_alt_screen();
    let _ = tui::restore_after_exit();
    result
}

async fn run_race_loop(tui: &mut tui::Tui, state: &mut RaceArenaState) -> Result<Option<usize>> {
    let mut events = tui.event_stream();
    draw_race_frame(tui, state)?;

    while let Some(ev) = events.next().await {
        match ev {
            TuiEvent::Key(key) => match state.handle_key(key) {
                RacePickerAction::Continue => {}
                RacePickerAction::ApplyWinner(idx) => return Ok(Some(idx)),
                RacePickerAction::Cancel => return Ok(None),
            },
            TuiEvent::Mouse(mouse) => state.handle_mouse(mouse),
            TuiEvent::Resize(_) | TuiEvent::Draw | TuiEvent::Resume => {}
            TuiEvent::FocusGained | TuiEvent::FocusLost | TuiEvent::Paste(_) => {}
        }
        draw_race_frame(tui, state)?;
    }

    Ok(None)
}

fn draw_race_frame(tui: &mut tui::Tui, state: &RaceArenaState) -> Result<()> {
    let term_size = tui.terminal.last_known_screen_size;
    let height = term_size.height.max(12);
    tui.draw(height, |frame| {
        let area = frame.area();
        state.render(area, frame.buffer_mut());
    })?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ratatui::Terminal;
    use ratatui::backend::TestBackend;

    fn sample_state() -> RaceArenaState {
        let summary = RaceArenaSummary {
            host: "gpu-box".into(),
            workspace: "/srv/app".into(),
            prompt: "Add healthcheck endpoint".into(),
            verify_command: Some("cargo test".into()),
        };
        let diff_summary = RemoteGitDiffSummary {
            branch: Some("ra/race-1-claude".into()),
            changed_files: 1,
            added: 4,
            removed: 1,
            files: vec![RemoteGitFileDiff {
                path: "src/main.rs".into(),
                status: "M".into(),
                added: 4,
                removed: 1,
                unified_diff: "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,2 +1,5 @@
 fn main() {
-    println!(\"old\");
+    println!(\"health ok\");
 }
"
                .into(),
            }],
        };
        let contestants = vec![
            RaceContestantView {
                agent_id: "claude".into(),
                branch: Some("ra/race-1-claude".into()),
                verify_passed: Some(true),
                verify_exit_code: Some(0),
                verify_output: Some("test result: ok. 12 passed".into()),
                changed_files: 1,
                added: 4,
                removed: 1,
                diff_summary: Some(diff_summary),
                unified_diff: String::new(),
                duration_ms: 1400,
                error: None,
            },
            RaceContestantView {
                agent_id: "codex".into(),
                branch: Some("ra/race-2-codex".into()),
                verify_passed: Some(false),
                verify_exit_code: Some(1),
                verify_output: Some("1 test failed".into()),
                changed_files: 2,
                added: 10,
                removed: 3,
                diff_summary: None,
                unified_diff: String::new(),
                duration_ms: 2100,
                error: None,
            },
        ];
        RaceArenaState::new(summary, contestants)
    }

    fn render_buf(state: &RaceArenaState, width: u16, height: u16) -> String {
        let backend = TestBackend::new(width, height);
        let mut terminal = Terminal::new(backend).unwrap();
        terminal
            .draw(|f| state.render(f.area(), f.buffer_mut()))
            .unwrap();
        let buf = terminal.backend().buffer();
        let mut out = String::new();
        for y in 0..buf.area.height {
            let mut row = String::new();
            for x in 0..buf.area.width {
                row.push_str(buf[(x, y)].symbol());
            }
            out.push_str(row.trim_end());
            out.push('\n');
        }
        out
    }

    #[test]
    fn race_arena_renders_header_scoreboard_diff_and_handles_navigation() {
        let mut state = sample_state();
        let rendered = render_buf(&state, 100, 28);
        assert!(rendered.contains("Race Arena"));
        assert!(rendered.contains("gpu-box"));
        assert!(rendered.contains("claude"));
        assert!(rendered.contains("PASS"));
        assert!(rendered.contains("codex"));
        assert!(rendered.contains("FAIL"));
        assert!(rendered.contains("src/main.rs"));
        assert!(rendered.contains("apply winner"));

        // Down moves selection to contestant #2 (codex)
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
            RacePickerAction::Continue
        );
        assert_eq!(state.selected_idx(), 1);

        // j/k scrolls diff preview
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
            RacePickerAction::Continue
        );
        assert_eq!(state.diff_scroll(), 1);
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE)),
            RacePickerAction::Continue
        );
        assert_eq!(state.diff_scroll(), 0);

        // Enter applies selected winner
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
            RacePickerAction::ApplyWinner(1)
        );

        // Up moves back to #1 and Esc cancels cleanly
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
            RacePickerAction::Continue
        );
        assert_eq!(state.selected_idx(), 0);
        assert_eq!(
            state.handle_key(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)),
            RacePickerAction::Cancel
        );
    }
}
