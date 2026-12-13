//! Semantic Turn + Stage outline index for `RemoteSessionWidget`.
//!
//! Tracks every user turn and its ordered execution stages (prompt, thought, plan,
//! tool executions, file diffs, permissions, merged streaming responses, errors,
//! and checkpoints) alongside `history: Vec<Arc<dyn HistoryCell>>`, preserving clean
//! raw payloads for zero-loss Markdown/diff copying and fast TOC navigation.

use std::ops::Range;
use std::time::Duration;
use std::time::Instant;

use ra_proto::ToolCallDiffSummary;

use crate::exec_cell::ExecCell;
use crate::history_cell::sanitize_user_text;

/// High-level semantic category of a stage within a user turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StageKind {
    Prompt,
    Thought,
    Plan,
    ToolExec,
    Diff,
    Permission,
    Response,
    Error,
    Checkpoint,
}

impl StageKind {
    /// Compact Unicode glyph used in TOC side rail and outline modal.
    pub fn icon(self) -> &'static str {
        match self {
            Self::Prompt => "›",
            Self::Thought => "◦",
            Self::Plan => "▸",
            Self::ToolExec => "⚙",
            Self::Diff => "±",
            Self::Permission => "✓",
            Self::Response => "✦",
            Self::Error => "!",
            Self::Checkpoint => "⚑",
        }
    }

    /// Short display badge for sticky prompt headers and filter pills.
    pub fn short_name(self) -> &'static str {
        match self {
            Self::Prompt => "Prompt",
            Self::Thought => "Thought",
            Self::Plan => "Plan",
            Self::ToolExec => "Tools",
            Self::Diff => "Diff",
            Self::Permission => "Permission",
            Self::Response => "Answer",
            Self::Error => "Error",
            Self::Checkpoint => "Checkpoint",
        }
    }
}

/// Execution state of an individual stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageStatus {
    Running,
    Ok,
    Error,
    Warning,
}

/// Lifecycle state of a user turn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TurnOutlineStatus {
    Running,
    Completed,
    Interrupted,
    Failed,
}

/// Unformatted, clean copyable payload stored alongside each stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StageRawContent {
    Markdown(String),
    Plan(Vec<String>),
    ToolExec {
        command: String,
        output: String,
        exit_code: Option<i32>,
    },
    UnifiedDiff {
        files: Vec<String>,
        patch: String,
    },
    Plain(String),
}

/// A single semantic stage within a `TurnNode`, spanning one or more `history` cells.
#[derive(Debug, Clone)]
pub struct StageNode {
    pub kind: StageKind,
    pub label: String,
    pub cell_range: Range<usize>,
    pub status: StageStatus,
    pub raw_content: StageRawContent,
}

impl StageNode {
    /// Searchable haystack combining the stage label and key content fields.
    pub fn search_text(&self) -> String {
        match &self.raw_content {
            StageRawContent::Markdown(md) => {
                let snippet: String = md.chars().take(240).collect();
                format!("{} {snippet}", self.label)
            }
            StageRawContent::Plan(steps) => format!("{} {}", self.label, steps.join(" ")),
            StageRawContent::ToolExec { command, .. } => format!("{} {command}", self.label),
            StageRawContent::UnifiedDiff { files, .. } => {
                format!("{} {}", self.label, files.join(" "))
            }
            StageRawContent::Plain(text) => format!("{} {text}", self.label),
        }
    }

    /// Extract a clean copy payload `(label, text, is_markdown)` for this stage.
    pub fn copy_payload(&self, turn_number: usize) -> Option<(String, String, bool)> {
        match &self.raw_content {
            StageRawContent::Markdown(md) => {
                if md.trim().is_empty() {
                    return None;
                }
                let is_md = self.kind != StageKind::Prompt;
                let label = format!("Turn {turn_number} {}", self.kind.short_name());
                Some((label, md.clone(), is_md))
            }
            StageRawContent::Plan(steps) => {
                if steps.is_empty() {
                    return None;
                }
                let body = steps
                    .iter()
                    .map(|s| format!("- {s}"))
                    .collect::<Vec<_>>()
                    .join("\n");
                Some((format!("Turn {turn_number} Plan"), body, true))
            }
            StageRawContent::ToolExec {
                command,
                output,
                exit_code,
            } => {
                let mut text = format!("$ {command}");
                if let Some(code) = exit_code {
                    text.push_str(&format!("  # exit {code}"));
                }
                if !output.trim().is_empty() {
                    text.push('\n');
                    text.push_str(output.trim_end());
                }
                Some((format!("Turn {turn_number} Tool Output"), text, false))
            }
            StageRawContent::UnifiedDiff { patch, .. } => {
                if patch.trim().is_empty() {
                    return None;
                }
                Some((format!("Turn {turn_number} Diff"), patch.clone(), false))
            }
            StageRawContent::Plain(text) => {
                if text.trim().is_empty() {
                    return None;
                }
                Some((
                    format!("Turn {turn_number} {}", self.kind.short_name()),
                    text.clone(),
                    false,
                ))
            }
        }
    }
}

/// A single conversational turn (prompt + ordered execution stages).
#[derive(Debug, Clone)]
pub struct TurnNode {
    pub turn_number: usize,
    pub prompt_cell_index: usize,
    pub prompt_text: String,
    pub prompt_preview: String,
    pub cell_range: Range<usize>,
    pub stages: Vec<StageNode>,
    pub status: TurnOutlineStatus,
    pub checkpoint_sha: Option<String>,
    pub checkpoint_turn: Option<u32>,
    pub started_at: Option<Instant>,
    pub duration: Option<Duration>,
}

/// Metadata header included when exporting or copying a whole session as Markdown.
#[derive(Debug, Clone, Copy)]
pub struct SessionExportMeta<'a> {
    pub session_id: &'a str,
    pub host_alias: &'a str,
    pub workspace: &'a str,
    pub agent_id: &'a str,
    pub model: Option<&'a str>,
}

/// Append-only semantic outline synchronized with `RemoteSessionWidget::history`.
#[derive(Debug, Default, Clone)]
pub struct SessionOutline {
    pub turns: Vec<TurnNode>,
    /// Reverse lookup: `history` cell index -> `Some((turn_idx, Option<stage_idx>))`.
    cell_to_node: Vec<Option<(usize, Option<usize>)>>,
    /// Active streaming response stage being coalesced across `StreamController` ticks.
    active_response: Option<(usize, usize)>,
}

impl SessionOutline {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn clear(&mut self) {
        self.turns.clear();
        self.cell_to_node.clear();
        self.active_response = None;
    }

    pub fn turn_count(&self) -> usize {
        self.turns.len()
    }

    pub fn is_empty(&self) -> bool {
        self.turns.is_empty()
    }

    pub fn turn(&self, turn_idx: usize) -> Option<&TurnNode> {
        self.turns.get(turn_idx)
    }

    pub fn turn_by_number(&self, one_based: usize) -> Option<(usize, &TurnNode)> {
        if one_based == 0 {
            return None;
        }
        let idx = one_based - 1;
        self.turns.get(idx).map(|t| (idx, t))
    }

    pub fn latest_turn_index(&self) -> Option<usize> {
        self.turns.len().checked_sub(1)
    }

    /// Map a `history` cell index to `(turn_idx, Option<stage_idx>)`.
    /// Falls back to the nearest preceding cell that belongs to a turn if the exact cell
    /// is an unindexed notice/separator inside a turn.
    pub fn locate(&self, cell_index: usize) -> Option<(usize, Option<usize>)> {
        if let Some(Some(hit)) = self.cell_to_node.get(cell_index) {
            return Some(*hit);
        }
        // Scan backwards within cell_to_node for an enclosing turn
        let limit = cell_index.min(self.cell_to_node.len().saturating_sub(1));
        for idx in (0..=limit).rev() {
            if let Some(Some(hit)) = self.cell_to_node.get(idx) {
                return Some(*hit);
            }
        }
        None
    }

    /// Record a new user prompt turn at `prompt_cell_index`.
    pub fn start_turn(&mut self, prompt_cell_index: usize, prompt_text: String) -> usize {
        self.active_response = None;
        if let Some(prev) = self.turns.last_mut()
            && prev.status == TurnOutlineStatus::Running
        {
            prev.status = TurnOutlineStatus::Completed;
            if let Some(started) = prev.started_at {
                prev.duration = Some(started.elapsed());
            }
        }
        let turn_idx = self.turns.len();
        let turn_number = turn_idx + 1;
        let prompt_preview = single_line_preview(&prompt_text, 72);
        let stage = StageNode {
            kind: StageKind::Prompt,
            label: if prompt_preview.is_empty() {
                "Prompt".to_string()
            } else {
                format!("Prompt: {prompt_preview}")
            },
            cell_range: prompt_cell_index..prompt_cell_index.saturating_add(1),
            status: StageStatus::Ok,
            raw_content: StageRawContent::Markdown(prompt_text.clone()),
        };
        self.turns.push(TurnNode {
            turn_number,
            prompt_cell_index,
            prompt_text,
            prompt_preview,
            cell_range: prompt_cell_index..prompt_cell_index.saturating_add(1),
            stages: vec![stage],
            status: TurnOutlineStatus::Running,
            checkpoint_sha: None,
            checkpoint_turn: None,
            started_at: Some(Instant::now()),
            duration: None,
        });
        self.set_cell_mapping(prompt_cell_index, Some((turn_idx, Some(0))));
        turn_idx
    }

    /// Ensure an active turn exists before recording a stage (handles sessions where
    /// assistant events arrive before any `UserMessage` event).
    fn ensure_active_turn(&mut self, cell_index: usize) -> usize {
        if let Some(idx) = self.turns.len().checked_sub(1) {
            return idx;
        }
        let turn_idx = 0;
        self.turns.push(TurnNode {
            turn_number: 1,
            prompt_cell_index: cell_index,
            prompt_text: String::new(),
            prompt_preview: "(Session output)".to_string(),
            cell_range: cell_index..cell_index.saturating_add(1),
            stages: Vec::new(),
            status: TurnOutlineStatus::Running,
            checkpoint_sha: None,
            checkpoint_turn: None,
            started_at: Some(Instant::now()),
            duration: None,
        });
        turn_idx
    }

    /// Record a non-streaming stage occupying `cell_index..cell_index + 1`.
    pub fn push_stage(
        &mut self,
        cell_index: usize,
        kind: StageKind,
        label: String,
        status: StageStatus,
        raw_content: StageRawContent,
    ) -> (usize, usize) {
        if kind != StageKind::Response {
            self.active_response = None;
        }
        let turn_idx = self.ensure_active_turn(cell_index);
        let stage_idx = {
            let turn = &mut self.turns[turn_idx];
            turn.cell_range.end = turn.cell_range.end.max(cell_index.saturating_add(1));
            let s_idx = turn.stages.len();
            turn.stages.push(StageNode {
                kind,
                label,
                cell_range: cell_index..cell_index.saturating_add(1),
                status,
                raw_content,
            });
            s_idx
        };
        self.set_cell_mapping(cell_index, Some((turn_idx, Some(stage_idx))));
        (turn_idx, stage_idx)
    }

    /// Record or coalesce a committed streaming assistant Markdown cell.
    ///
    /// Consecutive `StreamController::on_commit_tick()` chunks within the same
    /// response burst merge into a single `StageKind::Response` node whose
    /// `cell_range` spans all continuation cells and whose `raw_content` holds the
    /// complete accumulated Markdown for that response burst.
    pub fn record_response_cell(&mut self, cell_index: usize, accumulated_markdown: &str) {
        let turn_idx = self.ensure_active_turn(cell_index);
        if let Some((active_turn, active_stage)) = self.active_response
            && active_turn == turn_idx
            && let Some(stage) = self
                .turns
                .get_mut(active_turn)
                .and_then(|t| t.stages.get_mut(active_stage))
        {
            stage.cell_range.end = stage.cell_range.end.max(cell_index.saturating_add(1));
            stage.raw_content = StageRawContent::Markdown(accumulated_markdown.to_string());
            stage.label = response_stage_label(accumulated_markdown);
            self.turns[active_turn].cell_range.end = self.turns[active_turn]
                .cell_range
                .end
                .max(cell_index.saturating_add(1));
            self.set_cell_mapping(cell_index, Some((active_turn, Some(active_stage))));
            return;
        }

        let label = response_stage_label(accumulated_markdown);
        let (t_idx, s_idx) = self.push_stage(
            cell_index,
            StageKind::Response,
            label,
            StageStatus::Running,
            StageRawContent::Markdown(accumulated_markdown.to_string()),
        );
        self.active_response = Some((t_idx, s_idx));
    }

    /// Finalize the in-flight streaming response stage with its complete Markdown source.
    pub fn finish_response_stage(&mut self, final_markdown: Option<&str>) {
        if let Some((t_idx, s_idx)) = self.active_response.take()
            && let Some(stage) = self
                .turns
                .get_mut(t_idx)
                .and_then(|t| t.stages.get_mut(s_idx))
        {
            stage.status = StageStatus::Ok;
            if let Some(md) = final_markdown
                && !md.is_empty()
            {
                stage.raw_content = StageRawContent::Markdown(md.to_string());
                stage.label = response_stage_label(md);
            }
        }
    }

    /// Mark an uncategorized cell (e.g. welcome card or system notice) in the reverse index.
    pub fn record_unindexed_cell(&mut self, cell_index: usize) {
        if self.cell_to_node.len() <= cell_index {
            self.cell_to_node.resize(cell_index + 1, None);
        }
        if let Some(turn_idx) = self.turns.len().checked_sub(1) {
            self.turns[turn_idx].cell_range.end = self.turns[turn_idx]
                .cell_range
                .end
                .max(cell_index.saturating_add(1));
            if self.cell_to_node[cell_index].is_none() {
                self.cell_to_node[cell_index] = Some((turn_idx, None));
            }
        }
    }

    /// Record a thought stage from flushed `active_thought`.
    pub fn record_thought(&mut self, cell_index: usize, thought: &str) {
        let chars = thought.trim().chars().count();
        let label = format!("Thought ({chars} chars)");
        self.push_stage(
            cell_index,
            StageKind::Thought,
            label,
            StageStatus::Ok,
            StageRawContent::Markdown(thought.trim().to_string()),
        );
    }

    /// Record a plan update stage.
    pub fn record_plan(&mut self, cell_index: usize, entries: &[String]) {
        let total = entries.len();
        let done = entries
            .iter()
            .filter(|e| {
                let t = e.trim();
                t.starts_with("[x] ") || t.starts_with("[X] ")
            })
            .count();
        let label = if done > 0 {
            format!("Plan ({done}/{total} done)")
        } else {
            format!(
                "Plan ({total} {})",
                if total == 1 { "step" } else { "steps" }
            )
        };
        self.push_stage(
            cell_index,
            StageKind::Plan,
            label,
            StageStatus::Ok,
            StageRawContent::Plan(entries.to_vec()),
        );
    }

    /// Record a flushed `ExecCell` stage with clean commands and output.
    pub(crate) fn record_exec_cell(&mut self, cell_index: usize, exec: &ExecCell) {
        let calls: Vec<_> = exec.iter_calls().collect();
        let mut commands = Vec::with_capacity(calls.len());
        let mut outputs = Vec::new();
        let mut last_exit: Option<i32> = None;
        let mut any_failed = false;

        for call in &calls {
            let cmd = call.command.join(" ");
            commands.push(cmd.clone());
            if let Some(out) = &call.output {
                last_exit = Some(out.exit_code);
                if out.exit_code != 0 {
                    any_failed = true;
                }
                let text = out.aggregated_text();
                if !text.trim().is_empty() {
                    if calls.len() > 1 {
                        outputs.push(format!("$ {cmd}\n{}", text.trim_end()));
                    } else {
                        outputs.push(text.trim_end().to_string());
                    }
                }
            }
        }

        let label = if calls.len() == 1 {
            let first = single_line_preview(&commands[0], 34);
            match last_exit {
                Some(code) => format!("Ran {first} (exit {code})"),
                None => format!("Tool: {first}"),
            }
        } else {
            let suffix = if any_failed { " · failed" } else { "" };
            format!("Tools ({} calls{suffix})", calls.len())
        };

        let status = if any_failed {
            StageStatus::Error
        } else {
            StageStatus::Ok
        };

        self.push_stage(
            cell_index,
            StageKind::ToolExec,
            label,
            status,
            StageRawContent::ToolExec {
                command: commands.join(" && "),
                output: outputs.join("\n\n"),
                exit_code: last_exit,
            },
        );
    }

    /// Record a `ToolCallDiff` stage with clean unified diff text.
    pub fn record_diff(&mut self, cell_index: usize, diffs: &[ToolCallDiffSummary]) {
        let mut files = Vec::with_capacity(diffs.len());
        let mut patches = Vec::with_capacity(diffs.len());
        let mut total_added = 0usize;
        let mut total_removed = 0usize;

        for diff in diffs {
            files.push(diff.path.clone());
            let unified = build_clean_unified_diff(diff);
            for line in unified.lines() {
                if line.starts_with('+') && !line.starts_with("+++") {
                    total_added += 1;
                } else if line.starts_with('-') && !line.starts_with("---") {
                    total_removed += 1;
                }
            }
            patches.push(unified);
        }

        let file_summary = if files.len() == 1 {
            short_path_tail(&files[0], 26)
        } else {
            format!("{} files", files.len())
        };
        let label = if total_added > 0 || total_removed > 0 {
            format!("Diff: {file_summary} (+{total_added} -{total_removed})")
        } else {
            format!("Diff: {file_summary}")
        };

        self.push_stage(
            cell_index,
            StageKind::Diff,
            label,
            StageStatus::Ok,
            StageRawContent::UnifiedDiff {
                files,
                patch: patches.join("\n"),
            },
        );
    }

    /// Record a checkpoint marker and attach metadata to the active turn.
    pub fn record_checkpoint(&mut self, cell_index: usize, turn_number: u32, commit_sha: &str) {
        let short_sha = &commit_sha[..commit_sha.len().min(7)];
        let turn_idx = self.ensure_active_turn(cell_index);
        self.turns[turn_idx].checkpoint_sha = Some(commit_sha.to_string());
        self.turns[turn_idx].checkpoint_turn = Some(turn_number);
        let label = format!("Checkpoint #{turn_number} ({short_sha})");
        self.push_stage(
            cell_index,
            StageKind::Checkpoint,
            label.clone(),
            StageStatus::Ok,
            StageRawContent::Plain(label),
        );
    }

    /// Record a permission resolution stage.
    pub fn record_permission(&mut self, cell_index: usize, approved: bool, summary: String) {
        let status = if approved {
            StageStatus::Ok
        } else {
            StageStatus::Warning
        };
        let label = format!("Permission: {summary}");
        self.push_stage(
            cell_index,
            StageKind::Permission,
            label,
            status,
            StageRawContent::Plain(summary),
        );
    }

    /// Record an error or warning notice stage.
    pub fn record_error_or_warning(&mut self, cell_index: usize, is_error: bool, message: String) {
        let status = if is_error {
            StageStatus::Error
        } else {
            StageStatus::Warning
        };
        let prefix = if is_error { "Error" } else { "Warning" };
        let preview = single_line_preview(&message, 36);
        let label = format!("{prefix}: {preview}");
        self.push_stage(
            cell_index,
            StageKind::Error,
            label,
            status,
            StageRawContent::Plain(message),
        );
    }

    /// Mark the active turn as completed / interrupted / failed.
    pub fn complete_active_turn(&mut self, stop_reason: &str) {
        self.finish_response_stage(None);
        if let Some(turn) = self.turns.last_mut() {
            let norm = stop_reason.trim().to_ascii_lowercase();
            turn.status = if norm.contains("cancel") || norm.contains("interrupt") {
                TurnOutlineStatus::Interrupted
            } else if norm.contains("error") || norm.contains("fail") {
                TurnOutlineStatus::Failed
            } else {
                TurnOutlineStatus::Completed
            };
            if let Some(started) = turn.started_at {
                turn.duration = Some(started.elapsed());
            }
        }
    }

    /// Find the previous turn index relative to `current_cell`.
    pub fn prev_turn_index(&self, current_cell: Option<usize>) -> Option<usize> {
        if self.turns.is_empty() {
            return None;
        }
        let Some(cell) = current_cell else {
            return Some(self.turns.len() - 1);
        };
        // Find the last turn whose prompt_cell_index is strictly before `cell`
        if let Some(idx) = self.turns.iter().rposition(|t| t.prompt_cell_index < cell) {
            return Some(idx);
        }
        Some(0)
    }

    /// Find the next turn index relative to `current_cell`.
    pub fn next_turn_index(&self, current_cell: Option<usize>) -> Option<usize> {
        if self.turns.is_empty() {
            return None;
        }
        let Some(cell) = current_cell else {
            return Some(self.turns.len() - 1);
        };
        if let Some(idx) = self.turns.iter().position(|t| t.prompt_cell_index > cell) {
            return Some(idx);
        }
        Some(self.turns.len() - 1)
    }

    /// Flat list of all `(turn_idx, stage_idx, &StageNode)` in chronological order.
    pub fn all_stages(&self) -> Vec<(usize, usize, &StageNode)> {
        let mut out = Vec::new();
        for (t_idx, turn) in self.turns.iter().enumerate() {
            for (s_idx, stage) in turn.stages.iter().enumerate() {
                out.push((t_idx, s_idx, stage));
            }
        }
        out
    }

    /// Find the previous stage relative to `current_cell`.
    pub fn prev_stage(&self, current_cell: Option<usize>) -> Option<(usize, usize)> {
        let stages = self.all_stages();
        if stages.is_empty() {
            return None;
        }
        let Some(cell) = current_cell else {
            let &(t, s, _) = stages.last()?;
            return Some((t, s));
        };
        if let Some(&(t, s, _)) = stages
            .iter()
            .rev()
            .find(|(_, _, st)| st.cell_range.start < cell)
        {
            return Some((t, s));
        }
        let &(t, s, _) = stages.first()?;
        Some((t, s))
    }

    /// Find the next stage relative to `current_cell`.
    pub fn next_stage(&self, current_cell: Option<usize>) -> Option<(usize, usize)> {
        let stages = self.all_stages();
        if stages.is_empty() {
            return None;
        }
        let Some(cell) = current_cell else {
            let &(t, s, _) = stages.last()?;
            return Some((t, s));
        };
        if let Some(&(t, s, _)) = stages.iter().find(|(_, _, st)| st.cell_range.start > cell) {
            return Some((t, s));
        }
        let &(t, s, _) = stages.last()?;
        Some((t, s))
    }

    /// Return the merged clean Markdown of all `Response` stages in `turn_idx`.
    /// Fixes stream fragmentation across tool-interrupted responses within one turn.
    pub fn turn_response_markdown(&self, turn_idx: usize) -> Option<String> {
        let turn = self.turns.get(turn_idx)?;
        let parts: Vec<&str> = turn
            .stages
            .iter()
            .filter(|s| s.kind == StageKind::Response)
            .filter_map(|s| match &s.raw_content {
                StageRawContent::Markdown(md) if !md.trim().is_empty() => Some(md.trim()),
                _ => None,
            })
            .collect();
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("\n\n"))
        }
    }

    /// Return the combined clean unified diff patch for all `Diff` stages in `turn_idx`.
    pub fn turn_diff_patch(&self, turn_idx: usize) -> Option<String> {
        let turn = self.turns.get(turn_idx)?;
        let patches: Vec<&str> = turn
            .stages
            .iter()
            .filter(|s| s.kind == StageKind::Diff)
            .filter_map(|s| match &s.raw_content {
                StageRawContent::UnifiedDiff { patch, .. } if !patch.trim().is_empty() => {
                    Some(patch.trim_end())
                }
                _ => None,
            })
            .collect();
        if patches.is_empty() {
            None
        } else {
            Some(patches.join("\n\n"))
        }
    }

    /// Return the latest non-empty response Markdown across turns (scanning backwards).
    pub fn latest_response_markdown(&self) -> Option<(usize, String)> {
        for idx in (0..self.turns.len()).rev() {
            if let Some(md) = self.turn_response_markdown(idx) {
                return Some((idx, md));
            }
        }
        None
    }

    /// Format a single turn as clean Markdown (`full_trace = false` for Q&A, `true` for full trace).
    pub fn format_turn_markdown(&self, turn_idx: usize, full_trace: bool) -> Option<String> {
        let turn = self.turns.get(turn_idx)?;
        let mut out = String::new();
        out.push_str(&format!("# Turn {}\n\n", turn.turn_number));

        if !turn.prompt_text.trim().is_empty() {
            out.push_str("## Prompt\n\n");
            out.push_str(turn.prompt_text.trim_end());
            out.push_str("\n\n");
        }

        if !full_trace {
            if let Some(answer) = self.turn_response_markdown(turn_idx) {
                out.push_str("## Response\n\n");
                out.push_str(&answer);
                out.push('\n');
            }
            return Some(out.trim_end().to_string());
        }

        for stage in &turn.stages {
            match stage.kind {
                StageKind::Prompt => {}
                StageKind::Thought => {
                    if let StageRawContent::Markdown(md) = &stage.raw_content
                        && !md.trim().is_empty()
                    {
                        out.push_str("### Thought\n\n");
                        for line in md.trim().lines() {
                            out.push_str("> ");
                            out.push_str(line);
                            out.push('\n');
                        }
                        out.push('\n');
                    }
                }
                StageKind::Plan => {
                    if let StageRawContent::Plan(steps) = &stage.raw_content
                        && !steps.is_empty()
                    {
                        out.push_str("### Plan\n\n");
                        for step in steps {
                            out.push_str("- ");
                            out.push_str(step);
                            out.push('\n');
                        }
                        out.push('\n');
                    }
                }
                StageKind::ToolExec => {
                    if let StageRawContent::ToolExec {
                        command,
                        output,
                        exit_code,
                    } = &stage.raw_content
                    {
                        let exit_suffix = exit_code
                            .map(|c| format!(" (exit {c})"))
                            .unwrap_or_default();
                        out.push_str(&format!("### Tool: `{command}`{exit_suffix}\n\n"));
                        if !output.trim().is_empty() {
                            out.push_str("```text\n");
                            out.push_str(output.trim_end());
                            out.push_str("\n```\n\n");
                        }
                    }
                }
                StageKind::Diff => {
                    if let StageRawContent::UnifiedDiff { files, patch } = &stage.raw_content {
                        out.push_str(&format!("### Diff ({})\n\n", files.join(", ")));
                        if !patch.trim().is_empty() {
                            out.push_str("```diff\n");
                            out.push_str(patch.trim_end());
                            out.push_str("\n```\n\n");
                        }
                    }
                }
                StageKind::Permission => {
                    if let StageRawContent::Plain(msg) = &stage.raw_content {
                        out.push_str(&format!("- **Permission**: {msg}\n\n"));
                    }
                }
                StageKind::Response => {
                    if let StageRawContent::Markdown(md) = &stage.raw_content
                        && !md.trim().is_empty()
                    {
                        out.push_str("## Response\n\n");
                        out.push_str(md.trim());
                        out.push_str("\n\n");
                    }
                }
                StageKind::Error => {
                    if let StageRawContent::Plain(msg) = &stage.raw_content {
                        out.push_str(&format!("> **Notice**: {msg}\n\n"));
                    }
                }
                StageKind::Checkpoint => {
                    if let StageRawContent::Plain(msg) = &stage.raw_content {
                        out.push_str(&format!("- **{msg}**\n\n"));
                    }
                }
            }
        }

        Some(out.trim_end().to_string())
    }

    /// Format the entire session transcript as a clean, standalone Markdown document.
    pub fn format_session_markdown(
        &self,
        meta: &SessionExportMeta<'_>,
        full_trace: bool,
    ) -> String {
        let mut out = String::new();
        out.push_str("# Remote Agents Session Transcript\n\n");
        out.push_str(&format!("- **Session**: `{}`\n", meta.session_id));
        out.push_str(&format!("- **Host**: `{}`\n", meta.host_alias));
        out.push_str(&format!("- **Workspace**: `{}`\n", meta.workspace));
        let agent_model = match meta.model {
            Some(m) if !m.is_empty() => format!("{} ({m})", meta.agent_id),
            _ => meta.agent_id.to_string(),
        };
        out.push_str(&format!("- **Agent**: `{agent_model}`\n"));
        out.push_str(&format!(
            "- **Turns**: {} ({})\n",
            self.turns.len(),
            if full_trace { "Full Trace" } else { "Q&A" }
        ));

        for idx in 0..self.turns.len() {
            if let Some(turn_md) = self.format_turn_markdown(idx, full_trace) {
                out.push_str("\n---\n\n");
                out.push_str(&turn_md);
                out.push('\n');
            }
        }
        out
    }

    fn set_cell_mapping(&mut self, cell_index: usize, value: Option<(usize, Option<usize>)>) {
        if self.cell_to_node.len() <= cell_index {
            self.cell_to_node.resize(cell_index + 1, None);
        }
        self.cell_to_node[cell_index] = value;
    }
}

/// Sanitize and collapse a string into a single-line preview capped at `max_chars`.
pub fn single_line_preview(text: &str, max_chars: usize) -> String {
    let prefix: String = text
        .chars()
        .take(max_chars.saturating_mul(4).max(128))
        .collect();
    let cleaned = sanitize_user_text(prefix.into())
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let mut chars = cleaned.chars();
    let truncated: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let trimmed: String = truncated
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{trimmed}…")
    } else {
        truncated
    }
}

fn response_stage_label(markdown: &str) -> String {
    let preview = single_line_preview(markdown, 34);
    if preview.is_empty() {
        "Answer".to_string()
    } else {
        format!("Answer: {preview}")
    }
}

fn short_path_tail(path: &str, max_chars: usize) -> String {
    if path.chars().count() <= max_chars {
        return path.to_string();
    }
    if let Some(name) = std::path::Path::new(path)
        .file_name()
        .and_then(|n| n.to_str())
        && name.chars().count() <= max_chars
    {
        return name.to_string();
    }
    single_line_preview(path, max_chars)
}

fn build_clean_unified_diff(diff: &ToolCallDiffSummary) -> String {
    if let Some(patch) = &diff.patch
        && !patch.trim().is_empty()
    {
        if patch.contains("--- ") && patch.contains("+++ ") {
            return patch.clone();
        }
        return format!("--- a/{}\n+++ b/{}\n{}", diff.path, diff.path, patch);
    }
    let old = diff.old_text.as_deref().unwrap_or("");
    let new = diff.new_text.as_deref().unwrap_or("");
    let raw = diffy::create_patch(old, new).to_string();
    let mut lines = raw.lines();
    let first = lines.next().unwrap_or("");
    let second = lines.next().unwrap_or("");
    if first.starts_with("--- ") && second.starts_with("+++ ") {
        let rest: Vec<&str> = lines.collect();
        format!(
            "--- a/{}\n+++ b/{}\n{}",
            diff.path,
            diff.path,
            rest.join("\n")
        )
    } else {
        format!("--- a/{}\n+++ b/{}\n{raw}", diff.path, diff.path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_streaming_response_cells_and_formats_clean_markdown() {
        let mut outline = SessionOutline::new();
        outline.record_unindexed_cell(0); // welcome card
        outline.start_turn(1, "Fix teleport remote isolation".into());
        outline.record_thought(2, "Checking `teleport.rs` carefully.");
        outline.record_plan(3, &["[x] Inspect client".into(), "[ ] Patch bridge".into()]);
        outline.record_diff(
            4,
            &[ToolCallDiffSummary {
                path: "crates/ra-cli/src/teleport.rs".into(),
                old_text: Some("let x = 1;\n".into()),
                new_text: Some("let x = 2;\nlet y = 3;\n".into()),
                patch: None,
            }],
        );
        // Simulate 3 stream-continuation cells belonging to one response burst
        outline.record_response_cell(5, "First paragraph.");
        outline.record_response_cell(6, "First paragraph.\n\nSecond paragraph.");
        outline.finish_response_stage(Some("First paragraph.\n\nSecond paragraph.\n\nDone."));
        // Simulate a tool call interrupting the turn followed by a second response burst
        outline.record_checkpoint(7, 1, "abcdef1234567");
        outline.record_response_cell(8, "Final verification passed.");
        outline.finish_response_stage(Some("Final verification passed."));
        outline.complete_active_turn("end_turn");

        assert_eq!(outline.turn_count(), 1);
        let turn = outline.turn(0).unwrap();
        assert_eq!(turn.turn_number, 1);
        assert_eq!(turn.checkpoint_turn, Some(1));
        assert_eq!(turn.checkpoint_sha.as_deref(), Some("abcdef1234567"));
        assert_eq!(turn.status, TurnOutlineStatus::Completed);

        // Cells 5 and 6 coalesced into a single Response stage
        let first_resp = turn
            .stages
            .iter()
            .find(|s| s.kind == StageKind::Response)
            .unwrap();
        assert_eq!(first_resp.cell_range, 5..7);
        assert_eq!(outline.locate(5), outline.locate(6));

        // Merged response markdown spans BOTH bursts (tool-interrupted fragmentation fixed!)
        let merged = outline.turn_response_markdown(0).unwrap();
        assert!(merged.contains("First paragraph."));
        assert!(merged.contains("Second paragraph."));
        assert!(merged.contains("Final verification passed."));

        // Clean unified diff extraction
        let patch = outline.turn_diff_patch(0).unwrap();
        assert!(patch.contains("--- a/crates/ra-cli/src/teleport.rs"));
        assert!(patch.contains("+let x = 2;"));

        // Q&A vs Full Trace Markdown
        let qa = outline.format_turn_markdown(0, false).unwrap();
        assert!(qa.contains("## Prompt"));
        assert!(qa.contains("## Response"));
        assert!(!qa.contains("### Thought"));

        let full = outline.format_turn_markdown(0, true).unwrap();
        assert!(full.contains("### Thought"));
        assert!(full.contains("### Plan"));
        assert!(full.contains("### Diff (crates/ra-cli/src/teleport.rs)"));
        assert!(full.contains("```diff"));

        // Whole-session Markdown export
        let meta = SessionExportMeta {
            session_id: "11111111-2222-3333-4444-555555555555",
            host_alias: "prod-box",
            workspace: "/srv/repo",
            agent_id: "claude",
            model: Some("claude-opus"),
        };
        let doc = outline.format_session_markdown(&meta, false);
        assert!(doc.contains("# Remote Agents Session Transcript"));
        assert!(doc.contains("prod-box"));
        assert!(doc.contains("claude (claude-opus)"));
        assert!(doc.contains("Fix teleport remote isolation"));
    }

    #[test]
    fn prev_and_next_navigation_across_turns_and_stages() {
        let mut outline = SessionOutline::new();
        outline.start_turn(0, "First prompt".into());
        outline.record_thought(1, "Thinking 1");
        outline.record_response_cell(2, "Answer 1");
        outline.finish_response_stage(Some("Answer 1"));

        outline.start_turn(3, "Second prompt".into());
        outline.record_response_cell(4, "Answer 2");
        outline.finish_response_stage(Some("Answer 2"));

        assert_eq!(outline.prev_turn_index(Some(4)), Some(1));
        assert_eq!(outline.prev_turn_index(Some(3)), Some(0));
        assert_eq!(outline.next_turn_index(Some(0)), Some(1));
        assert_eq!(outline.next_turn_index(Some(3)), Some(1));

        assert_eq!(outline.prev_stage(Some(4)), Some((1, 0)));
        assert_eq!(outline.prev_stage(Some(3)), Some((0, 2)));
        assert_eq!(outline.next_stage(Some(0)), Some((0, 1)));
        assert_eq!(outline.next_stage(Some(2)), Some((1, 0)));
    }
}
