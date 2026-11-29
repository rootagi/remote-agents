//! Full-screen overlays: `StaticOverlay` (adapted from Codex `pager_overlay.rs`) for
//! `/diff`, `/audit`, `/plan`, and `TranscriptOverlay` for `Ctrl+T` full transcript inspection.

use std::io::Result;
use std::sync::Arc;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use ratatui::buffer::Buffer;
use ratatui::buffer::Cell;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Clear;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use ratatui::widgets::Wrap;

use crate::history_cell::HistoryCell;
use crate::key_hint::KeyBindingListExt;
use crate::keymap::PagerKeymap;
use crate::render::renderable::Renderable;
use crate::style::accent_color;
use crate::style::secondary_text_style;
use crate::tui;
use crate::tui::TuiEvent;

/// Pagination state for transcript history loading (mirrors Codex's `TranscriptHistoryState`).
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) enum TranscriptHistoryState {
    #[default]
    Idle,
    Partial,
    LoadingOlder,
    LoadingBeginning,
    Failed,
    Complete,
}

impl TranscriptHistoryState {
    pub(crate) fn has_unloaded_history(self) -> bool {
        matches!(
            self,
            Self::Partial | Self::LoadingOlder | Self::LoadingBeginning | Self::Failed
        )
    }
}

pub(crate) enum Overlay {
    Transcript(TranscriptOverlay),
    Static(StaticOverlay),
}

impl Overlay {
    pub(crate) fn new_transcript(cells: Vec<Arc<dyn HistoryCell>>, keymap: PagerKeymap) -> Self {
        Self::Transcript(TranscriptOverlay::new(cells, keymap))
    }

    pub(crate) fn new_static_with_lines(
        lines: Vec<Line<'static>>,
        title: String,
        keymap: PagerKeymap,
    ) -> Self {
        Self::Static(StaticOverlay::with_title(lines, title, keymap))
    }

    pub(crate) fn handle_event(&mut self, tui: &mut tui::Tui, event: TuiEvent) -> Result<()> {
        match self {
            Self::Transcript(t) => t.handle_event(tui, event),
            Self::Static(s) => s.handle_event(tui, event),
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        match self {
            Self::Transcript(t) => t.is_done(),
            Self::Static(s) => s.is_done(),
        }
    }

    pub(crate) fn take_copy_request(&mut self) -> Option<String> {
        match self {
            Self::Transcript(t) => t.take_copy_request(),
            Self::Static(s) => s.take_copy_request(),
        }
    }

    pub(crate) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        match self {
            Self::Transcript(t) => t.render(area, buf),
            Self::Static(s) => s.render(area, buf),
        }
    }
}

/// Generic read-only scrollable overlay for static content (`/diff`, `/audit`, `/plan`).
pub(crate) struct StaticOverlay {
    title: String,
    lines: Vec<Line<'static>>,
    scroll_offset: usize,
    is_done: bool,
    keymap: PagerKeymap,
    copy_request: Option<String>,
}

impl StaticOverlay {
    pub(crate) fn with_title(
        lines: Vec<Line<'static>>,
        title: String,
        keymap: PagerKeymap,
    ) -> Self {
        Self {
            title,
            lines,
            scroll_offset: 0,
            is_done: false,
            keymap,
            copy_request: None,
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.is_done
    }

    pub(crate) fn take_copy_request(&mut self) -> Option<String> {
        self.copy_request.take()
    }

    pub(crate) fn handle_event(&mut self, tui: &mut tui::Tui, event: TuiEvent) -> Result<()> {
        if let TuiEvent::Key(key_event) = event {
            self.handle_key_event(tui.terminal.viewport_area, key_event);
        }
        Ok(())
    }

    pub(crate) fn handle_key_event(&mut self, viewport: Rect, key_event: KeyEvent) {
        if key_event.kind == KeyEventKind::Release {
            return;
        }
        let page_height = viewport.height.saturating_sub(4).max(1) as usize;
        match key_event {
            e if self.keymap.close.is_pressed(e)
                || matches!(e.code, KeyCode::Esc | KeyCode::Char('q')) =>
            {
                self.is_done = true;
            }
            e if self.keymap.scroll_up.is_pressed(e)
                || matches!(e.code, KeyCode::Up | KeyCode::Char('k')) =>
            {
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
            }
            e if self.keymap.scroll_down.is_pressed(e)
                || matches!(e.code, KeyCode::Down | KeyCode::Char('j')) =>
            {
                self.scroll_offset = self.scroll_offset.saturating_add(1);
            }
            e if self.keymap.page_up.is_pressed(e) || e.code == KeyCode::PageUp => {
                self.scroll_offset = self.scroll_offset.saturating_sub(page_height);
            }
            e if self.keymap.page_down.is_pressed(e) || e.code == KeyCode::PageDown => {
                self.scroll_offset = self.scroll_offset.saturating_add(page_height);
            }
            e if self.keymap.half_page_up.is_pressed(e)
                || (e.code == KeyCode::Char('u') && e.modifiers == KeyModifiers::CONTROL) =>
            {
                self.scroll_offset = self.scroll_offset.saturating_sub(page_height.div_ceil(2));
            }
            e if self.keymap.half_page_down.is_pressed(e)
                || (e.code == KeyCode::Char('d') && e.modifiers == KeyModifiers::CONTROL) =>
            {
                self.scroll_offset = self.scroll_offset.saturating_add(page_height.div_ceil(2));
            }
            e if self.keymap.jump_top.is_pressed(e) || e.code == KeyCode::Char('g') => {
                self.scroll_offset = 0;
            }
            e if self.keymap.jump_bottom.is_pressed(e) || e.code == KeyCode::Char('G') => {
                self.scroll_offset = usize::MAX;
            }
            e if e.code == KeyCode::Char('y') && e.modifiers == KeyModifiers::NONE => {
                let text = self
                    .lines
                    .iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join("\n");
                self.copy_request = Some(text);
            }
            _ => {}
        }
    }

    pub(crate) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        Clear.render(area, buf);
        if area.height < 3 || area.width == 0 {
            return;
        }

        // Title bar
        let header = Line::from(vec![
            Span::styled("  ", ratatui::style::Style::default()),
            Span::from(self.title.clone()).fg(accent_color()).bold(),
        ]);
        header.render(Rect::new(area.x, area.y, area.width, 1), buf);

        let content_area = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(3),
        );

        let total_len = self.lines.len();
        let max_scroll = total_len.saturating_sub(content_area.height as usize);
        self.scroll_offset = self.scroll_offset.min(max_scroll);

        let visible: Vec<Line<'static>> = self
            .lines
            .iter()
            .skip(self.scroll_offset)
            .take(content_area.height as usize)
            .cloned()
            .collect();
        let drawn_rows = visible.len() as u16;
        Paragraph::new(visible)
            .wrap(Wrap { trim: false })
            .render(content_area, buf);

        for y in (content_area.y + drawn_rows)..content_area.bottom() {
            buf[(content_area.x, y)] = Cell::from('~');
            for x in (content_area.x + 1)..content_area.right() {
                buf[(x, y)] = Cell::from(' ');
            }
        }

        render_bottom_chrome(
            area,
            content_area,
            buf,
            self.scroll_offset,
            total_len,
            "↑/↓ j/k scroll • PgUp/PgDn page • g/G top/bottom • y copy • q/Esc close",
        );
    }
}

/// Full-screen transcript overlay (`Ctrl+T`) rendering `HistoryCell`s with detail toggle (`Ctrl+O`)
/// and incremental `/` search.
pub(crate) struct TranscriptOverlay {
    cells: Vec<Arc<dyn HistoryCell>>,
    detailed: bool,
    scroll_offset: usize,
    follow_bottom: bool,
    search_mode: bool,
    search_query: String,
    is_done: bool,
    keymap: PagerKeymap,
    copy_request: Option<String>,
}

impl TranscriptOverlay {
    pub(crate) fn new(cells: Vec<Arc<dyn HistoryCell>>, keymap: PagerKeymap) -> Self {
        Self {
            cells,
            detailed: true,
            scroll_offset: usize::MAX,
            follow_bottom: true,
            search_mode: false,
            search_query: String::new(),
            is_done: false,
            keymap,
            copy_request: None,
        }
    }

    pub(crate) fn push_cell(&mut self, cell: Arc<dyn HistoryCell>) {
        self.cells.push(cell);
        if self.follow_bottom {
            self.scroll_offset = usize::MAX;
        }
    }

    pub(crate) fn is_done(&self) -> bool {
        self.is_done
    }

    pub(crate) fn take_copy_request(&mut self) -> Option<String> {
        self.copy_request.take()
    }

    pub(crate) fn handle_event(&mut self, tui: &mut tui::Tui, event: TuiEvent) -> Result<()> {
        if let TuiEvent::Key(key_event) = event {
            self.handle_key_event(tui.terminal.viewport_area, key_event);
        }
        Ok(())
    }

    pub(crate) fn handle_key_event(&mut self, viewport: Rect, key_event: KeyEvent) {
        if key_event.kind == KeyEventKind::Release {
            return;
        }
        if self.search_mode {
            match key_event.code {
                KeyCode::Esc => {
                    self.search_mode = false;
                    self.search_query.clear();
                }
                KeyCode::Enter => {
                    self.search_mode = false;
                }
                KeyCode::Backspace => {
                    self.search_query.pop();
                }
                KeyCode::Char(c) => {
                    self.search_query.push(c);
                }
                _ => {}
            }
            return;
        }

        let page_height = viewport.height.saturating_sub(4).max(1) as usize;
        match key_event {
            e if self.keymap.close.is_pressed(e)
                || matches!(e.code, KeyCode::Esc | KeyCode::Char('q'))
                || (e.code == KeyCode::Char('t') && e.modifiers == KeyModifiers::CONTROL) =>
            {
                self.is_done = true;
            }
            e if e.code == KeyCode::Char('o') && e.modifiers == KeyModifiers::CONTROL => {
                self.detailed = !self.detailed;
            }
            e if e.code == KeyCode::Char('/') && e.modifiers == KeyModifiers::NONE => {
                self.search_mode = true;
                self.search_query.clear();
            }
            e if self.keymap.scroll_up.is_pressed(e)
                || matches!(e.code, KeyCode::Up | KeyCode::Char('k')) =>
            {
                self.follow_bottom = false;
                self.scroll_offset = self.scroll_offset.saturating_sub(1);
            }
            e if self.keymap.scroll_down.is_pressed(e)
                || matches!(e.code, KeyCode::Down | KeyCode::Char('j')) =>
            {
                self.scroll_offset = self.scroll_offset.saturating_add(1);
            }
            e if self.keymap.page_up.is_pressed(e) || e.code == KeyCode::PageUp => {
                self.follow_bottom = false;
                self.scroll_offset = self.scroll_offset.saturating_sub(page_height);
            }
            e if self.keymap.page_down.is_pressed(e) || e.code == KeyCode::PageDown => {
                self.scroll_offset = self.scroll_offset.saturating_add(page_height);
            }
            e if self.keymap.jump_top.is_pressed(e) || e.code == KeyCode::Char('g') => {
                self.follow_bottom = false;
                self.scroll_offset = 0;
            }
            e if self.keymap.jump_bottom.is_pressed(e) || e.code == KeyCode::Char('G') => {
                self.follow_bottom = true;
                self.scroll_offset = usize::MAX;
            }
            e if e.code == KeyCode::Char('y') && e.modifiers == KeyModifiers::NONE => {
                let text = self
                    .cells
                    .iter()
                    .flat_map(|cell| cell.raw_lines())
                    .map(|l| l.to_string())
                    .collect::<Vec<_>>()
                    .join("\n");
                self.copy_request = Some(text);
            }
            _ => {}
        }
    }

    fn collect_lines(&self, width: u16) -> Vec<Line<'static>> {
        let mut all = Vec::new();
        for (idx, cell) in self.cells.iter().enumerate() {
            if idx > 0 {
                all.push(Line::from(""));
            }
            let lines = if self.detailed {
                cell.transcript_lines(width)
            } else {
                cell.display_lines(width)
            };
            all.extend(lines);
        }
        if !self.search_query.is_empty() {
            let needle = self.search_query.to_ascii_lowercase();
            all.retain(|line| line.to_string().to_ascii_lowercase().contains(&needle));
        }
        all
    }

    pub(crate) fn render(&mut self, area: Rect, buf: &mut Buffer) {
        Clear.render(area, buf);
        if area.height < 3 || area.width == 0 {
            return;
        }

        let mode_label = if self.detailed { "detailed" } else { "compact" };
        let title = if self.search_mode {
            format!("Transcript ({mode_label})  /{}█", self.search_query)
        } else if !self.search_query.is_empty() {
            format!("Transcript ({mode_label})  filter: {}", self.search_query)
        } else {
            format!("Transcript ({mode_label})")
        };
        Line::from(vec![
            Span::from("  "),
            Span::from(title).fg(accent_color()).bold(),
        ])
        .render(Rect::new(area.x, area.y, area.width, 1), buf);

        let content_area = Rect::new(
            area.x,
            area.y + 1,
            area.width,
            area.height.saturating_sub(3),
        );
        let lines = self.collect_lines(content_area.width);
        let total_len = lines.len();
        let max_scroll = total_len.saturating_sub(content_area.height as usize);
        if self.follow_bottom || self.scroll_offset >= max_scroll {
            self.scroll_offset = max_scroll;
            self.follow_bottom = true;
        }

        let visible: Vec<Line<'static>> = lines
            .into_iter()
            .skip(self.scroll_offset)
            .take(content_area.height as usize)
            .collect();
        let drawn = visible.len() as u16;
        Paragraph::new(visible).render(content_area, buf);

        for y in (content_area.y + drawn)..content_area.bottom() {
            buf[(content_area.x, y)] = Cell::from('~');
            for x in (content_area.x + 1)..content_area.right() {
                buf[(x, y)] = Cell::from(' ');
            }
        }

        render_bottom_chrome(
            area,
            content_area,
            buf,
            self.scroll_offset,
            total_len,
            "↑/↓ j/k scroll • Ctrl+O toggle details • / filter • y copy • Ctrl+T/Esc close",
        );
    }
}

fn render_bottom_chrome(
    full_area: Rect,
    content_area: Rect,
    buf: &mut Buffer,
    scroll_offset: usize,
    total_len: usize,
    hint: &str,
) {
    let sep_y = content_area.bottom();
    if sep_y < full_area.bottom() {
        let sep_rect = Rect::new(full_area.x, sep_y, full_area.width, 1);
        Span::from("─".repeat(sep_rect.width as usize))
            .dim()
            .render(sep_rect, buf);
        let percent = if total_len == 0 {
            100u8
        } else {
            let max_scroll = total_len.saturating_sub(content_area.height as usize);
            if max_scroll == 0 {
                100
            } else {
                (((scroll_offset.min(max_scroll)) as f32 / max_scroll as f32) * 100.0).round() as u8
            }
        };
        let pct_text = format!(" {percent}% ");
        let pct_w = pct_text.chars().count() as u16;
        if sep_rect.width > pct_w + 1 {
            let pct_x = sep_rect.x + sep_rect.width - pct_w - 1;
            Span::from(pct_text)
                .dim()
                .render(Rect::new(pct_x, sep_rect.y, pct_w, 1), buf);
        }
    }

    let hint_y = sep_y.saturating_add(1);
    if hint_y < full_area.bottom() {
        Line::from(format!("  {hint}"))
            .style(secondary_text_style())
            .render(Rect::new(full_area.x, hint_y, full_area.width, 1), buf);
    }
}
