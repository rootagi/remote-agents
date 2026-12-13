//! Responsive collapsible Table of Contents (TOC) side rail for wide terminals (`≥ 110 cols`).
//!
//! Renders on the right side of the `TranscriptView` so transcript text stays left-aligned
//! without horizontal jumping when toggled (`Ctrl+B` or `/toc side`). Syncs live with the
//! viewport's top visible cell, supports mouse click-to-jump / chevron expand-collapse,
//! and optional keyboard focus navigation.

use std::collections::HashSet;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseButton;
use crossterm::event::MouseEvent;
use crossterm::event::MouseEventKind;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Clear;
use ratatui::widgets::Widget;

use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::outline::SessionOutline;
use crate::outline::StageKind;
use crate::outline::StageStatus;
use crate::outline::TurnOutlineStatus;
use crate::style::accent_color;
use crate::style::secondary_text_style;

/// Minimum terminal width required to render the side rail inline without cramping code/diffs.
pub const TOC_RAIL_MIN_TERMINAL_WIDTH: u16 = 110;

/// Compute the TOC side rail width (including its 1-column left divider) if the terminal is wide enough.
pub fn rail_width_for_terminal(term_width: u16) -> Option<u16> {
    if term_width < TOC_RAIL_MIN_TERMINAL_WIDTH {
        None
    } else {
        Some((term_width / 4).clamp(26, 38))
    }
}

/// Flattened row displayed in the TOC side rail.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TocRailRow {
    Turn { turn_idx: usize, expanded: bool },
    Stage { turn_idx: usize, stage_idx: usize },
}

/// Click target recorded during render for exact mouse hit-testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TocRailHit {
    CloseButton,
    Turn { turn_idx: usize, chevron_end_x: u16 },
    Stage { turn_idx: usize, stage_idx: usize },
}

/// Action emitted by `TocRailState` input handlers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TocRailAction {
    None,
    Close,
    Unfocus,
    JumpToCell(usize),
    CopyStage { turn_idx: usize, stage_idx: usize },
    CopyTurn { turn_idx: usize, full_trace: bool },
}

#[derive(Debug, Default)]
pub struct TocRailState {
    pub open: bool,
    pub focused: bool,
    expanded_turns: HashSet<usize>,
    manually_collapsed: HashSet<usize>,
    pub selected_row: usize,
    pub scroll_offset: usize,
    last_area: Rect,
    row_hits: Vec<(u16, TocRailHit)>,
}

impl TocRailState {
    pub fn is_visible(&self, term_width: u16) -> bool {
        self.open && rail_width_for_terminal(term_width).is_some()
    }

    pub fn contains(&self, col: u16, row: u16) -> bool {
        !self.last_area.is_empty()
            && col >= self.last_area.left()
            && col < self.last_area.right()
            && row >= self.last_area.top()
            && row < self.last_area.bottom()
    }

    pub fn clear_area(&mut self) {
        self.last_area = Rect::default();
        self.row_hits.clear();
    }

    fn is_turn_expanded(&self, turn_idx: usize, active_turn: Option<usize>) -> bool {
        if self.manually_collapsed.contains(&turn_idx) {
            return false;
        }
        self.expanded_turns.contains(&turn_idx) || active_turn == Some(turn_idx)
    }

    pub fn toggle_turn(&mut self, turn_idx: usize, active_turn: Option<usize>) {
        if self.is_turn_expanded(turn_idx, active_turn) {
            self.expanded_turns.remove(&turn_idx);
            self.manually_collapsed.insert(turn_idx);
        } else {
            self.manually_collapsed.remove(&turn_idx);
            self.expanded_turns.insert(turn_idx);
        }
    }

    pub fn rows(&self, outline: &SessionOutline, active_turn: Option<usize>) -> Vec<TocRailRow> {
        let mut rows = Vec::new();
        for (turn_idx, turn) in outline.turns.iter().enumerate() {
            let expanded = self.is_turn_expanded(turn_idx, active_turn);
            rows.push(TocRailRow::Turn { turn_idx, expanded });
            if expanded {
                for (stage_idx, stage) in turn.stages.iter().enumerate() {
                    if stage.kind == StageKind::Prompt {
                        continue;
                    }
                    rows.push(TocRailRow::Stage {
                        turn_idx,
                        stage_idx,
                    });
                }
            }
        }
        rows
    }

    pub fn handle_mouse(
        &mut self,
        mouse: MouseEvent,
        outline: &SessionOutline,
        active_turn: Option<usize>,
    ) -> TocRailAction {
        if !self.contains(mouse.column, mouse.row) {
            return TocRailAction::None;
        }
        match mouse.kind {
            MouseEventKind::ScrollUp => {
                self.scroll_offset = self.scroll_offset.saturating_sub(2);
                TocRailAction::None
            }
            MouseEventKind::ScrollDown => {
                let total = self.rows(outline, active_turn).len();
                self.scroll_offset = (self.scroll_offset + 2).min(total.saturating_sub(1));
                TocRailAction::None
            }
            MouseEventKind::Down(MouseButton::Left) => {
                let Some((_, hit)) = self.row_hits.iter().find(|(y, _)| *y == mouse.row).copied()
                else {
                    return TocRailAction::None;
                };
                match hit {
                    TocRailHit::CloseButton => {
                        // Clicking `[×]` on the right edge of header closes; clicking elsewhere focuses
                        if mouse.column >= self.last_area.right().saturating_sub(4) {
                            self.open = false;
                            self.focused = false;
                            TocRailAction::Close
                        } else {
                            self.focused = !self.focused;
                            TocRailAction::None
                        }
                    }
                    TocRailHit::Turn {
                        turn_idx,
                        chevron_end_x,
                    } => {
                        if mouse.column <= chevron_end_x {
                            self.toggle_turn(turn_idx, active_turn);
                            TocRailAction::None
                        } else {
                            self.manually_collapsed.remove(&turn_idx);
                            self.expanded_turns.insert(turn_idx);
                            outline
                                .turn(turn_idx)
                                .map(|t| TocRailAction::JumpToCell(t.prompt_cell_index))
                                .unwrap_or(TocRailAction::None)
                        }
                    }
                    TocRailHit::Stage {
                        turn_idx,
                        stage_idx,
                    } => outline
                        .turn(turn_idx)
                        .and_then(|t| t.stages.get(stage_idx))
                        .map(|s| TocRailAction::JumpToCell(s.cell_range.start))
                        .unwrap_or(TocRailAction::None),
                }
            }
            _ => TocRailAction::None,
        }
    }

    pub fn handle_key(
        &mut self,
        key: KeyEvent,
        outline: &SessionOutline,
        active_turn: Option<usize>,
    ) -> TocRailAction {
        let rows = self.rows(outline, active_turn);
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Tab, _) | (KeyCode::BackTab, _) => {
                self.focused = false;
                TocRailAction::Unfocus
            }
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                if !rows.is_empty() {
                    self.selected_row = self.selected_row.saturating_sub(1);
                }
                TocRailAction::None
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                if !rows.is_empty() {
                    self.selected_row = (self.selected_row + 1).min(rows.len() - 1);
                }
                TocRailAction::None
            }
            (KeyCode::Right, _) | (KeyCode::Char('l'), KeyModifiers::NONE) => {
                if let Some(TocRailRow::Turn { turn_idx, .. }) = rows.get(self.selected_row) {
                    self.manually_collapsed.remove(turn_idx);
                    self.expanded_turns.insert(*turn_idx);
                }
                TocRailAction::None
            }
            (KeyCode::Left, _) | (KeyCode::Char('h'), KeyModifiers::NONE) => {
                if let Some(row) = rows.get(self.selected_row) {
                    let turn_idx = match *row {
                        TocRailRow::Turn { turn_idx, .. } | TocRailRow::Stage { turn_idx, .. } => {
                            turn_idx
                        }
                    };
                    self.expanded_turns.remove(&turn_idx);
                    self.manually_collapsed.insert(turn_idx);
                }
                TocRailAction::None
            }
            (KeyCode::Enter, _) => {
                let idx = self.selected_row.min(rows.len().saturating_sub(1));
                let action = match rows.get(idx) {
                    Some(TocRailRow::Turn { turn_idx, .. }) => outline
                        .turn(*turn_idx)
                        .map(|t| TocRailAction::JumpToCell(t.prompt_cell_index))
                        .unwrap_or(TocRailAction::None),
                    Some(TocRailRow::Stage {
                        turn_idx,
                        stage_idx,
                    }) => outline
                        .turn(*turn_idx)
                        .and_then(|t| t.stages.get(*stage_idx))
                        .map(|s| TocRailAction::JumpToCell(s.cell_range.start))
                        .unwrap_or(TocRailAction::None),
                    None => TocRailAction::None,
                };
                self.focused = false;
                action
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                let idx = self.selected_row.min(rows.len().saturating_sub(1));
                match rows.get(idx) {
                    Some(TocRailRow::Stage {
                        turn_idx,
                        stage_idx,
                    }) => TocRailAction::CopyStage {
                        turn_idx: *turn_idx,
                        stage_idx: *stage_idx,
                    },
                    Some(TocRailRow::Turn { turn_idx, .. }) => TocRailAction::CopyTurn {
                        turn_idx: *turn_idx,
                        full_trace: false,
                    },
                    None => TocRailAction::None,
                }
            }
            (KeyCode::Char('Y'), _) => {
                let idx = self.selected_row.min(rows.len().saturating_sub(1));
                match rows.get(idx) {
                    Some(TocRailRow::Turn { turn_idx, .. })
                    | Some(TocRailRow::Stage { turn_idx, .. }) => TocRailAction::CopyTurn {
                        turn_idx: *turn_idx,
                        full_trace: false,
                    },
                    None => TocRailAction::None,
                }
            }
            _ => TocRailAction::None,
        }
    }

    pub fn render(
        &mut self,
        area: Rect,
        buf: &mut Buffer,
        outline: &SessionOutline,
        active: Option<(usize, Option<usize>)>,
    ) {
        self.last_area = area;
        self.row_hits.clear();
        if area.width < 12 || area.height < 3 {
            return;
        }
        Clear.render(area, buf);

        let border_style = if self.focused {
            Style::default().fg(accent_color())
        } else {
            secondary_text_style()
        };

        // Left vertical separator column
        for y in area.top()..area.bottom() {
            buf[(area.x, y)].set_symbol("│").set_style(border_style);
        }

        let content_x = area.x + 2;
        let content_w = area.width.saturating_sub(2);
        if content_w < 8 {
            return;
        }

        // Header row: `OUTLINE (N turns)   [×]`
        let header_y = area.y;
        let title = format!("OUTLINE ({})", outline.turn_count());
        let close = "[×]";
        let pad = usize::from(content_w).saturating_sub(title.len() + close.len());
        let header_line = Line::from(vec![
            Span::styled(
                title,
                Style::default()
                    .fg(if self.focused {
                        accent_color()
                    } else {
                        Color::White
                    })
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" ".repeat(pad)),
            Span::styled(close, secondary_text_style()),
        ]);
        truncate_line_with_ellipsis_if_overflow(header_line, usize::from(content_w))
            .render(Rect::new(content_x, header_y, content_w, 1), buf);
        self.row_hits.push((header_y, TocRailHit::CloseButton));

        // Reserve bottom 2 rows for divider + hint if height allows
        let has_footer = area.height >= 5;
        let footer_rows = if has_footer { 2 } else { 0 };
        let body_y = area.y + 1;
        let body_h = usize::from(area.height.saturating_sub(1 + footer_rows));

        let active_turn = active.map(|(t, _)| t);
        let rows = self.rows(outline, active_turn);

        if rows.is_empty() {
            if body_h > 0 {
                Line::from(Span::styled("No turns yet", secondary_text_style()))
                    .render(Rect::new(content_x, body_y, content_w, 1), buf);
            }
        } else {
            let active_row_idx = active.and_then(|(at, ast)| {
                if let Some(s) = ast {
                    rows.iter()
                        .position(|r| matches!(r, TocRailRow::Stage { turn_idx, stage_idx } if *turn_idx == at && *stage_idx == s))
                        .or_else(|| {
                            rows.iter().position(
                                |r| matches!(r, TocRailRow::Turn { turn_idx, .. } if *turn_idx == at),
                            )
                        })
                } else {
                    rows.iter()
                        .position(|r| matches!(r, TocRailRow::Turn { turn_idx, .. } if *turn_idx == at))
                }
            });

            let anchor = if self.focused {
                self.selected_row = self.selected_row.min(rows.len() - 1);
                Some(self.selected_row)
            } else {
                active_row_idx
            };

            if let Some(target) = anchor
                && body_h > 0
            {
                if target < self.scroll_offset {
                    self.scroll_offset = target;
                } else if target >= self.scroll_offset + body_h {
                    self.scroll_offset = target + 1 - body_h;
                }
            }
            let max_scroll = rows.len().saturating_sub(body_h);
            self.scroll_offset = self.scroll_offset.min(max_scroll);

            for (offset, row) in rows
                .iter()
                .enumerate()
                .skip(self.scroll_offset)
                .take(body_h)
            {
                let y = body_y + (offset - self.scroll_offset) as u16;
                let is_selected = self.focused && offset == self.selected_row;
                let (line, hit) = match *row {
                    TocRailRow::Turn { turn_idx, expanded } => {
                        let Some(turn) = outline.turn(turn_idx) else {
                            continue;
                        };
                        let is_active = active_turn == Some(turn_idx);
                        let has_stages = turn.stages.iter().any(|s| s.kind != StageKind::Prompt);
                        let chevron = if !has_stages {
                            "·"
                        } else if expanded {
                            "▾"
                        } else {
                            "▸"
                        };
                        let running = if turn.status == TurnOutlineStatus::Running {
                            " ●"
                        } else {
                            ""
                        };
                        let style = if is_selected {
                            Style::default()
                                .fg(accent_color())
                                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
                        } else if is_active {
                            Style::default()
                                .fg(accent_color())
                                .add_modifier(Modifier::BOLD)
                        } else {
                            Style::default()
                        };
                        let line = Line::from(vec![
                            Span::styled(format!("{chevron} "), style),
                            Span::styled(
                                format!("{}. {}", turn.turn_number, turn.prompt_preview),
                                style,
                            ),
                            Span::styled(running, Style::default().fg(Color::Yellow)),
                        ]);
                        (
                            line,
                            TocRailHit::Turn {
                                turn_idx,
                                chevron_end_x: content_x + 1,
                            },
                        )
                    }
                    TocRailRow::Stage {
                        turn_idx,
                        stage_idx,
                    } => {
                        let Some(stage) =
                            outline.turn(turn_idx).and_then(|t| t.stages.get(stage_idx))
                        else {
                            continue;
                        };
                        let is_active = active == Some((turn_idx, Some(stage_idx)));
                        let marker = if is_active { "▶ " } else { "  " };
                        let icon_style = match stage.status {
                            StageStatus::Error => Style::default().fg(Color::Red),
                            StageStatus::Warning => Style::default().fg(Color::Yellow),
                            _ => match stage.kind {
                                StageKind::Diff => Style::default().fg(Color::Green),
                                StageKind::Response => Style::default().fg(accent_color()),
                                _ => secondary_text_style(),
                            },
                        };
                        let text_style = if is_selected {
                            Style::default()
                                .fg(accent_color())
                                .add_modifier(Modifier::BOLD | Modifier::REVERSED)
                        } else if is_active {
                            Style::default()
                                .fg(Color::White)
                                .add_modifier(Modifier::BOLD)
                        } else {
                            secondary_text_style()
                        };
                        let line = Line::from(vec![
                            Span::styled(
                                format!("  {marker}"),
                                if is_active {
                                    Style::default().fg(accent_color())
                                } else {
                                    secondary_text_style()
                                },
                            ),
                            Span::styled(format!("{} ", stage.kind.icon()), icon_style),
                            Span::styled(stage.label.clone(), text_style),
                        ]);
                        (
                            line,
                            TocRailHit::Stage {
                                turn_idx,
                                stage_idx,
                            },
                        )
                    }
                };
                truncate_line_with_ellipsis_if_overflow(line, usize::from(content_w))
                    .render(Rect::new(content_x, y, content_w, 1), buf);
                self.row_hits.push((y, hit));
            }
        }

        if has_footer {
            let sep_y = area.bottom() - 2;
            let rule = "─".repeat(usize::from(content_w));
            Line::from(Span::styled(rule, secondary_text_style()))
                .render(Rect::new(content_x, sep_y, content_w, 1), buf);

            let hint_y = area.bottom() - 1;
            let hint = if self.focused {
                "Enter jump · y copy · Esc exit"
            } else {
                "Click jump · Ctrl+P find · Ctrl+B"
            };
            truncate_line_with_ellipsis_if_overflow(
                Line::from(Span::styled(hint, secondary_text_style())),
                usize::from(content_w),
            )
            .render(Rect::new(content_x, hint_y, content_w, 1), buf);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responsive_width_threshold() {
        assert_eq!(rail_width_for_terminal(80), None);
        assert_eq!(rail_width_for_terminal(109), None);
        assert_eq!(rail_width_for_terminal(110), Some(27));
        assert_eq!(rail_width_for_terminal(140), Some(35));
        assert_eq!(rail_width_for_terminal(200), Some(38));
    }

    #[test]
    fn renders_and_handles_click_to_jump() {
        let mut outline = SessionOutline::new();
        outline.start_turn(0, "First prompt".into());
        outline.record_thought(1, "Thinking");
        outline.record_response_cell(2, "First answer");
        outline.finish_response_stage(Some("First answer"));
        outline.start_turn(3, "Second prompt".into());
        outline.record_response_cell(4, "Second answer");
        outline.finish_response_stage(Some("Second answer"));

        let mut rail = TocRailState {
            open: true,
            ..Default::default()
        };
        let area = Rect::new(0, 0, 32, 14);
        let mut buf = Buffer::empty(area);
        rail.render(area, &mut buf, &outline, Some((1, Some(1))));

        // Row 0 = header, Row 1 = Turn 1 (collapsed), Row 2 = Turn 2 (active, expanded), Row 3 = Answer stage
        let click_turn1 = rail.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: 8,
                row: 1,
                modifiers: KeyModifiers::NONE,
            },
            &outline,
            Some(1),
        );
        assert_eq!(click_turn1, TocRailAction::JumpToCell(0));

        // Clicking `[×]` on header closes rail
        let click_close = rail.handle_mouse(
            MouseEvent {
                kind: MouseEventKind::Down(MouseButton::Left),
                column: area.right() - 2,
                row: 0,
                modifiers: KeyModifiers::NONE,
            },
            &outline,
            Some(1),
        );
        assert_eq!(click_close, TocRailAction::Close);
        assert!(!rail.open);
    }
}
