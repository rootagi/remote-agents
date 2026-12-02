//! Translates `ra_proto::NormalizedSessionEvent` into Codex `HistoryCell`s,
//! `ExecCell`s, `StreamController` updates, diff summaries, and telemetry updates.

use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;
use std::time::Instant;

use ra_proto::AttachmentRole;
use ra_proto::NormalizedSessionEvent;
use ra_proto::SessionConfigOptionSummary;
use ra_proto::SessionStatus;
use ra_proto::ToolCallDiffSummary;
use ra_proto::ToolCallKindLite;
use ra_proto::ToolCallStatusLite;
use ratatui::style::Color;
use ratatui::style::Modifier;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;

use crate::bottom_pane::PendingPermissionRequest;
use crate::codex_app_server_protocol::CommandExecutionSource;
use crate::codex_protocol::parse_command::ParsedCommand;
use crate::codex_protocol::plan_tool::PlanItemArg;
use crate::codex_protocol::plan_tool::StepStatus;
use crate::codex_protocol::plan_tool::UpdatePlanArgs;
use crate::diff_model::FileChange;
use crate::diff_render::create_diff_summary;
use crate::exec_cell::CommandOutput;
use crate::exec_cell::ExecCall;
use crate::exec_cell::ExecCell;
use crate::history_cell::HistoryCell;
use crate::history_cell::PlainHistoryCell;
use crate::history_cell::new_error_event;
use crate::history_cell::new_info_event;
use crate::history_cell::new_plan_update;
use crate::history_cell::new_user_prompt;
use crate::history_cell::new_warning_event;
use crate::shims::codex_utils_absolute_path::AbsolutePathBuf;
use crate::style::accent_color;
use crate::style::secondary_text_style;

/// Build a Codex `ParsedCommand` classification from an ACP `ToolCallKindLite` + title.
pub(crate) fn classify_tool_call(
    kind: Option<&ToolCallKindLite>,
    title: &str,
    locations: &[String],
) -> Vec<ParsedCommand> {
    let first_loc = locations.first().cloned();
    let lower = title.trim().to_ascii_lowercase();
    let is_list_files = lower.starts_with("list files")
        || lower.starts_with("list_dir")
        || lower.starts_with("list directory")
        || lower.starts_with("find_files")
        || lower == "ls"
        || lower.starts_with("ls ");

    if is_list_files {
        let inferred_path = first_loc.or_else(|| extract_quoted_path(title));
        return vec![ParsedCommand::ListFiles {
            cmd: title.to_string(),
            path: inferred_path,
        }];
    }

    match kind {
        Some(ToolCallKindLite::Read) => {
            let path = first_loc.unwrap_or_else(|| title.to_string());
            let name = Path::new(&path)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| title.to_string());
            vec![ParsedCommand::Read {
                cmd: title.to_string(),
                name,
                path: PathBuf::from(path),
            }]
        }
        Some(ToolCallKindLite::Search) => vec![ParsedCommand::Search {
            cmd: title.to_string(),
            query: Some(title.to_string()),
            path: first_loc,
        }],
        _ => vec![ParsedCommand::Unknown {
            cmd: title.to_string(),
        }],
    }
}

fn extract_quoted_path(title: &str) -> Option<String> {
    for quote in ['\'', '"', '`'] {
        if let Some(start) = title.find(quote)
            && let Some(end) = title[start + 1..].find(quote)
        {
            let candidate = title[start + 1..start + 1 + end].trim();
            if !candidate.is_empty() {
                return Some(candidate.to_string());
            }
        }
    }
    None
}

/// Build an initial active Codex `ExecCell` for a remote tool call.
pub(crate) fn build_exec_call(
    call_id: String,
    title: String,
    kind: Option<&ToolCallKindLite>,
    locations: &[String],
) -> ExecCall {
    let parsed = classify_tool_call(kind, &title, locations);
    ExecCall {
        call_id,
        command: vec![title],
        parsed,
        output: None,
        source: CommandExecutionSource::Agent,
        start_time: Some(Instant::now()),
        duration: None,
        interaction_input: None,
    }
}

/// Convert `ToolCallDiffSummary` entries into a Codex syntax-highlighted diff cell.
pub(crate) fn build_tool_diff_cell(
    diffs: &[ToolCallDiffSummary],
    workspace_cwd: &str,
    width: usize,
) -> Box<dyn HistoryCell> {
    let mut changes: HashMap<PathBuf, FileChange> = HashMap::new();
    for diff in diffs {
        let unified = if let Some(patch) = &diff.patch {
            patch.clone()
        } else {
            let old = diff.old_text.as_deref().unwrap_or("");
            let new = diff.new_text.as_deref().unwrap_or("");
            diffy::create_patch(old, new).to_string()
        };
        let change = if diff.new_text.is_none() && diff.patch.is_none() && diff.old_text.is_some() {
            FileChange::Delete {
                content: diff.old_text.clone().unwrap_or_default(),
            }
        } else if diff.old_text.is_none() && diff.patch.is_none() {
            FileChange::Add {
                content: diff.new_text.clone().unwrap_or_default(),
            }
        } else {
            FileChange::Update {
                unified_diff: unified,
                move_path: None,
            }
        };
        changes.insert(PathBuf::from(&diff.path), change);
    }

    let cwd = AbsolutePathBuf::from_absolute_path(workspace_cwd)
        .unwrap_or_else(|_| AbsolutePathBuf::from_absolute_path("/").expect("root"));
    let lines = create_diff_summary(&changes, &cwd, width.max(20));
    Box::new(PlainHistoryCell::new(lines))
}

/// Build a dimmed/italic Markdown-rendered reasoning / thought history cell.
pub(crate) fn build_thought_cell(text: &str) -> Box<dyn HistoryCell> {
    let trimmed = text.trim();
    if trimmed.is_empty() {
        return Box::new(PlainHistoryCell::new(vec![
            Line::from("  ◦ …").style(secondary_text_style().italic()),
        ]));
    }
    let rendered = crate::markdown_render::render_markdown_text(trimmed);
    let base_style = secondary_text_style().italic();
    let mut lines = Vec::new();
    let mut first_emitted = false;
    for md_line in rendered.lines {
        let is_blank = md_line.spans.iter().all(|s| s.content.trim().is_empty());
        if !first_emitted && is_blank {
            continue;
        }
        let prefix = if !first_emitted {
            first_emitted = true;
            "  ◦ "
        } else {
            "    "
        };
        let mut spans = vec![Span::styled(prefix, secondary_text_style())];
        for span in md_line.spans {
            let style = base_style
                .patch(span.style)
                .add_modifier(Modifier::ITALIC | Modifier::DIM);
            spans.push(Span::styled(span.content.into_owned(), style));
        }
        lines.push(Line::from(spans));
    }
    if lines.is_empty() {
        lines.push(Line::from("  ◦ …").style(base_style));
    }
    Box::new(PlainHistoryCell::new(lines))
}

/// Build a Codex-styled session welcome header card replacing the bare attachment pill.
pub(crate) fn build_session_welcome_cell(
    agent_id: &str,
    model: Option<&str>,
    host_alias: &str,
    workspace: &str,
    upstream_session_id: &str,
    execution_mode_label: Option<&str>,
) -> Box<dyn HistoryCell> {
    let border = secondary_text_style();
    let label_style = secondary_text_style();
    let value_style = Style::default().fg(Color::White);
    let short_id = &upstream_session_id[..upstream_session_id.len().min(12)];
    let agent_model = match model {
        Some(m) if !m.is_empty() => format!("{agent_id} · {m}"),
        _ => agent_id.to_string(),
    };
    let mut lines = vec![
        Line::from(vec![
            Span::styled("╭─ ", border),
            Span::styled(
                format!("remote-agents v{}", env!("CARGO_PKG_VERSION")),
                Style::default()
                    .fg(accent_color())
                    .add_modifier(Modifier::BOLD),
            ),
            Span::styled(format!(" ({short_id})"), border),
        ]),
        Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("agent:     ", label_style),
            Span::styled(agent_model, value_style.add_modifier(Modifier::BOLD)),
        ]),
    ];
    if let Some(mode_label) = execution_mode_label
        && !mode_label.is_empty()
    {
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("mode:      ", label_style),
            Span::styled(
                mode_label.to_string(),
                Style::default()
                    .fg(accent_color())
                    .add_modifier(Modifier::BOLD),
            ),
        ]));
    }
    lines.extend([
        Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("host:      ", label_style),
            Span::styled(host_alias.to_string(), Style::default().fg(Color::Cyan)),
        ]),
        Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("directory: ", label_style),
            Span::styled(workspace.to_string(), value_style),
        ]),
        Line::from(vec![
            Span::styled("╰─ ", border),
            Span::styled(
                "/model switch · /usage telemetry · /diff git · drag text to copy",
                secondary_text_style(),
            ),
        ]),
    ]);
    Box::new(PlainHistoryCell::new(lines))
}

/// Format token counts compactly (e.g. `12.4k`, `1.2M`, `842`).
fn format_tokens_compact(tokens: u64) -> String {
    if tokens >= 1_000_000 {
        format!("{:.2}M", tokens as f64 / 1_000_000.0)
    } else if tokens >= 1_000 {
        format!("{:.1}k", tokens as f64 / 1_000.0)
    } else {
        tokens.to_string()
    }
}

/// Build a Codex-styled `/usage` card cell showing model, effort, context progress bar,
/// token breakdown, cost/rate limits, and remote session metadata.
pub(crate) fn build_usage_card_cell(
    telemetry: &crate::remote_header::RemoteTelemetry,
    config_options: &[SessionConfigOptionSummary],
    last_seq: u64,
) -> Box<dyn HistoryCell> {
    let border = secondary_text_style();
    let label_style = secondary_text_style();

    let model_name = telemetry
        .active_model
        .as_deref()
        .or_else(|| {
            config_options
                .iter()
                .find(|o| o.category.as_deref() == Some("model") || o.config_id == "model")
                .map(|o| o.current_value.as_str())
        })
        .unwrap_or(telemetry.agent_id.as_str());

    let effort = telemetry.reasoning_effort.as_deref().or_else(|| {
        config_options
            .iter()
            .find(|o| {
                o.category.as_deref() == Some("thought_level")
                    || o.config_id == "reasoning_effort"
                    || o.config_id == "effort"
            })
            .map(|o| o.current_value.as_str())
    });

    let model_display = match effort {
        Some(e) if !e.is_empty() => format!("{model_name} (reasoning: {e})"),
        _ => model_name.to_string(),
    };

    let mut lines = vec![
        Line::from(vec![
            Span::styled("╭─ ", border),
            Span::styled(
                "Usage & Telemetry",
                Style::default()
                    .fg(accent_color())
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
        Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("Model:      ", label_style),
            Span::styled(
                model_display,
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
        ]),
    ];

    if let Some(mode) = &telemetry.current_mode {
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("Mode:       ", label_style),
            Span::raw(mode.clone()),
        ]));
    }

    match (telemetry.used_tokens, telemetry.context_size) {
        (Some(used), Some(size)) if size > 0 => {
            let pct = (used as f64 / size as f64 * 100.0).clamp(0.0, 100.0);
            let bar_width = 20usize;
            let filled = ((pct / 100.0) * bar_width as f64).round() as usize;
            let filled = filled.min(bar_width);
            let bar_filled = "█".repeat(filled);
            let bar_empty = "░".repeat(bar_width - filled);
            let bar_color = if pct >= 85.0 {
                Color::Yellow
            } else {
                accent_color()
            };
            lines.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled("Context:    ", label_style),
                Span::styled("[", border),
                Span::styled(bar_filled, Style::default().fg(bar_color)),
                Span::styled(bar_empty, border),
                Span::styled("] ", border),
                Span::styled(
                    format!(
                        "{pct:.0}% ({} / {} tokens)",
                        format_tokens_compact(used),
                        format_tokens_compact(size)
                    ),
                    Style::default().fg(Color::White),
                ),
            ]));
        }
        (Some(used), _) if used > 0 => {
            lines.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled("Tokens:     ", label_style),
                Span::raw(format!("{} used", format_tokens_compact(used))),
            ]));
        }
        _ => {
            lines.push(Line::from(vec![
                Span::styled("│ ", border),
                Span::styled("Context:    ", label_style),
                Span::styled("not yet reported by agent", label_style),
            ]));
        }
    }

    let mut breakdown = Vec::new();
    if let Some(inp) = telemetry.input_tokens {
        breakdown.push(format!("in {}", format_tokens_compact(inp)));
    }
    if let Some(cached) = telemetry.cached_input_tokens
        && cached > 0
    {
        breakdown.push(format!("cached {}", format_tokens_compact(cached)));
    }
    if let Some(out) = telemetry.output_tokens {
        breakdown.push(format!("out {}", format_tokens_compact(out)));
    }
    if let Some(reasoning) = telemetry.reasoning_tokens
        && reasoning > 0
    {
        breakdown.push(format!("reasoning {}", format_tokens_compact(reasoning)));
    }
    if !breakdown.is_empty() {
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("Breakdown:  ", label_style),
            Span::raw(breakdown.join(" · ")),
        ]));
    }

    if let Some(amount) = &telemetry.cost_amount {
        let cur = telemetry.cost_currency.as_deref().unwrap_or("USD");
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("Cost:       ", label_style),
            Span::raw(format!("{amount} {cur}")),
        ]));
    }

    if let Some(rl) = &telemetry.rate_limit_summary {
        lines.push(Line::from(vec![
            Span::styled("│ ", border),
            Span::styled("Limits:     ", label_style),
            Span::styled(rl.clone(), Style::default().fg(Color::Green)),
        ]));
    }

    let short_sid = telemetry.session_id.to_string();
    let short_sid = &short_sid[..short_sid.len().min(8)];
    lines.push(Line::from(vec![
        Span::styled("╰─ ", border),
        Span::styled(
            format!(
                "{} @ {} · {} · session {short_sid} · seq {last_seq}",
                role_label(telemetry.role),
                telemetry.host_alias,
                telemetry.workspace,
            ),
            secondary_text_style(),
        ),
    ]));

    Box::new(PlainHistoryCell::new(lines))
}

/// Build a Codex plan cell from `NormalizedSessionEvent::PlanUpdate` entries.
pub(crate) fn build_plan_cell(entries: &[String]) -> Box<dyn HistoryCell> {
    let plan = entries
        .iter()
        .map(|raw| {
            let trimmed = raw.trim();
            let (status, step) = if let Some(s) = trimmed
                .strip_prefix("[x] ")
                .or_else(|| trimmed.strip_prefix("[X] "))
            {
                (StepStatus::Completed, s)
            } else if let Some(s) = trimmed
                .strip_prefix("[~] ")
                .or_else(|| trimmed.strip_prefix("[-] "))
            {
                (StepStatus::InProgress, s)
            } else if let Some(s) = trimmed.strip_prefix("[ ] ") {
                (StepStatus::Pending, s)
            } else {
                (StepStatus::Pending, trimmed)
            };
            PlanItemArg {
                step: step.to_string(),
                status,
            }
        })
        .collect();
    Box::new(new_plan_update(UpdatePlanArgs {
        explanation: None,
        plan,
    }))
}

/// Build a user prompt cell via Codex's `new_user_prompt`.
pub(crate) fn build_user_cell(text: String) -> Box<dyn HistoryCell> {
    Box::new(new_user_prompt(text, Vec::new(), Vec::new(), Vec::new()))
}

/// Build a notice/warning/error cell from a notice level + message.
pub(crate) fn build_notice_cell(level: &str, message: String) -> Box<dyn HistoryCell> {
    match level.to_ascii_lowercase().as_str() {
        "error" | "err" => Box::new(new_error_event(message)),
        "warn" | "warning" => Box::new(new_warning_event(message)),
        _ => Box::new(new_info_event(message, None)),
    }
}

/// Build a styled status banner cell for session lifecycle events (created, exited, takeover).
pub(crate) fn build_system_pill_cell(
    tag: &str,
    message: String,
    color: Color,
) -> Box<dyn HistoryCell> {
    let line = Line::from(vec![
        Span::styled(
            format!("• {tag} "),
            Style::default().fg(color).add_modifier(Modifier::BOLD),
        ),
        Span::from(message),
    ]);
    Box::new(PlainHistoryCell::new(vec![line]))
}

/// Extract a permission request payload for `ApprovalView`.
pub(crate) fn build_permission_request(
    approval_id: String,
    tool_call_id: String,
    title: String,
    locations: &[String],
    options: Vec<ra_proto::PermissionOptionSummary>,
) -> PendingPermissionRequest {
    let tool_detail = if locations.is_empty() {
        None
    } else {
        Some(locations.join("\n"))
    };
    PendingPermissionRequest {
        request_id: approval_id,
        tool_call_id,
        tool_title: title,
        tool_detail,
        options,
    }
}

/// Map `ToolCallStatusLite` completion to an exit code for `ExecCell::complete_call`.
pub(crate) fn tool_status_exit_code(status: &ToolCallStatusLite) -> Option<i32> {
    match status {
        ToolCallStatusLite::Completed => Some(0),
        ToolCallStatusLite::Failed => Some(1),
        ToolCallStatusLite::Cancelled => Some(130),
        ToolCallStatusLite::Pending | ToolCallStatusLite::InProgress => None,
    }
}

/// Complete an `ExecCell` call cleanly with output and elapsed duration.
pub(crate) fn finish_exec_call(
    cell: &mut ExecCell,
    call_id: &str,
    exit_code: i32,
    detail: Option<String>,
) {
    let duration = cell
        .iter_calls()
        .find(|c| c.call_id == call_id)
        .and_then(|c| c.start_time.map(|st| st.elapsed()))
        .unwrap_or_else(|| Duration::from_millis(0));
    let aggregated = detail.unwrap_or_default();
    let output = CommandOutput::new(exit_code, aggregated);
    cell.complete_call(call_id, output, duration);
}

/// Summarize a `SessionStatus` into a concise Codex-style shimmer header.
pub(crate) fn status_shimmer_header(
    status: &SessionStatus,
    detail: Option<&str>,
) -> Option<String> {
    match status {
        SessionStatus::Running | SessionStatus::Initializing => {
            Some(detail.unwrap_or("Working").to_string())
        }
        SessionStatus::WaitingApproval => Some("Waiting for permission approval".to_string()),
        SessionStatus::Idle
        | SessionStatus::Interrupted
        | SessionStatus::Failed
        | SessionStatus::Closed => None,
    }
}

/// Format a role badge string for notices.
pub(crate) fn role_label(role: AttachmentRole) -> &'static str {
    match role {
        AttachmentRole::Controller => "[Controller]",
        AttachmentRole::Observer => "[ReadOnly Observer]",
    }
}

#[allow(dead_code)]
pub(crate) fn format_accent_bullet(label: &str, body: &str) -> Line<'static> {
    Line::from(vec![
        Span::styled("• ", Style::default().fg(accent_color()).bold()),
        Span::from(format!("{label}: ")).bold(),
        Span::from(body.to_string()),
    ])
}

#[allow(dead_code)]
pub(crate) fn is_terminal_turn_event(ev: &NormalizedSessionEvent) -> bool {
    matches!(
        ev,
        NormalizedSessionEvent::TurnCompleted { .. } | NormalizedSessionEvent::AgentExited { .. }
    )
}
