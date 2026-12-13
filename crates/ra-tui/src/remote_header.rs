//! Compact live telemetry header & footer for `remote-agents`.
//!
//! Displays agent, SSH host, workspace + Git branch/worktree, lock role
//! (`[Controller]` vs `[ReadOnly]`), auth mode (`Model A` / `Model B Broker`),
//! SSH connection / reconnect status, ACP mode, token usage, and Git diff counts.

use ra_proto::{AttachmentRole, AuthMode, RemoteGitDiffSummary, RemotePortInfo, SessionStatus};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Paragraph, Widget};

#[derive(Debug, Clone)]
pub struct RemoteTelemetry {
    pub session_id: uuid::Uuid,
    pub agent_id: String,
    pub host_alias: String,
    pub workspace: String,
    pub git_branch: Option<String>,
    pub git_dirty: Option<bool>,
    pub worktree_name: Option<String>,
    pub protocol_version: u16,
    pub active_model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub current_mode: Option<String>,
    pub auth_mode: AuthMode,
    pub role: AttachmentRole,
    pub session_status: SessionStatus,
    pub ssh_connected: bool,
    pub reconnect_attempt: u32,
    pub reconnect_in_secs: Option<f64>,
    pub used_tokens: Option<u64>,
    pub context_size: Option<u64>,
    pub cost_amount: Option<String>,
    pub cost_currency: Option<String>,
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cached_input_tokens: Option<u64>,
    pub reasoning_tokens: Option<u64>,
    pub rate_limit_summary: Option<String>,
    pub git_diff_summary: Option<RemoteGitDiffSummary>,
    pub listening_ports: Vec<RemotePortInfo>,
    pub forwarded_ports: Vec<(u16, u16)>,
    pub status_banner: Option<String>,
    pub execution_badge: Option<String>,
    pub execution_detail: Option<String>,
    pub turn_indicator: Option<String>,
    pub fold_indicator: bool,
}

impl RemoteTelemetry {
    pub fn new(
        session_id: uuid::Uuid,
        agent_id: String,
        host_alias: String,
        workspace: String,
    ) -> Self {
        Self {
            session_id,
            agent_id,
            host_alias,
            workspace,
            git_branch: None,
            git_dirty: None,
            worktree_name: None,
            protocol_version: 2,
            active_model: None,
            reasoning_effort: None,
            current_mode: None,
            auth_mode: AuthMode::RemoteStorage,
            role: AttachmentRole::Controller,
            session_status: SessionStatus::Idle,
            ssh_connected: true,
            reconnect_attempt: 0,
            reconnect_in_secs: None,
            used_tokens: None,
            context_size: None,
            cost_amount: None,
            cost_currency: None,
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            reasoning_tokens: None,
            rate_limit_summary: None,
            git_diff_summary: None,
            listening_ports: Vec::new(),
            forwarded_ports: Vec::new(),
            status_banner: None,
            execution_badge: None,
            execution_detail: None,
            turn_indicator: None,
            fold_indicator: false,
        }
    }

    /// Compact 1-line bottom statusline for Codex-style fullscreen owned-screen mode:
    /// `model (effort) · ctx 14% · [Controller] @ host · SSH OK`
    pub fn statusline_line(&self, _width: u16) -> Line<'static> {
        let mut spans = Vec::new();

        let model_label = match (&self.active_model, &self.reasoning_effort) {
            (Some(model), Some(effort)) if !effort.is_empty() => format!(" {model} ({effort})"),
            (Some(model), _) => format!(" {model}"),
            (None, _) => format!(" {}", self.agent_id),
        };
        spans.push(Span::styled(
            model_label,
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));

        if let Some(mode) = &self.current_mode
            && !mode.is_empty()
        {
            spans.push(Span::styled(
                format!(" · {mode}"),
                Style::default().fg(Color::DarkGray),
            ));
        }

        if let Some(turn_badge) = &self.turn_indicator
            && !turn_badge.is_empty()
        {
            spans.push(Span::styled(
                format!(" · {turn_badge}"),
                Style::default().fg(Color::Gray),
            ));
        }

        if self.fold_indicator {
            spans.push(Span::styled(
                " · Folded",
                Style::default().fg(Color::Yellow),
            ));
        }

        if let (Some(used), Some(size)) = (self.used_tokens, self.context_size)
            && size > 0
        {
            let pct = (used as f64 / size as f64 * 100.0).min(100.0);
            spans.push(Span::styled(
                format!(" · ctx {pct:.0}%"),
                Style::default().fg(if pct >= 85.0 {
                    Color::Yellow
                } else {
                    Color::DarkGray
                }),
            ));
        }

        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));

        if let Some(badge) = &self.execution_badge
            && !badge.is_empty()
        {
            spans.push(Span::styled(
                format!("[{badge}] "),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ));
        }

        let role_span = match self.role {
            AttachmentRole::Controller => Span::styled(
                "[Controller]",
                Style::default()
                    .fg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            AttachmentRole::Observer => Span::styled(
                "[ReadOnly]",
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        };
        spans.push(role_span);

        spans.push(Span::styled(
            format!(" @ {}", self.host_alias),
            Style::default().fg(Color::Gray),
        ));

        if let Some(branch) = &self.git_branch {
            let dirty = if self.git_dirty == Some(true) {
                "*"
            } else {
                ""
            };
            spans.push(Span::styled(
                format!(" · {branch}{dirty}"),
                Style::default().fg(Color::DarkGray),
            ));
        }

        spans.push(Span::styled(" · ", Style::default().fg(Color::DarkGray)));

        if self.ssh_connected {
            spans.push(Span::styled("SSH OK", Style::default().fg(Color::Green)));
        } else if let Some(secs) = self.reconnect_in_secs {
            spans.push(Span::styled(
                format!(
                    "Reconnecting ({}) {secs:.0}s",
                    self.reconnect_attempt.max(1)
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ));
        } else {
            spans.push(Span::styled(
                "SSH Disconnected",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ));
        }

        if !self.forwarded_ports.is_empty() {
            let fwds: Vec<String> = self
                .forwarded_ports
                .iter()
                .take(3)
                .map(|(remote, local)| format!(":{remote}→127.0.0.1:{local}"))
                .collect();
            spans.push(Span::styled(
                format!(" · {}", fwds.join(" ")),
                Style::default().fg(Color::Cyan),
            ));
        } else if let Some(first) = self.listening_ports.first() {
            spans.push(Span::styled(
                format!(" · :{} (/open {})", first.port, first.port),
                Style::default().fg(Color::Cyan),
            ));
        }

        if let Some(banner) = &self.status_banner
            && !banner.is_empty()
        {
            spans.push(Span::styled(
                format!(" · {banner}"),
                Style::default().fg(Color::Yellow),
            ));
        }

        Line::from(spans)
    }

    pub fn header_lines(&self) -> Vec<Line<'static>> {
        let role_span = match self.role {
            AttachmentRole::Controller => Span::styled(
                " [Controller] ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Green)
                    .add_modifier(Modifier::BOLD),
            ),
            AttachmentRole::Observer => Span::styled(
                " [ReadOnly Observer] ",
                Style::default()
                    .fg(Color::Black)
                    .bg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            ),
        };

        let auth_span = if let Some(badge) = &self.execution_badge
            && !badge.is_empty()
        {
            Span::styled(
                format!(" {badge} "),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            match self.auth_mode {
                AuthMode::RemoteStorage => {
                    Span::styled(" Model A ", Style::default().fg(Color::Cyan))
                }
                AuthMode::LocalBroker => Span::styled(
                    " Model B Broker [Active] ",
                    Style::default()
                        .fg(Color::Magenta)
                        .add_modifier(Modifier::BOLD),
                ),
                AuthMode::LocalIdentity => Span::styled(
                    " Local Identity [RAM] ",
                    Style::default()
                        .fg(Color::Green)
                        .add_modifier(Modifier::BOLD),
                ),
            }
        };

        let link_span = if self.ssh_connected {
            Span::styled(" SSH OK ", Style::default().fg(Color::Green))
        } else if let Some(secs) = self.reconnect_in_secs {
            Span::styled(
                format!(
                    " Reconnecting ({}) in {secs:.1}s... ",
                    self.reconnect_attempt.max(1)
                ),
                Style::default()
                    .fg(Color::Yellow)
                    .add_modifier(Modifier::BOLD),
            )
        } else {
            Span::styled(
                " SSH Disconnected ",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            )
        };

        let git_label = match (&self.git_branch, self.git_dirty) {
            (Some(b), Some(true)) => format!("  {b}*"),
            (Some(b), _) => format!("  {b}"),
            (None, _) => String::new(),
        };
        let wt_label = self
            .worktree_name
            .as_deref()
            .map(|w| format!("  wt:{w}"))
            .unwrap_or_default();

        let line1 = Line::from(vec![
            Span::styled(
                format!(" {} ", self.agent_id),
                Style::default()
                    .fg(Color::White)
                    .bg(Color::Blue)
                    .add_modifier(Modifier::BOLD),
            ),
            Span::raw(" "),
            role_span,
            Span::raw(format!(" @ {} ", self.host_alias)),
            auth_span,
            link_span,
        ]);

        let mut line2_spans = vec![Span::styled(
            format!(" {}{git_label}{wt_label} ", self.workspace),
            Style::default().fg(Color::DarkGray),
        )];
        if let Some(mode) = &self.current_mode {
            line2_spans.push(Span::styled(
                format!(" · mode:{mode}"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if let Some(diff) = &self.git_diff_summary
            && diff.changed_files > 0
        {
            line2_spans.push(Span::styled(
                format!(" · M {} ", diff.changed_files),
                Style::default().fg(Color::Yellow),
            ));
            line2_spans.push(Span::styled(
                format!("+{}", diff.added),
                Style::default().fg(Color::Green),
            ));
            line2_spans.push(Span::raw(" "));
            line2_spans.push(Span::styled(
                format!("-{}", diff.removed),
                Style::default().fg(Color::Red),
            ));
        }
        if let (Some(used), Some(size)) = (self.used_tokens, self.context_size)
            && size > 0
        {
            let pct = (used as f64 / size as f64 * 100.0).min(100.0);
            line2_spans.push(Span::styled(
                format!(" · ctx {pct:.0}% ({used}/{size})"),
                Style::default().fg(Color::DarkGray),
            ));
        }
        if !self.forwarded_ports.is_empty() {
            let fwds: Vec<String> = self
                .forwarded_ports
                .iter()
                .take(3)
                .map(|(remote, local)| format!(":{remote}→127.0.0.1:{local}"))
                .collect();
            line2_spans.push(Span::styled(
                format!(" · {}", fwds.join(" ")),
                Style::default().fg(Color::Cyan),
            ));
        } else if let Some(first) = self.listening_ports.first() {
            line2_spans.push(Span::styled(
                format!(" · :{} (/open {})", first.port, first.port),
                Style::default().fg(Color::Cyan),
            ));
        }

        if let Some(banner) = &self.status_banner {
            line2_spans.push(Span::styled(
                format!(" · {banner}"),
                Style::default().fg(Color::Yellow),
            ));
        }

        vec![line1, Line::from(line2_spans)]
    }
}

pub fn render_header(area: Rect, buf: &mut Buffer, telemetry: &RemoteTelemetry) {
    if area.height == 0 || area.width == 0 {
        return;
    }
    Paragraph::new(telemetry.header_lines()).render(area, buf);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_execution_badge_in_statusline_and_replaces_model_a_in_header() {
        let mut telemetry = RemoteTelemetry::new(
            uuid::Uuid::new_v4(),
            "codex".into(),
            "gpu-box".into(),
            "/srv/app".into(),
        );
        telemetry.execution_badge = Some("Teleport".into());
        telemetry.git_branch = Some("main".into());

        let status = telemetry.statusline_line(120).to_string();
        assert!(status.contains("[Teleport]"), "got: {status}");
        assert!(status.contains("[Controller]"), "got: {status}");
        assert!(status.contains("@ gpu-box"), "got: {status}");

        let header = telemetry
            .header_lines()
            .into_iter()
            .map(|l| l.to_string())
            .collect::<Vec<_>>()
            .join("\n");
        assert!(header.contains("Teleport"), "got: {header}");
        assert!(
            !header.contains("Model A"),
            "execution_badge should replace Model A in inline header, got: {header}"
        );
    }

    #[test]
    fn renders_mesh_badge_in_statusline() {
        let mut telemetry = RemoteTelemetry::new(
            uuid::Uuid::new_v4(),
            "codex".into(),
            "ui@local,api@gpu-box".into(),
            "/srv/api".into(),
        );
        telemetry.execution_badge = Some("Mesh · 2 mounts".into());

        let status = telemetry.statusline_line(120).to_string();
        assert!(status.contains("[Mesh · 2 mounts]"), "got: {status}");
    }
}
