//! Remote Git diff formatter leveraging Codex's `diff_render` engine.

use crate::diff_model::FileChange;
use crate::diff_render::create_diff_summary;
use crate::shims::codex_utils_absolute_path::AbsolutePathBuf;
use ra_proto::RemoteGitDiffSummary;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use std::collections::HashMap;
use std::path::PathBuf;

/// Convert a `RemoteGitDiffSummary` fetched over SSH into Codex syntax-highlighted diff lines.
pub fn render_remote_git_diff_lines(
    summary: &RemoteGitDiffSummary,
    workspace_cwd: &str,
    width: usize,
) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let branch_lbl = summary.branch.as_deref().unwrap_or("HEAD");
    lines.push(Line::from(vec![
        Span::styled(
            format!(" Git Diff ({branch_lbl}) "),
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" · {} file(s) changed, ", summary.changed_files)),
        Span::styled(
            format!("+{}", summary.added),
            Style::default().fg(Color::Green),
        ),
        Span::raw(" / "),
        Span::styled(
            format!("-{}", summary.removed),
            Style::default().fg(Color::Red),
        ),
    ]));
    lines.push(Line::from(""));

    if summary.files.is_empty() {
        lines.push(Line::from(Span::styled(
            "Working tree clean — no modified or untracked files.",
            Style::default().fg(Color::DarkGray),
        )));
        return lines;
    }

    let mut changes: HashMap<PathBuf, FileChange> = HashMap::new();
    for file in &summary.files {
        let change = if file.status == "D" {
            FileChange::Delete {
                content: file.unified_diff.clone(),
            }
        } else {
            FileChange::Update {
                unified_diff: file.unified_diff.clone(),
                move_path: None,
            }
        };
        changes.insert(PathBuf::from(&file.path), change);
    }

    let cwd = AbsolutePathBuf::from_absolute_path(workspace_cwd)
        .unwrap_or_else(|_| AbsolutePathBuf::from_absolute_path("/").expect("root"));
    lines.extend(create_diff_summary(&changes, &cwd, width.max(20)));
    lines
}
