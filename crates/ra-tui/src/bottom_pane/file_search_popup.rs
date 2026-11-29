//! Remote `@file` fuzzy-search popup (adapted from Codex `file_search_popup.rs`).
//!
//! Renders remote workspace file matches returned by `DaemonRequest::WorkspaceFileSearch`
//! using Codex's `GenericDisplayRow`, `ScrollState`, and `center_truncate_path` layout.

use ra_proto::RemoteFileMatch;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::WidgetRef;

use super::popup_consts::MAX_POPUP_ROWS;
use super::scroll_state::ScrollState;
use super::selection_popup_common::GenericDisplayRow;
use super::selection_popup_common::measure_rows_height;
use super::selection_popup_common::render_rows;
use crate::codex_utils_fuzzy_match::fuzzy_match;
use crate::line_truncation::truncate_line_with_ellipsis_if_overflow;
use crate::text_formatting::center_truncate_path;

/// Popup displaying remote workspace file search matches for `@query`.
pub(crate) struct FileSearchPopup {
    query: String,
    matches: Vec<RemoteFileMatch>,
    waiting: bool,
    state: ScrollState,
}

impl FileSearchPopup {
    pub(crate) fn new() -> Self {
        Self {
            query: String::new(),
            matches: Vec::new(),
            waiting: true,
            state: ScrollState::new(),
        }
    }

    pub(crate) fn set_query(&mut self, query: &str) {
        if query == self.query {
            return;
        }
        let keep_existing = query.starts_with(&self.query);
        self.query = query.to_string();
        self.waiting = true;
        if !keep_existing {
            self.matches.clear();
            self.state.reset();
        }
    }

    pub(crate) fn set_matches(&mut self, query: &str, matches: Vec<RemoteFileMatch>) {
        if query != self.query {
            return;
        }
        self.matches = matches;
        self.waiting = false;
        let len = self.matches.len();
        self.state.clamp_selection(len);
        self.state.ensure_visible(len, len.min(MAX_POPUP_ROWS));
    }

    pub(crate) fn set_empty_prompt(&mut self) {
        self.query.clear();
        self.matches.clear();
        self.waiting = false;
        self.state.reset();
    }

    pub(crate) fn move_up(&mut self) {
        let len = self.matches.len();
        self.state.move_up_wrap(len);
        self.state.ensure_visible(len, len.min(MAX_POPUP_ROWS));
    }

    pub(crate) fn move_down(&mut self) {
        let len = self.matches.len();
        self.state.move_down_wrap(len);
        self.state.ensure_visible(len, len.min(MAX_POPUP_ROWS));
    }

    pub(crate) fn selected_match(&self) -> Option<&RemoteFileMatch> {
        self.state
            .selected_idx
            .and_then(|idx| self.matches.get(idx))
    }

    pub(crate) fn query(&self) -> &str {
        &self.query
    }

    pub(crate) fn calculate_required_height(&self, width: u16) -> u16 {
        let rows = self.rows_from_matches(width);
        measure_rows_height(&rows, &self.state, MAX_POPUP_ROWS, width)
    }

    fn rows_from_matches(&self, width: u16) -> Vec<GenericDisplayRow> {
        let max_name_width = usize::from(width.saturating_sub(4)).max(12);
        self.matches
            .iter()
            .map(|m| {
                let raw = m.path.as_str();
                let display = center_truncate_path(raw, max_name_width);
                let indices = if display == raw && m.indices.as_ref().is_some_and(|v| !v.is_empty())
                {
                    m.indices.clone()
                } else if !self.query.is_empty() {
                    fuzzy_match(&display, &self.query).map(|(idx, _)| idx)
                } else {
                    None
                };
                let category_tag = raw.ends_with('/').then(|| "dir".to_string());
                let _ = truncate_line_with_ellipsis_if_overflow;
                GenericDisplayRow {
                    name: display,
                    match_indices: indices,
                    category_tag,
                    ..Default::default()
                }
            })
            .collect()
    }
}

impl WidgetRef for FileSearchPopup {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        let rows = self.rows_from_matches(area.width);
        let empty_msg = if self.waiting {
            "searching remote workspace..."
        } else {
            "no matching remote files"
        };
        render_rows(area, buf, &rows, &self.state, MAX_POPUP_ROWS, empty_msg);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn selects_and_cycles_remote_file_matches() {
        let mut popup = FileSearchPopup::new();
        popup.set_query("main");
        popup.set_matches(
            "main",
            vec![
                RemoteFileMatch {
                    path: "src/main.rs".into(),
                    score: 100,
                    indices: Some(vec![4, 5, 6, 7]),
                },
                RemoteFileMatch {
                    path: "crates/ra-cli/src/main.rs".into(),
                    score: 90,
                    indices: Some(vec![18, 19, 20, 21]),
                },
            ],
        );
        assert_eq!(popup.selected_match().unwrap().path, "src/main.rs");
        popup.move_down();
        assert_eq!(
            popup.selected_match().unwrap().path,
            "crates/ra-cli/src/main.rs"
        );
        popup.move_down();
        assert_eq!(popup.selected_match().unwrap().path, "src/main.rs");
    }
}
