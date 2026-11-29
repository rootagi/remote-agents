//! Slash-command completion popup (adapted from Codex `command_popup.rs`).
//!
//! Combines built-in `remote-agents` slash commands with dynamic ACP commands
//! advertised by the remote agent via `NormalizedSessionEvent::AvailableCommandsUpdated`.

use ra_proto::AvailableCommandSummary;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::widgets::WidgetRef;

use super::popup_consts::MAX_POPUP_ROWS;
use super::scroll_state::ScrollState;
use super::selection_popup_common::GenericDisplayRow;
use super::selection_popup_common::measure_rows_height;
use super::selection_popup_common::render_rows;
use crate::codex_utils_fuzzy_match::fuzzy_match;
use crate::slash_command::SlashCommand;
use crate::slash_command::built_in_slash_commands;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum CommandItem {
    Builtin(SlashCommand),
    Agent(AvailableCommandSummary),
}

impl CommandItem {
    pub(crate) fn name(&self) -> &str {
        match self {
            Self::Builtin(cmd) => cmd.command(),
            Self::Agent(cmd) => cmd.name.as_str(),
        }
    }

    pub(crate) fn description(&self) -> &str {
        match self {
            Self::Builtin(cmd) => cmd.description(),
            Self::Agent(cmd) => cmd.description.as_str(),
        }
    }

    pub(crate) fn supports_inline_args(&self) -> bool {
        match self {
            Self::Builtin(cmd) => cmd.supports_inline_args(),
            Self::Agent(cmd) => cmd.input_hint.is_some(),
        }
    }
}

pub(crate) struct CommandPopup {
    command_filter: String,
    builtins: Vec<(&'static str, SlashCommand)>,
    agent_commands: Vec<AvailableCommandSummary>,
    readonly_mode: bool,
    state: ScrollState,
}

impl CommandPopup {
    pub(crate) fn new() -> Self {
        Self {
            command_filter: String::new(),
            builtins: built_in_slash_commands(),
            agent_commands: Vec::new(),
            readonly_mode: false,
            state: ScrollState::new(),
        }
    }

    pub(crate) fn set_agent_commands(&mut self, commands: Vec<AvailableCommandSummary>) {
        self.agent_commands = commands;
        let len = self.filtered_items().len();
        self.state.clamp_selection(len);
        self.state.ensure_visible(len, len.min(MAX_POPUP_ROWS));
    }

    pub(crate) fn set_readonly(&mut self, readonly: bool) {
        self.readonly_mode = readonly;
    }

    /// Update the filter from the current composer text (expects leading `/`).
    pub(crate) fn on_composer_text_change(&mut self, text: &str) {
        let first_line = text.lines().next().unwrap_or("");
        if let Some(stripped) = first_line.strip_prefix('/') {
            let token = stripped.split_whitespace().next().unwrap_or("");
            self.command_filter = token.to_string();
        } else {
            self.command_filter.clear();
        }
        let len = self.filtered_items().len();
        self.state.clamp_selection(len);
        self.state.ensure_visible(len, len.min(MAX_POPUP_ROWS));
    }

    pub(crate) fn move_up(&mut self) {
        let len = self.filtered_items().len();
        self.state.move_up_wrap(len);
        self.state.ensure_visible(len, len.min(MAX_POPUP_ROWS));
    }

    pub(crate) fn move_down(&mut self) {
        let len = self.filtered_items().len();
        self.state.move_down_wrap(len);
        self.state.ensure_visible(len, len.min(MAX_POPUP_ROWS));
    }

    pub(crate) fn selected_item(&self) -> Option<CommandItem> {
        let matches = self.filtered_items();
        self.state
            .selected_idx
            .and_then(|idx| matches.get(idx))
            .map(|(item, _)| item.clone())
    }

    pub(crate) fn calculate_required_height(&self, width: u16) -> u16 {
        let rows = self.rows();
        measure_rows_height(&rows, &self.state, MAX_POPUP_ROWS, width)
    }

    fn filtered_items(&self) -> Vec<(CommandItem, Option<Vec<usize>>)> {
        let filter = self.command_filter.trim();
        let mut results: Vec<(CommandItem, Option<Vec<usize>>, i32)> = Vec::new();

        for &(name, cmd) in &self.builtins {
            if filter.is_empty() {
                if cmd.is_visible() {
                    results.push((CommandItem::Builtin(cmd), None, 0));
                }
            } else if name.eq_ignore_ascii_case(filter) {
                results.push((
                    CommandItem::Builtin(cmd),
                    Some((0..name.chars().count()).collect()),
                    -1000,
                ));
            } else if let Some((indices, score)) = fuzzy_match(name, filter) {
                results.push((CommandItem::Builtin(cmd), Some(indices), score));
            }
        }

        for agent_cmd in &self.agent_commands {
            let name = agent_cmd.name.trim_start_matches('/');
            if self.builtins.iter().any(|(b, _)| *b == name) {
                continue;
            }
            if filter.is_empty() {
                results.push((CommandItem::Agent(agent_cmd.clone()), None, 100));
            } else if let Some((indices, score)) = fuzzy_match(name, filter) {
                results.push((
                    CommandItem::Agent(agent_cmd.clone()),
                    Some(indices),
                    score + 10,
                ));
            }
        }

        if !filter.is_empty() {
            results.sort_by(|a, b| a.2.cmp(&b.2).then_with(|| a.0.name().cmp(b.0.name())));
        }

        results
            .into_iter()
            .map(|(item, indices, _)| (item, indices))
            .collect()
    }

    fn rows(&self) -> Vec<GenericDisplayRow> {
        self.filtered_items()
            .into_iter()
            .map(|(item, indices)| {
                let is_disabled = match &item {
                    CommandItem::Builtin(cmd) => self.readonly_mode && !cmd.allowed_in_readonly(),
                    CommandItem::Agent(_) => self.readonly_mode,
                };
                let disabled_reason = is_disabled.then(|| "read-only; use /takeover".to_string());
                let name = format!("/{}", item.name().trim_start_matches('/'));
                let shifted_indices = indices.map(|idxs| idxs.into_iter().map(|i| i + 1).collect());
                let category_tag = matches!(item, CommandItem::Agent(_)).then(|| "acp".to_string());
                GenericDisplayRow {
                    name,
                    match_indices: shifted_indices,
                    description: Some(item.description().to_string()),
                    category_tag,
                    disabled_reason,
                    is_disabled,
                    ..Default::default()
                }
            })
            .collect()
    }
}

impl WidgetRef for CommandPopup {
    fn render_ref(&self, area: Rect, buf: &mut Buffer) {
        let rows = self.rows();
        render_rows(
            area,
            buf,
            &rows,
            &self.state,
            MAX_POPUP_ROWS,
            "no matching commands",
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_builtin_and_agent_commands() {
        let mut popup = CommandPopup::new();
        popup.set_agent_commands(vec![AvailableCommandSummary {
            name: "review-pr".into(),
            description: "Review pull request".into(),
            input_hint: Some("<number>".into()),
        }]);
        popup.on_composer_text_change("/dif");
        assert_eq!(
            popup.selected_item(),
            Some(CommandItem::Builtin(SlashCommand::Diff))
        );
        popup.on_composer_text_change("/rev");
        assert!(matches!(popup.selected_item(), Some(CommandItem::Agent(_))));
    }
}
