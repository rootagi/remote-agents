//! Interactive fuzzy-searchable Outline / Jump Modal (`/toc`, `/outline`, `Ctrl+P`, `Alt+T`).
//!
//! Displays Turns & Stages as an expandable tree or filtered stage list, supports live
//! viewport preview scrolling with `Esc` bookmark restoration, and offers single-key
//! copy (`y`/`Y`/`a`), prompt reuse (`r`), and checkpoint rewind (`w`).

use std::collections::HashSet;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::layout::Constraint;
use ratatui::layout::Direction;
use ratatui::layout::Layout;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Block;
use ratatui::widgets::Borders;
use ratatui::widgets::Clear;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;

use crate::fuzzy_match::fuzzy_match;
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::outline::SessionOutline;
use crate::outline::StageKind;
use crate::outline::StageStatus;
use crate::outline::TurnOutlineStatus;
use crate::style::accent_color;
use crate::style::secondary_text_style;
use crate::transcript_view::TranscriptBookmark;

/// Stage-category filter pills inside the outline modal (`1`–`7` or `Ctrl+F`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineFilter {
    All,
    Prompts,
    Answers,
    Diffs,
    Tools,
    Plans,
    Errors,
}

impl OutlineFilter {
    pub const ALL: [Self; 7] = [
        Self::All,
        Self::Prompts,
        Self::Answers,
        Self::Diffs,
        Self::Tools,
        Self::Plans,
        Self::Errors,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::All => "All",
            Self::Prompts => "Prompts",
            Self::Answers => "Answers",
            Self::Diffs => "Diffs",
            Self::Tools => "Tools",
            Self::Plans => "Plans",
            Self::Errors => "Errors",
        }
    }

    pub fn from_digit(ch: char) -> Option<Self> {
        match ch {
            '1' => Some(Self::All),
            '2' => Some(Self::Prompts),
            '3' => Some(Self::Answers),
            '4' => Some(Self::Diffs),
            '5' => Some(Self::Tools),
            '6' => Some(Self::Plans),
            '7' => Some(Self::Errors),
            _ => None,
        }
    }

    pub fn next(self) -> Self {
        let idx = Self::ALL.iter().position(|f| *f == self).unwrap_or(0);
        Self::ALL[(idx + 1) % Self::ALL.len()]
    }

    pub fn matches_stage(self, kind: StageKind) -> bool {
        match self {
            Self::All => true,
            Self::Prompts => kind == StageKind::Prompt,
            Self::Answers => kind == StageKind::Response,
            Self::Diffs => kind == StageKind::Diff,
            Self::Tools => kind == StageKind::ToolExec,
            Self::Plans => kind == StageKind::Plan,
            Self::Errors => kind == StageKind::Error,
        }
    }
}

/// Flattened row rendered in the outline list.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutlineEntry {
    Turn {
        turn_idx: usize,
        expanded: bool,
        stage_count: usize,
        cell_index: usize,
    },
    Stage {
        turn_idx: usize,
        stage_idx: usize,
        cell_index: usize,
    },
}

impl OutlineEntry {
    pub fn cell_index(self) -> usize {
        match self {
            Self::Turn { cell_index, .. } | Self::Stage { cell_index, .. } => cell_index,
        }
    }

    pub fn turn_idx(self) -> usize {
        match self {
            Self::Turn { turn_idx, .. } | Self::Stage { turn_idx, .. } => turn_idx,
        }
    }
}

/// Action emitted by `OutlineModalState::handle_key`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OutlineModalAction {
    None,
    PreviewJump(usize),
    ConfirmJump(usize),
    Cancel,
    CopyStage { turn_idx: usize, stage_idx: usize },
    CopyTurn { turn_idx: usize, full_trace: bool },
    ReusePrompt(String),
    RewindCheckpoint(u32),
}

pub struct OutlineModalState {
    pub query: String,
    pub search_focused: bool,
    pub filter: OutlineFilter,
    pub tree_mode: bool,
    pub expanded_turns: HashSet<usize>,
    pub selected_idx: usize,
    pub scroll_offset: usize,
    bookmark: Option<TranscriptBookmark>,
}

impl OutlineModalState {
    pub(crate) fn new(
        outline: &SessionOutline,
        active: Option<(usize, Option<usize>)>,
        bookmark: Option<TranscriptBookmark>,
    ) -> Self {
        let mut expanded_turns = HashSet::new();
        let active_turn = active
            .map(|(t, _)| t)
            .or_else(|| outline.latest_turn_index());
        if let Some(t) = active_turn {
            expanded_turns.insert(t);
        }

        let mut state = Self {
            query: String::new(),
            search_focused: false,
            filter: OutlineFilter::All,
            tree_mode: true,
            expanded_turns,
            selected_idx: 0,
            scroll_offset: 0,
            bookmark,
        };

        // Pre-select the active stage or turn
        let entries = state.visible_entries(outline);
        if let Some((t_idx, s_idx)) = active {
            if let Some(s) = s_idx
                && let Some(pos) = entries.iter().position(|e| {
                    matches!(
                        e,
                        OutlineEntry::Stage {
                            turn_idx,
                            stage_idx,
                            ..
                        } if *turn_idx == t_idx && *stage_idx == s
                    )
                })
            {
                state.selected_idx = pos;
            } else if let Some(pos) = entries.iter().position(
                |e| matches!(e, OutlineEntry::Turn { turn_idx, .. } if *turn_idx == t_idx),
            ) {
                state.selected_idx = pos;
            }
        } else if let Some(t_idx) = active_turn
            && let Some(pos) = entries.iter().position(
                |e| matches!(e, OutlineEntry::Turn { turn_idx, .. } if *turn_idx == t_idx),
            )
        {
            state.selected_idx = pos;
        }
        state
    }

    pub(crate) fn take_bookmark(&mut self) -> Option<TranscriptBookmark> {
        self.bookmark.take()
    }

    /// Build the ordered list of visible entries applying `tree_mode`, `filter`, and `query`.
    pub fn visible_entries(&self, outline: &SessionOutline) -> Vec<OutlineEntry> {
        let query = self.query.trim();
        let has_query = !query.is_empty();
        let mut entries = Vec::new();

        // Flat stage list mode (or when a specific non-All filter is active)
        if !self.tree_mode || self.filter != OutlineFilter::All {
            for (turn_idx, turn) in outline.turns.iter().enumerate() {
                for (stage_idx, stage) in turn.stages.iter().enumerate() {
                    if !self.filter.matches_stage(stage.kind) {
                        continue;
                    }
                    if has_query {
                        let haystack = format!(
                            "turn {} {} {}",
                            turn.turn_number,
                            turn.prompt_text,
                            stage.search_text()
                        );
                        if fuzzy_match(&haystack, query).is_none() {
                            continue;
                        }
                    }
                    entries.push(OutlineEntry::Stage {
                        turn_idx,
                        stage_idx,
                        cell_index: stage.cell_range.start,
                    });
                }
            }
            return entries;
        }

        // Hierarchical Turns & Stages tree mode
        for (turn_idx, turn) in outline.turns.iter().enumerate() {
            let prompt_haystack = format!("turn {} {}", turn.turn_number, turn.prompt_text);
            let turn_matches = !has_query || fuzzy_match(&prompt_haystack, query).is_some();

            // Stages excluding the redundant Prompt stage (which is represented by the Turn row itself)
            let matching_stages: Vec<usize> = turn
                .stages
                .iter()
                .enumerate()
                .filter(|(_, s)| s.kind != StageKind::Prompt)
                .filter(|(_, s)| !has_query || fuzzy_match(&s.search_text(), query).is_some())
                .map(|(idx, _)| idx)
                .collect();

            if has_query && !turn_matches && matching_stages.is_empty() {
                continue;
            }

            let expanded = has_query || self.expanded_turns.contains(&turn_idx);
            let non_prompt_count = turn
                .stages
                .iter()
                .filter(|s| s.kind != StageKind::Prompt)
                .count();
            entries.push(OutlineEntry::Turn {
                turn_idx,
                expanded,
                stage_count: non_prompt_count,
                cell_index: turn.prompt_cell_index,
            });

            if expanded {
                let stage_indices: Vec<usize> = if has_query && !turn_matches {
                    matching_stages
                } else {
                    turn.stages
                        .iter()
                        .enumerate()
                        .filter(|(_, s)| s.kind != StageKind::Prompt)
                        .map(|(idx, _)| idx)
                        .collect()
                };
                for stage_idx in stage_indices {
                    if let Some(stage) = turn.stages.get(stage_idx) {
                        entries.push(OutlineEntry::Stage {
                            turn_idx,
                            stage_idx,
                            cell_index: stage.cell_range.start,
                        });
                    }
                }
            }
        }
        entries
    }

    pub fn handle_paste(&mut self, text: &str, outline: &SessionOutline) -> OutlineModalAction {
        let cleaned = text.replace(['\r', '\n'], " ");
        if cleaned.is_empty() {
            return OutlineModalAction::None;
        }
        self.search_focused = true;
        self.query.push_str(&cleaned);
        self.clamp_and_preview(outline)
    }

    pub fn handle_key(&mut self, key: KeyEvent, outline: &SessionOutline) -> OutlineModalAction {
        // Universal Ctrl+F cycles filter pills (or focuses search if shift/etc.)
        if matches!(
            (key.code, key.modifiers),
            (KeyCode::Char('f'), KeyModifiers::CONTROL)
        ) {
            self.filter = self.filter.next();
            self.selected_idx = 0;
            return self.clamp_and_preview(outline);
        }

        // Search input mode
        if self.search_focused {
            match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    if !self.query.is_empty() {
                        self.query.clear();
                        self.search_focused = false;
                        return self.clamp_and_preview(outline);
                    }
                    self.search_focused = false;
                    return OutlineModalAction::None;
                }
                (KeyCode::Enter, _) => {
                    let entries = self.visible_entries(outline);
                    if let Some(entry) = entries.get(self.selected_idx) {
                        return OutlineModalAction::ConfirmJump(entry.cell_index());
                    }
                    self.search_focused = false;
                    return OutlineModalAction::None;
                }
                (KeyCode::Down, _) => {
                    return self.move_selection(1, outline);
                }
                (KeyCode::Up, _) => {
                    return self.move_selection(-1, outline);
                }
                (KeyCode::Tab, _) => {
                    self.tree_mode = !self.tree_mode;
                    self.selected_idx = 0;
                    return self.clamp_and_preview(outline);
                }
                (KeyCode::Backspace, _) => {
                    if self.query.pop().is_none() {
                        self.search_focused = false;
                    }
                    self.selected_idx = 0;
                    return self.clamp_and_preview(outline);
                }
                (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                    self.query.clear();
                    self.selected_idx = 0;
                    return self.clamp_and_preview(outline);
                }
                (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                    self.query.push(ch);
                    self.selected_idx = 0;
                    return self.clamp_and_preview(outline);
                }
                _ => return OutlineModalAction::None,
            }
        }

        // Browse mode
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => {
                OutlineModalAction::Cancel
            }
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => OutlineModalAction::Cancel,
            (KeyCode::Char('/'), _) => {
                self.search_focused = true;
                OutlineModalAction::None
            }
            (KeyCode::Tab, _) => {
                self.tree_mode = !self.tree_mode;
                self.selected_idx = 0;
                self.clamp_and_preview(outline)
            }
            (KeyCode::Char(ch), KeyModifiers::NONE) if OutlineFilter::from_digit(ch).is_some() => {
                if let Some(f) = OutlineFilter::from_digit(ch) {
                    self.filter = f;
                    self.selected_idx = 0;
                    return self.clamp_and_preview(outline);
                }
                OutlineModalAction::None
            }
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.move_selection(-1, outline)
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.move_selection(1, outline)
            }
            (KeyCode::PageUp, _) => self.move_selection(-8, outline),
            (KeyCode::PageDown, _) => self.move_selection(8, outline),
            (KeyCode::Home, _) | (KeyCode::Char('g'), KeyModifiers::NONE) => {
                self.selected_idx = 0;
                self.clamp_and_preview(outline)
            }
            (KeyCode::End, _) | (KeyCode::Char('G'), KeyModifiers::SHIFT | KeyModifiers::NONE) => {
                let len = self.visible_entries(outline).len();
                self.selected_idx = len.saturating_sub(1);
                self.clamp_and_preview(outline)
            }
            (KeyCode::Right, _) | (KeyCode::Char('l'), KeyModifiers::NONE) => {
                let entries = self.visible_entries(outline);
                if let Some(OutlineEntry::Turn { turn_idx, .. }) = entries.get(self.selected_idx) {
                    self.expanded_turns.insert(*turn_idx);
                }
                OutlineModalAction::None
            }
            (KeyCode::Left, _) | (KeyCode::Char('h'), KeyModifiers::NONE) => {
                let entries = self.visible_entries(outline);
                if let Some(entry) = entries.get(self.selected_idx) {
                    let t_idx = entry.turn_idx();
                    if self.expanded_turns.remove(&t_idx) {
                        // Move cursor back to the turn row if we were on one of its stages
                        let updated = self.visible_entries(outline);
                        if let Some(pos) = updated.iter().position(
                            |e| matches!(e, OutlineEntry::Turn { turn_idx, .. } if *turn_idx == t_idx),
                        ) {
                            self.selected_idx = pos;
                        }
                    }
                }
                OutlineModalAction::None
            }
            (KeyCode::Char('e'), KeyModifiers::NONE) => {
                if self.expanded_turns.len() < outline.turn_count() {
                    for idx in 0..outline.turn_count() {
                        self.expanded_turns.insert(idx);
                    }
                } else {
                    self.expanded_turns.clear();
                }
                self.clamp_and_preview(outline)
            }
            (KeyCode::Enter, _) => {
                let entries = self.visible_entries(outline);
                if let Some(entry) = entries.get(self.selected_idx) {
                    OutlineModalAction::ConfirmJump(entry.cell_index())
                } else {
                    OutlineModalAction::Cancel
                }
            }
            (KeyCode::Char('y'), KeyModifiers::NONE) => {
                let entries = self.visible_entries(outline);
                match entries.get(self.selected_idx) {
                    Some(OutlineEntry::Stage {
                        turn_idx,
                        stage_idx,
                        ..
                    }) => OutlineModalAction::CopyStage {
                        turn_idx: *turn_idx,
                        stage_idx: *stage_idx,
                    },
                    Some(OutlineEntry::Turn { turn_idx, .. }) => OutlineModalAction::CopyTurn {
                        turn_idx: *turn_idx,
                        full_trace: false,
                    },
                    None => OutlineModalAction::None,
                }
            }
            (KeyCode::Char('Y'), _) => {
                let entries = self.visible_entries(outline);
                if let Some(entry) = entries.get(self.selected_idx) {
                    OutlineModalAction::CopyTurn {
                        turn_idx: entry.turn_idx(),
                        full_trace: false,
                    }
                } else {
                    OutlineModalAction::None
                }
            }
            (KeyCode::Char('a' | 'A'), _) => {
                let entries = self.visible_entries(outline);
                if let Some(entry) = entries.get(self.selected_idx) {
                    OutlineModalAction::CopyTurn {
                        turn_idx: entry.turn_idx(),
                        full_trace: true,
                    }
                } else {
                    OutlineModalAction::None
                }
            }
            (KeyCode::Char('r'), KeyModifiers::NONE) => {
                let entries = self.visible_entries(outline);
                if let Some(entry) = entries.get(self.selected_idx)
                    && let Some(turn) = outline.turn(entry.turn_idx())
                    && !turn.prompt_text.trim().is_empty()
                {
                    return OutlineModalAction::ReusePrompt(turn.prompt_text.clone());
                }
                OutlineModalAction::None
            }
            (KeyCode::Char('w'), KeyModifiers::NONE) => {
                let entries = self.visible_entries(outline);
                if let Some(entry) = entries.get(self.selected_idx)
                    && let Some(turn) = outline.turn(entry.turn_idx())
                    && let Some(cp_turn) = turn.checkpoint_turn
                {
                    return OutlineModalAction::RewindCheckpoint(cp_turn);
                }
                OutlineModalAction::None
            }
            (KeyCode::Backspace, _) if !self.query.is_empty() => {
                self.query.pop();
                self.selected_idx = 0;
                self.clamp_and_preview(outline)
            }
            _ => OutlineModalAction::None,
        }
    }

    fn move_selection(&mut self, delta: isize, outline: &SessionOutline) -> OutlineModalAction {
        let entries = self.visible_entries(outline);
        if entries.is_empty() {
            self.selected_idx = 0;
            return OutlineModalAction::None;
        }
        let len = entries.len() as isize;
        let next = (self.selected_idx as isize + delta).clamp(0, len - 1) as usize;
        self.selected_idx = next;
        OutlineModalAction::PreviewJump(entries[next].cell_index())
    }

    fn clamp_and_preview(&mut self, outline: &SessionOutline) -> OutlineModalAction {
        let entries = self.visible_entries(outline);
        if entries.is_empty() {
            self.selected_idx = 0;
            return OutlineModalAction::None;
        }
        self.selected_idx = self.selected_idx.min(entries.len() - 1);
        OutlineModalAction::PreviewJump(entries[self.selected_idx].cell_index())
    }

    pub fn render(
        &self,
        area: Rect,
        buf: &mut Buffer,
        outline: &SessionOutline,
        active: Option<(usize, Option<usize>)>,
    ) {
        if area.width < 24 || area.height < 8 {
            return;
        }
        let width = area
            .width
            .clamp(24, area.width.saturating_sub(4).clamp(24, 96));
        let height = area
            .height
            .clamp(8, area.height.saturating_sub(4).clamp(8, 24));
        let x = area.x + area.width.saturating_sub(width) / 2;
        let y = area.y + area.height.saturating_sub(height) / 2;
        let modal = Rect::new(x, y, width, height);
        Clear.render(modal, buf);

        let mode_label = if self.tree_mode && self.filter == OutlineFilter::All {
            "Tree"
        } else {
            "Stages"
        };
        let title = format!(
            " Session Outline ({} turns · {mode_label}) ",
            outline.turn_count()
        );
        let block = Block::default()
            .title(title)
            .borders(Borders::ALL)
            .border_style(Style::default().fg(accent_color()));
        let inner = block.inner(modal);
        block.render(modal, buf);

        if inner.height < 4 || inner.width < 12 {
            return;
        }

        let chunks = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1), // Search input
                Constraint::Length(1), // Filter pills
                Constraint::Min(1),    // Entries list
                Constraint::Length(1), // Footer hints
            ])
            .split(inner);

        // 1. Search bar
        let search_line = if self.search_focused {
            Line::from(vec![
                Span::styled(
                    "/ ",
                    Style::default()
                        .fg(accent_color())
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(self.query.clone()),
                Span::styled("▌", Style::default().fg(accent_color())),
            ])
        } else if !self.query.is_empty() {
            Line::from(vec![
                Span::styled("Filter: ", Style::default().fg(accent_color())),
                Span::raw(self.query.clone()),
                Span::styled("  (/ edit · Backspace clear)", secondary_text_style()),
            ])
        } else {
            Line::from(Span::styled(
                "/ search prompts, tools, diffs, answers…  (Tab toggle view)",
                secondary_text_style(),
            ))
        };
        truncate_line_with_ellipsis_if_overflow(search_line, usize::from(chunks[0].width))
            .render(chunks[0], buf);

        // 2. Filter pills (1-7)
        let mut pill_spans = Vec::new();
        for (idx, pill) in OutlineFilter::ALL.iter().enumerate() {
            if idx > 0 {
                pill_spans.push(Span::raw(" "));
            }
            let num = idx + 1;
            let text = format!("{num}:{}", pill.label());
            let style = if *pill == self.filter {
                Style::default()
                    .fg(Color::Black)
                    .bg(accent_color())
                    .add_modifier(Modifier::BOLD)
            } else {
                secondary_text_style()
            };
            pill_spans.push(Span::styled(text, style));
        }
        truncate_line_with_ellipsis_if_overflow(
            Line::from(pill_spans),
            usize::from(chunks[1].width),
        )
        .render(chunks[1], buf);

        // 3. Entries list
        let entries = self.visible_entries(outline);
        let list_area = chunks[2];
        let max_rows = usize::from(list_area.height);

        if entries.is_empty() {
            let empty_msg = if outline.is_empty() {
                "No turns recorded in this session yet."
            } else {
                "No turns or stages match the current filter."
            };
            Paragraph::new(Span::styled(empty_msg, secondary_text_style())).render(list_area, buf);
        } else {
            let selected = self.selected_idx.min(entries.len() - 1);
            let start = selected.saturating_sub(max_rows.saturating_sub(1));
            let mut lines = Vec::with_capacity(max_rows);

            for (row_idx, entry) in entries.iter().enumerate().skip(start).take(max_rows) {
                let is_selected = row_idx == selected;
                let line = render_outline_entry(
                    *entry,
                    outline,
                    is_selected,
                    active,
                    !self.tree_mode || self.filter != OutlineFilter::All,
                );
                lines.push(truncate_line_with_ellipsis_if_overflow(
                    line,
                    usize::from(list_area.width),
                ));
            }
            Paragraph::new(lines).render(list_area, buf);
        }

        // 4. Footer hints
        let hint = if self.search_focused {
            "Type to filter · ↑/↓ move · Enter jump · Esc exit search"
        } else {
            "Enter jump · ←/→ fold · e all · y stage · Y turn · a full · r reuse · w rewind · Esc restore"
        };
        truncate_line_with_ellipsis_if_overflow(
            Line::from(Span::styled(hint, secondary_text_style())),
            usize::from(chunks[3].width),
        )
        .render(chunks[3], buf);
    }
}

fn render_outline_entry(
    entry: OutlineEntry,
    outline: &SessionOutline,
    is_selected: bool,
    active: Option<(usize, Option<usize>)>,
    flat: bool,
) -> Line<'static> {
    let cursor = if is_selected { "▶ " } else { "  " };
    let selected_style = Style::default()
        .fg(accent_color())
        .add_modifier(Modifier::BOLD);

    match entry {
        OutlineEntry::Turn {
            turn_idx,
            expanded,
            stage_count,
            ..
        } => {
            let Some(turn) = outline.turn(turn_idx) else {
                return Line::from("");
            };
            let chevron = if stage_count == 0 {
                "·"
            } else if expanded {
                "▾"
            } else {
                "▸"
            };
            let is_active = active.is_some_and(|(t, _)| t == turn_idx);
            let status_badge = match turn.status {
                TurnOutlineStatus::Running => " ●",
                TurnOutlineStatus::Interrupted => " ⊘",
                TurnOutlineStatus::Failed => " ✕",
                TurnOutlineStatus::Completed => "",
            };
            let cp_badge = turn
                .checkpoint_turn
                .map(|n| format!(" ⚑#{n}"))
                .unwrap_or_default();
            let base = if is_selected {
                selected_style
            } else if is_active {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::from(vec![
                Span::styled(
                    cursor,
                    if is_selected {
                        selected_style
                    } else {
                        secondary_text_style()
                    },
                ),
                Span::styled(format!("{chevron} {}. ", turn.turn_number), base),
                Span::styled(turn.prompt_preview.clone(), base),
                Span::styled(
                    format!("{cp_badge}{status_badge}"),
                    if turn.status == TurnOutlineStatus::Running {
                        Style::default().fg(Color::Yellow)
                    } else if turn.status == TurnOutlineStatus::Failed {
                        Style::default().fg(Color::Red)
                    } else {
                        secondary_text_style()
                    },
                ),
            ])
        }
        OutlineEntry::Stage {
            turn_idx,
            stage_idx,
            ..
        } => {
            let Some(turn) = outline.turn(turn_idx) else {
                return Line::from("");
            };
            let Some(stage) = turn.stages.get(stage_idx) else {
                return Line::from("");
            };
            let is_active = active == Some((turn_idx, Some(stage_idx)));
            let indent = if flat {
                format!("T{} ", turn.turn_number)
            } else {
                "    ".to_string()
            };
            let icon_style = match stage.status {
                StageStatus::Error => Style::default().fg(Color::Red),
                StageStatus::Warning => Style::default().fg(Color::Yellow),
                StageStatus::Running => Style::default().fg(Color::Cyan),
                StageStatus::Ok => match stage.kind {
                    StageKind::Diff => Style::default().fg(Color::Green),
                    StageKind::Response => Style::default().fg(accent_color()),
                    StageKind::ToolExec => Style::default().fg(Color::Cyan),
                    _ => secondary_text_style(),
                },
            };
            let text_style = if is_selected {
                selected_style
            } else if is_active {
                Style::default().add_modifier(Modifier::BOLD)
            } else {
                Style::default()
            };
            Line::from(vec![
                Span::styled(
                    cursor,
                    if is_selected {
                        selected_style
                    } else {
                        secondary_text_style()
                    },
                ),
                Span::styled(indent, secondary_text_style()),
                Span::styled(format!("{} ", stage.kind.icon()), icon_style),
                Span::styled(stage.label.clone(), text_style),
            ])
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use ra_proto::ToolCallDiffSummary;

    fn sample_outline() -> SessionOutline {
        let mut o = SessionOutline::new();
        o.start_turn(0, "Inspect teleport isolation".into());
        o.record_thought(1, "Reading teleport.rs");
        o.record_diff(
            2,
            &[ToolCallDiffSummary {
                path: "crates/ra-cli/src/teleport.rs".into(),
                old_text: Some("a\n".into()),
                new_text: Some("b\n".into()),
                patch: None,
            }],
        );
        o.record_response_cell(3, "Isolated the bridge.");
        o.finish_response_stage(Some("Isolated the bridge."));
        o.record_checkpoint(4, 1, "deadbeef");
        o.complete_active_turn("end_turn");

        o.start_turn(5, "Run clippy and tests".into());
        o.record_response_cell(6, "All green.");
        o.finish_response_stage(Some("All green."));
        o.complete_active_turn("end_turn");
        o
    }

    #[test]
    fn filters_stages_and_emits_preview_and_copy_actions() {
        let outline = sample_outline();
        let mut modal = OutlineModalState::new(&outline, Some((0, Some(2))), None);

        // Press '4' to filter to Diffs only
        let action = modal.handle_key(
            KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE),
            &outline,
        );
        assert_eq!(modal.filter, OutlineFilter::Diffs);
        assert_eq!(action, OutlineModalAction::PreviewJump(2));
        let entries = modal.visible_entries(&outline);
        assert_eq!(entries.len(), 1);

        // Press 'y' to copy highlighted diff stage
        let copy = modal.handle_key(
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE),
            &outline,
        );
        assert_eq!(
            copy,
            OutlineModalAction::CopyStage {
                turn_idx: 0,
                stage_idx: 2,
            }
        );

        // Press 'w' to rewind checkpoint on Turn 1
        let rewind = modal.handle_key(
            KeyEvent::new(KeyCode::Char('w'), KeyModifiers::NONE),
            &outline,
        );
        assert_eq!(rewind, OutlineModalAction::RewindCheckpoint(1));

        // Press 'r' to reuse prompt
        let reuse = modal.handle_key(
            KeyEvent::new(KeyCode::Char('r'), KeyModifiers::NONE),
            &outline,
        );
        assert_eq!(
            reuse,
            OutlineModalAction::ReusePrompt("Inspect teleport isolation".into())
        );

        // Press '/' and type fuzzy query "clippy"
        modal.handle_key(
            KeyEvent::new(KeyCode::Char('1'), KeyModifiers::NONE),
            &outline,
        );
        modal.handle_key(
            KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE),
            &outline,
        );
        for ch in "clippy".chars() {
            modal.handle_key(
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
                &outline,
            );
        }
        let filtered = modal.visible_entries(&outline);
        assert!(!filtered.is_empty());
        assert_eq!(filtered[0].turn_idx(), 1);
    }
}
