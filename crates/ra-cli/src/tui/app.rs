use ra_proto::{
    AttachmentRole, AuthMode, NormalizedSessionEvent, PermissionDecision, PermissionOptionSummary,
    SequencedEvent, SessionStatus, ToolCallKindLite, ToolCallStatusLite, WorkspaceInfo,
    sanitize_terminal_text,
};
use uuid::Uuid;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranscriptKind {
    System,
    User,
    Agent,
    Thought,
    Tool,
    Notice,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranscriptLine {
    pub kind: TranscriptKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallDisplay {
    pub id: String,
    pub title: String,
    pub kind: ToolCallKindLite,
    pub status: ToolCallStatusLite,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PermissionModalState {
    pub approval_id: String,
    pub title: String,
    pub kind: ToolCallKindLite,
    pub locations: Vec<String>,
    pub options: Vec<PermissionOptionSummary>,
    pub selected_idx: usize,
}

impl PermissionModalState {
    pub fn select_next(&mut self) {
        if !self.options.is_empty() {
            self.selected_idx = (self.selected_idx + 1) % self.options.len();
        }
    }

    pub fn select_prev(&mut self) {
        if !self.options.is_empty() {
            self.selected_idx = if self.selected_idx == 0 {
                self.options.len() - 1
            } else {
                self.selected_idx - 1
            };
        }
    }

    #[must_use]
    pub fn selected_decision(&self) -> PermissionDecision {
        self.options
            .get(self.selected_idx)
            .map(|o| PermissionDecision::Selected(o.option_id.clone()))
            .unwrap_or(PermissionDecision::Cancelled)
    }
}

/// Pure Model-View-Update state for `remote-agents --tui`.
#[derive(Debug, Clone)]
pub struct TuiApp {
    pub session_id: Uuid,
    pub agent_id: String,
    pub host_alias: String,
    pub workspace: String,
    pub git_branch: Option<String>,
    pub git_dirty: Option<bool>,
    pub worktree_name: Option<String>,
    pub protocol_version: u16,
    pub auth_mode: AuthMode,
    pub role: AttachmentRole,
    pub session_status: SessionStatus,
    pub ssh_connected: bool,
    pub reconnect_in_secs: Option<f64>,
    pub transcript: Vec<TranscriptLine>,
    pub plan_entries: Vec<String>,
    pub tool_calls: Vec<ToolCallDisplay>,
    pub git_diff_summary: Vec<String>,
    pub input: String,
    pub cursor_pos: usize,
    pub scroll_offset: u16,
    pub auto_scroll: bool,
    pub pending_permission: Option<PermissionModalState>,
    pub status_banner: Option<String>,
    pub should_quit: bool,
    pub show_sidebar: bool,
}

impl TuiApp {
    #[must_use]
    pub fn new(session_id: Uuid, agent_id: String, host_alias: String, workspace: String) -> Self {
        Self {
            session_id,
            agent_id,
            host_alias,
            workspace,
            git_branch: None,
            git_dirty: None,
            worktree_name: None,
            protocol_version: 2,
            auth_mode: AuthMode::RemoteStorage,
            role: AttachmentRole::Controller,
            session_status: SessionStatus::Idle,
            ssh_connected: true,
            reconnect_in_secs: None,
            transcript: Vec::new(),
            plan_entries: Vec::new(),
            tool_calls: Vec::new(),
            git_diff_summary: Vec::new(),
            input: String::new(),
            cursor_pos: 0,
            scroll_offset: 0,
            auto_scroll: true,
            pending_permission: None,
            status_banner: None,
            should_quit: false,
            show_sidebar: true,
        }
    }

    pub fn apply_workspace_info(&mut self, ws: &WorkspaceInfo) {
        self.workspace = sanitize_terminal_text(&ws.canonical_path);
        self.git_branch = ws.git_branch.as_deref().map(sanitize_terminal_text);
        self.git_dirty = ws.git_dirty;
        let mut summary = Vec::new();
        if let Some(b) = &self.git_branch {
            let dirty_lbl = match ws.git_dirty {
                Some(true) => "dirty",
                Some(false) => "clean",
                None => "unknown",
            };
            summary.push(format!("branch: {b} ({dirty_lbl})"));
        }
        if let Some(changed) = ws.git_changed_files {
            summary.push(format!("changed files: {changed}"));
        }
        if let (Some(ahead), Some(behind)) = (ws.git_ahead, ws.git_behind) {
            summary.push(format!("ahead +{ahead} / behind -{behind}"));
        }
        self.git_diff_summary = summary;
    }

    pub fn set_role(&mut self, role: AttachmentRole) {
        self.role = role;
    }

    pub fn set_auth_mode(&mut self, mode: AuthMode) {
        self.auth_mode = mode;
    }

    pub fn set_connection_state(&mut self, connected: bool, reconnect_in_secs: Option<f64>) {
        self.ssh_connected = connected;
        self.reconnect_in_secs = reconnect_in_secs;
    }

    pub fn push_line(&mut self, kind: TranscriptKind, raw_text: &str) {
        let clean = sanitize_terminal_text(raw_text);
        if kind == TranscriptKind::Agent
            && let Some(last) = self.transcript.last_mut()
            && last.kind == TranscriptKind::Agent
            && !last.text.ends_with('\n')
        {
            last.text.push_str(&clean);
            return;
        }
        self.transcript.push(TranscriptLine { kind, text: clean });
    }

    pub fn apply_session_event(&mut self, ev: &SequencedEvent) {
        match &ev.event {
            NormalizedSessionEvent::SessionCreated {
                agent_id,
                upstream_session_id,
                cwd,
            } => {
                self.push_line(
                    TranscriptKind::System,
                    &format!("session {agent_id} ({upstream_session_id}) in {cwd}"),
                );
            }
            NormalizedSessionEvent::StateChanged { status, detail } => {
                self.session_status = *status;
                if let Some(d) = detail {
                    self.push_line(TranscriptKind::System, &format!("[{status:?}] {d}"));
                }
            }
            NormalizedSessionEvent::UserMessage { text } => {
                self.session_status = SessionStatus::Running;
                self.push_line(TranscriptKind::User, text);
            }
            NormalizedSessionEvent::MessageChunk { text } => {
                self.session_status = SessionStatus::Running;
                self.push_line(TranscriptKind::Agent, text);
            }
            NormalizedSessionEvent::ThoughtChunk { text } => {
                if !text.trim().is_empty() {
                    self.push_line(TranscriptKind::Thought, text);
                }
            }
            NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id,
                title,
                kind,
                status,
                locations,
                ..
            } => {
                let clean_title = title
                    .as_deref()
                    .map(sanitize_terminal_text)
                    .unwrap_or_else(|| "tool".to_string());
                let k = kind.clone().unwrap_or(ToolCallKindLite::Other);
                let s = status.clone().unwrap_or(ToolCallStatusLite::InProgress);
                if let Some(existing) = self.tool_calls.iter_mut().find(|t| t.id == *tool_call_id) {
                    if title.is_some() {
                        existing.title = clean_title.clone();
                    }
                    if kind.is_some() {
                        existing.kind = k.clone();
                    }
                    if status.is_some() {
                        existing.status = s.clone();
                    }
                } else {
                    self.tool_calls.push(ToolCallDisplay {
                        id: tool_call_id.clone(),
                        title: clean_title.clone(),
                        kind: k.clone(),
                        status: s.clone(),
                    });
                }
                let locs = if locations.is_empty() {
                    String::new()
                } else {
                    format!(" ({})", locations.join(", "))
                };
                self.push_line(
                    TranscriptKind::Tool,
                    &format!("[{k:?} -> {s:?}] {clean_title}{locs}"),
                );
            }
            NormalizedSessionEvent::PlanUpdate { entries } => {
                self.plan_entries = entries.iter().map(|e| sanitize_terminal_text(e)).collect();
            }
            NormalizedSessionEvent::PermissionRequested {
                approval_id,
                title,
                kind,
                locations,
                options,
                ..
            } => {
                self.session_status = SessionStatus::WaitingApproval;
                self.pending_permission = Some(PermissionModalState {
                    approval_id: approval_id.clone(),
                    title: sanitize_terminal_text(title),
                    kind: kind.clone(),
                    locations: locations
                        .iter()
                        .map(|l| sanitize_terminal_text(l))
                        .collect(),
                    options: options
                        .iter()
                        .map(|o| PermissionOptionSummary {
                            option_id: o.option_id.clone(),
                            name: sanitize_terminal_text(&o.name),
                            kind: o.kind.clone(),
                        })
                        .collect(),
                    selected_idx: 0,
                });
            }
            NormalizedSessionEvent::PermissionResolved {
                approval_id,
                decision,
            } => {
                if self
                    .pending_permission
                    .as_ref()
                    .is_some_and(|p| p.approval_id == *approval_id)
                {
                    self.pending_permission = None;
                }
                self.session_status = SessionStatus::Running;
                self.push_line(
                    TranscriptKind::System,
                    &format!("[permission] resolved: {decision:?}"),
                );
            }
            NormalizedSessionEvent::TurnCompleted { stop_reason } => {
                self.session_status = SessionStatus::Idle;
                self.push_line(TranscriptKind::System, &format!("[done] {stop_reason}"));
            }
            NormalizedSessionEvent::Notice { level, message } => {
                let kind = if level.eq_ignore_ascii_case("error") {
                    TranscriptKind::Error
                } else {
                    TranscriptKind::Notice
                };
                self.push_line(kind, &format!("[{level}] {message}"));
            }
            NormalizedSessionEvent::AuthRequired { message } => {
                self.push_line(TranscriptKind::Error, &format!("[auth_required] {message}"));
                self.status_banner = Some(sanitize_terminal_text(message));
            }
            NormalizedSessionEvent::AgentExited {
                exit_code,
                stderr_tail,
            } => {
                self.session_status = SessionStatus::Failed;
                self.push_line(
                    TranscriptKind::Error,
                    &format!("[agent exited: {exit_code:?}] {stderr_tail}"),
                );
            }
            NormalizedSessionEvent::ControllerChanged {
                new_controller,
                reason,
            } => {
                self.status_banner = Some(format!(
                    "controller={}: {reason}",
                    new_controller.as_deref().unwrap_or("none")
                ));
            }
            NormalizedSessionEvent::DetachedByTakeover { by_client } => {
                self.role = AttachmentRole::Observer;
                self.status_banner = Some(format!(
                    "Control taken over by {by_client}; switched to ReadOnly observer"
                ));
                self.push_line(
                    TranscriptKind::Notice,
                    &format!("Controller lease revoked by takeover ({by_client}); now ReadOnly."),
                );
            }
            NormalizedSessionEvent::BrokerDisconnected { message } => {
                self.status_banner = Some(sanitize_terminal_text(message));
                self.push_line(TranscriptKind::Error, &format!("[broker] {message}"));
            }
            NormalizedSessionEvent::AvailableCommandsUpdated { .. }
            | NormalizedSessionEvent::CurrentModeUpdated { .. }
            | NormalizedSessionEvent::ConfigOptionsUpdated { .. }
            | NormalizedSessionEvent::UsageUpdated { .. }
            | NormalizedSessionEvent::ToolCallDiff { .. }
            | NormalizedSessionEvent::ToolCallOutputDelta { .. }
            | NormalizedSessionEvent::IdentityBundleRefreshed { .. }
            | NormalizedSessionEvent::ListeningPortsChanged { .. }
            | NormalizedSessionEvent::CheckpointCaptured { .. } => {}
        }
    }

    pub fn scroll_up(&mut self, amount: u16) {
        self.auto_scroll = false;
        self.scroll_offset = self.scroll_offset.saturating_sub(amount);
    }

    pub fn scroll_down(&mut self, amount: u16) {
        self.scroll_offset = self.scroll_offset.saturating_add(amount);
    }

    pub fn insert_char(&mut self, ch: char) {
        if self.role != AttachmentRole::Controller {
            return;
        }
        let idx = self.cursor_pos.min(self.input.len());
        self.input.insert(idx, ch);
        self.cursor_pos = idx + ch.len_utf8();
    }

    pub fn backspace(&mut self) {
        if self.role != AttachmentRole::Controller || self.cursor_pos == 0 {
            return;
        }
        let idx = self.cursor_pos.min(self.input.len());
        if let Some((prev_idx, _)) = self.input[..idx].char_indices().next_back() {
            self.input.remove(prev_idx);
            self.cursor_pos = prev_idx;
        }
    }

    pub fn take_input(&mut self) -> Option<String> {
        let trimmed = self.input.trim().to_string();
        self.input.clear();
        self.cursor_pos = 0;
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed)
        }
    }
}
