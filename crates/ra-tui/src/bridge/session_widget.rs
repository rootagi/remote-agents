//! Core `RemoteSessionWidget` state & renderer.
//!
//! Pure, deterministic, and backend-agnostic so it runs identically inside Codex's
//! live inline-viewport `tui::Tui` AND inside `TestBackend` / `VT100Backend` snapshot tests.

use std::collections::VecDeque;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Instant;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyEventKind;
use crossterm::event::KeyModifiers;
use crossterm::event::MouseEvent;
use ra_proto::AttachmentRef;
use ra_proto::AttachmentRole;
use ra_proto::AuditEntry;
use ra_proto::BrokerLlmApi;
use ra_proto::NormalizedSessionEvent;
use ra_proto::PermissionDecision;
use ra_proto::RemoteFileMatch;
use ra_proto::RemoteGitDiffSummary;
use ra_proto::SessionConfigOptionSummary;
use ra_proto::SessionStatus;
use ra_proto::SessionSummary;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Color;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use uuid::Uuid;

use crate::app_event::AppEvent;
use crate::app_event_sender::AppEventSender;
use crate::audit_view::render_audit_entries;
use crate::bottom_pane::ApprovalOutcome;
use crate::bottom_pane::ApprovalView;
use crate::bottom_pane::BottomPaneView;
use crate::bottom_pane::ComposerAction;
use crate::bottom_pane::ListSelectionView;
use crate::bottom_pane::RemoteComposer;
use crate::bottom_pane::SelectionItem;
use crate::bottom_pane::SelectionViewParams;
use crate::chatwidget::ActiveCellTranscriptKey;
use crate::clipboard_copy::CopyStatus;
use crate::codex_config::types::TuiEffects;
use crate::exec_cell::ExecCell;
use crate::git_diff_view::render_remote_git_diff_lines;
use crate::history_cell::AgentMarkdownCell;
use crate::history_cell::HistoryCell;
use crate::history_cell::HistoryRenderMode;
use crate::history_cell::PlainHistoryCell;
use crate::history_cell::StreamingAgentTailCell;
use crate::history_cell::new_error_event;
use crate::history_cell::new_info_event;
use crate::history_cell::new_warning_event;
use crate::keymap::RuntimeKeymap;
use crate::pager_overlay::Overlay;
use crate::readonly_banner::ReadOnlyGuard;
use crate::remote_header::RemoteTelemetry;
use crate::remote_header::render_header;
use crate::render::renderable::Renderable;
use crate::secret_modal::SecretModalAction;
use crate::secret_modal::SecretModalState;
use crate::sessions_overlay::SessionsOverlayAction;
use crate::sessions_overlay::SessionsOverlayState;
use crate::slash_command::SlashCommand;
use crate::status_indicator_widget::StatusIndicatorWidget;
use crate::status_indicator_widget::StatusTimer;
use crate::streaming::controller::StreamController;
use crate::style::accent_color;
use crate::style::secondary_text_style;
use crate::terminal_hyperlinks::HyperlinkLine;
use crate::transcript_view::TranscriptView;
use crate::transcript_view::ViewAction;
use crate::tui::FrameRequester;

use super::event_translator;

/// Side-effect intents emitted by `RemoteSessionWidget` for `app_loop` to execute over RPC/local OS.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeIntent {
    SubmitPrompt(String),
    SubmitPromptWithAttachments {
        text: String,
        attachments: Vec<AttachmentRef>,
    },
    CancelTurn,
    ResolvePermission {
        approval_id: String,
        decision: PermissionDecision,
    },
    DenyPermissionWithFeedback {
        approval_id: String,
        feedback: String,
    },
    RequestTakeover,
    RequestReadOnly,
    RequestRemoteFileSearch(String),
    RequestRemoteGitDiff,
    RequestAuditTail {
        limit: usize,
    },
    RequestListSessions,
    SwitchSession {
        session_id: Uuid,
        takeover: bool,
    },
    RequestHostsList,
    RequestMountsList,
    RequestListPorts,
    OpenPortTunnel {
        remote_port: u16,
        local_port: Option<u16>,
    },
    UndoLastTurn,
    OpenRewindPicker,
    RewindToTurn(u32),
    ForkCheckpoint {
        turn_number: u32,
        name: Option<String>,
    },
    SetConfigOption {
        config_id: String,
        value: String,
    },
    SetMode(String),
    UploadAttachmentPath(String),
    OpenSecretModal,
    SaveSecretToKeyring {
        api: BrokerLlmApi,
        secret: String,
    },
    DeleteSecretFromKeyring(BrokerLlmApi),
    PasteFromClipboard,
    CopyToClipboard {
        label: String,
        text: String,
    },
    CopySelection {
        text: String,
        copy_clipboard: bool,
        publish_primary: bool,
        clear_selection: bool,
    },
    ClearTerminal,
    Detach,
    Quit,
}

pub struct RemoteSessionWidget {
    pub telemetry: RemoteTelemetry,
    pub readonly_guard: ReadOnlyGuard,
    pub composer: RemoteComposer,
    pub approval_view: Option<ApprovalView>,
    pub(crate) list_picker: Option<ListSelectionView>,
    pub(crate) overlay: Option<Overlay>,
    pub sessions_modal: Option<SessionsOverlayState>,
    pub secret_modal: Option<SecretModalState>,
    pub queued_prompts: VecDeque<String>,
    pub latest_plan: Vec<String>,
    pub config_options: Vec<SessionConfigOptionSummary>,
    pub last_seq: u64,
    pub owned_screen: bool,

    // Codex rendering, transcript viewport, & streaming subsystems
    pub(crate) transcript_view: TranscriptView,
    history: Vec<Arc<dyn HistoryCell>>,
    pending_scrollback: Vec<Line<'static>>,
    stream_controller: Option<StreamController>,
    active_thought: String,
    active_exec_cell: Option<ExecCell>,
    live_tail_revision: u64,
    last_assistant_markdown: Option<String>,
    last_user_prompt: Option<String>,
    status_indicator: Option<StatusIndicatorWidget>,
    status_timer: StatusTimer,
    frame_requester: FrameRequester,
    app_events: Arc<std::sync::Mutex<Vec<AppEvent>>>,
    app_event_tx: AppEventSender,
    keymap: RuntimeKeymap,
    viewport_width: u16,
    animations_enabled: bool,
}

impl RemoteSessionWidget {
    pub fn new(
        telemetry: RemoteTelemetry,
        frame_requester: FrameRequester,
        animations_enabled: bool,
    ) -> Self {
        let readonly = telemetry.role == AttachmentRole::Observer;
        let mut composer = RemoteComposer::new();
        composer.set_readonly(readonly);
        let readonly_guard = ReadOnlyGuard {
            role: telemetry.role,
            ..ReadOnlyGuard::default()
        };

        let app_events = Arc::new(std::sync::Mutex::new(Vec::new()));
        let app_event_tx = AppEventSender::with_queue(Arc::clone(&app_events));
        let mut transcript_view = TranscriptView::default();
        transcript_view.copy_on_select = true;
        transcript_view.primary_selection = true;
        transcript_view.show_follow_control = true;

        Self {
            telemetry,
            readonly_guard,
            composer,
            approval_view: None,
            list_picker: None,
            overlay: None,
            sessions_modal: None,
            secret_modal: None,
            queued_prompts: VecDeque::new(),
            latest_plan: Vec::new(),
            config_options: Vec::new(),
            last_seq: 0,
            owned_screen: true,
            transcript_view,
            history: Vec::new(),
            pending_scrollback: Vec::new(),
            stream_controller: None,
            active_thought: String::new(),
            active_exec_cell: None,
            live_tail_revision: 0,
            last_assistant_markdown: None,
            last_user_prompt: None,
            status_indicator: None,
            status_timer: StatusTimer::default(),
            frame_requester,
            app_events,
            app_event_tx,
            keymap: RuntimeKeymap::defaults(),
            viewport_width: 100,
            animations_enabled,
        }
    }

    pub fn set_owned_screen(&mut self, owned: bool) {
        self.owned_screen = owned;
    }

    pub fn show_copy_feedback(&mut self, result: &Result<CopyStatus, String>, characters: usize) {
        self.transcript_view.show_copy_feedback(result, characters);
    }

    pub fn is_picker_open(&self) -> bool {
        self.list_picker.is_some()
    }

    pub fn set_viewport_width(&mut self, width: u16) {
        let w = width.max(20);
        if self.viewport_width != w {
            self.viewport_width = w;
            if let Some(sc) = &mut self.stream_controller {
                sc.set_width(Some(usize::from(w).saturating_sub(2)));
            }
        }
    }

    pub fn is_alt_screen_overlay_open(&self) -> bool {
        self.overlay.is_some()
    }

    pub(crate) fn history_cells(&self) -> &[Arc<dyn HistoryCell>] {
        &self.history
    }

    pub fn take_pending_scrollback(&mut self) -> Vec<Line<'static>> {
        std::mem::take(&mut self.pending_scrollback)
    }

    pub fn is_task_running(&self) -> bool {
        matches!(
            self.telemetry.session_status,
            SessionStatus::Running | SessionStatus::Initializing | SessionStatus::WaitingApproval
        )
    }

    pub fn set_role(&mut self, role: AttachmentRole, controller_id: Option<String>) {
        self.telemetry.role = role;
        self.readonly_guard.role = role;
        self.readonly_guard.controller_id = controller_id;
        let readonly = role == AttachmentRole::Observer;
        self.composer.set_readonly(readonly);
        if let Some(view) = &mut self.approval_view {
            view.set_readonly(readonly);
        }
    }

    pub fn set_reconnecting(&mut self, attempt: u32, retry_in_secs: Option<f64>, detail: String) {
        self.telemetry.ssh_connected = false;
        self.telemetry.reconnect_attempt = attempt;
        self.telemetry.reconnect_in_secs = retry_in_secs;
        self.telemetry.status_banner = Some(detail.clone());
        self.ensure_status_indicator(&detail);
    }

    pub fn set_connected(&mut self) {
        self.telemetry.ssh_connected = true;
        self.telemetry.reconnect_attempt = 0;
        self.telemetry.reconnect_in_secs = None;
        self.telemetry.status_banner = None;
        if !self.is_task_running() {
            self.status_indicator = None;
        }
    }

    pub fn set_remote_file_matches(&mut self, query: &str, matches: Vec<RemoteFileMatch>) {
        self.composer.set_remote_file_matches(query, matches);
    }

    pub fn open_git_diff_overlay(&mut self, summary: RemoteGitDiffSummary) {
        self.telemetry.git_diff_summary = Some(summary.clone());
        let width = usize::from(self.viewport_width.max(40));
        let lines = render_remote_git_diff_lines(&summary, &self.telemetry.workspace, width);
        let branch = summary.branch.as_deref().unwrap_or("HEAD");
        self.overlay = Some(Overlay::new_static_with_lines(
            lines,
            format!("Remote Git Diff ({branch}) — {}", self.telemetry.host_alias),
            self.keymap.pager.clone(),
        ));
    }

    pub fn open_audit_overlay(&mut self, entries: &[AuditEntry]) {
        let lines = render_audit_entries(entries);
        self.overlay = Some(Overlay::new_static_with_lines(
            lines,
            format!("Remote Audit Trail — {}", self.telemetry.host_alias),
            self.keymap.pager.clone(),
        ));
    }

    pub fn open_hosts_overlay(&mut self, lines: Vec<Line<'static>>) {
        self.overlay = Some(Overlay::new_static_with_lines(
            lines,
            "Configured SSH Hosts".to_string(),
            self.keymap.pager.clone(),
        ));
    }

    pub fn open_mounts_overlay(&mut self, lines: Vec<Line<'static>>) {
        self.overlay = Some(Overlay::new_static_with_lines(
            lines,
            "Active Workspace Mounts".to_string(),
            self.keymap.pager.clone(),
        ));
    }

    pub fn open_sessions_modal(&mut self, sessions: Vec<SessionSummary>) {
        self.sessions_modal = Some(SessionsOverlayState::new(
            self.telemetry.host_alias.clone(),
            self.telemetry.session_id,
            sessions,
        ));
    }

    pub fn open_secret_modal(&mut self, providers: Vec<(BrokerLlmApi, bool)>) {
        self.secret_modal = Some(SecretModalState::new(providers));
    }

    pub fn open_transcript_overlay(&mut self) {
        self.overlay = Some(Overlay::new_transcript(
            self.history.clone(),
            self.keymap.pager.clone(),
        ));
    }

    pub fn push_info_notice(&mut self, message: impl Into<String>) {
        self.commit_cell(Box::new(new_info_event(message.into(), None)));
    }

    pub fn push_warning_notice(&mut self, message: impl Into<String>) {
        self.commit_cell(Box::new(new_warning_event(message.into())));
    }

    pub fn push_error_notice(&mut self, message: impl Into<String>) {
        self.commit_cell(Box::new(new_error_event(message.into())));
    }

    /// Periodic animation/stream commit tick (called ~15-30 fps while active).
    pub fn on_tick(&mut self, now: Instant) -> Vec<BridgeIntent> {
        let mut intents = Vec::new();
        if let Some(sc) = &mut self.stream_controller {
            let (cell, _more) = sc.on_commit_tick();
            if let Some(cell) = cell {
                self.commit_cell(cell);
            }
        }
        if let Some(indicator) = &mut self.status_indicator {
            indicator.prepare_frame(now);
        }
        let action = self.composer.flush_paste_burst_if_due(now);
        self.handle_composer_action(action, &mut intents);
        intents
    }

    /// Apply a `NormalizedSessionEvent` arriving from `ra-daemon` (with monotonic `seq`).
    pub fn apply_session_event(
        &mut self,
        seq: u64,
        event: NormalizedSessionEvent,
    ) -> Vec<BridgeIntent> {
        if seq > 0 && seq <= self.last_seq {
            return Vec::new();
        }
        if seq > 0 {
            self.last_seq = seq;
        }

        let mut intents = Vec::new();
        match event {
            NormalizedSessionEvent::SessionCreated {
                agent_id,
                upstream_session_id,
                cwd,
            } => {
                self.telemetry.agent_id = agent_id.clone();
                self.telemetry.workspace = cwd.clone();
                self.commit_cell(event_translator::build_session_welcome_cell(
                    &agent_id,
                    self.telemetry.active_model.as_deref(),
                    &self.telemetry.host_alias,
                    &cwd,
                    &upstream_session_id,
                    self.telemetry.execution_detail.as_deref(),
                ));
            }
            NormalizedSessionEvent::StateChanged { status, detail } => {
                self.telemetry.session_status = status;
                let running = self.is_task_running();
                self.composer.set_task_running(running);
                if let Some(header) =
                    event_translator::status_shimmer_header(&status, detail.as_deref())
                {
                    self.ensure_status_indicator(&header);
                    if let Some(ind) = &mut self.status_indicator {
                        ind.update_header(header);
                    }
                } else {
                    self.status_indicator = None;
                }
            }
            NormalizedSessionEvent::UserMessage { text } => {
                // Defensive adjacent-duplicate guard for older remote daemons that echo prompts.
                if self
                    .last_user_prompt
                    .as_deref()
                    .is_some_and(|prev| prev == text || prev.trim() == text.trim())
                {
                    return intents;
                }
                self.last_user_prompt = Some(text.clone());
                self.flush_active_stream();
                self.flush_active_thought();
                self.flush_active_exec();
                self.commit_cell(event_translator::build_user_cell(text));
            }
            NormalizedSessionEvent::MessageChunk { text } => {
                self.last_user_prompt = None;
                self.flush_active_thought();
                self.flush_active_exec();
                let cwd = PathBuf::from(&self.telemetry.workspace);
                let width = Some(usize::from(self.viewport_width).saturating_sub(2));
                let sc = self.stream_controller.get_or_insert_with(|| {
                    StreamController::new_with_inline_visualizations(
                        width,
                        &cwd,
                        HistoryRenderMode::Rich,
                        None,
                    )
                });
                sc.push(&text);
                self.live_tail_revision = self.live_tail_revision.wrapping_add(1);
                // Commit immediately-ready wrapped markdown lines so scrollback stays live.
                let (cell, _) = sc.on_commit_tick();
                if let Some(cell) = cell {
                    self.commit_cell(cell);
                }
                self.ensure_status_indicator("Responding");
            }
            NormalizedSessionEvent::ThoughtChunk { text } => {
                self.last_user_prompt = None;
                self.active_thought.push_str(&text);
                self.ensure_status_indicator("Thinking");
            }
            NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id,
                title,
                kind,
                status,
                detail,
                locations,
            } => {
                self.last_user_prompt = None;
                self.flush_active_stream();
                self.flush_active_thought();
                let display_title = title.unwrap_or_else(|| format!("tool:{tool_call_id}"));
                let call_exists = self
                    .active_exec_cell
                    .as_ref()
                    .is_some_and(|c| c.iter_calls().any(|x| x.call_id == tool_call_id));

                if !call_exists {
                    let call = event_translator::build_exec_call(
                        tool_call_id.clone(),
                        display_title.clone(),
                        kind.as_ref(),
                        &locations,
                    );
                    if let Some(existing) = &mut self.active_exec_cell {
                        if !existing.add_call(
                            call.call_id.clone(),
                            call.command.clone(),
                            call.parsed.clone(),
                            call.source,
                            call.interaction_input.clone(),
                        ) {
                            self.flush_active_exec();
                            self.active_exec_cell =
                                Some(ExecCell::new(call, self.animations_enabled));
                        }
                    } else {
                        self.active_exec_cell = Some(ExecCell::new(call, self.animations_enabled));
                    }
                }

                if let Some(st) = status {
                    if let Some(exit_code) = event_translator::tool_status_exit_code(&st) {
                        if let Some(exec) = &mut self.active_exec_cell {
                            event_translator::finish_exec_call(
                                exec,
                                &tool_call_id,
                                exit_code,
                                detail,
                            );
                            if exec.should_flush() {
                                self.flush_active_exec();
                            }
                        }
                    } else if let Some(d) = detail
                        && let Some(exec) = &mut self.active_exec_cell
                    {
                        exec.append_output(&tool_call_id, &d);
                    }
                }
                self.live_tail_revision = self.live_tail_revision.wrapping_add(1);
                self.ensure_status_indicator(&format!("Running {display_title}"));
            }
            NormalizedSessionEvent::ToolCallOutputDelta { tool_call_id, text } => {
                if let Some(exec) = &mut self.active_exec_cell {
                    exec.append_output(&tool_call_id, &text);
                    self.live_tail_revision = self.live_tail_revision.wrapping_add(1);
                }
            }
            NormalizedSessionEvent::IdentityBundleRefreshed { .. } => {}
            NormalizedSessionEvent::ListeningPortsChanged { ports } => {
                let prev_ports: Vec<u16> = self
                    .telemetry
                    .listening_ports
                    .iter()
                    .map(|p| p.port)
                    .collect();
                for p in &ports {
                    if !prev_ports.contains(&p.port) {
                        let proc_suffix = p
                            .process_name
                            .as_deref()
                            .map(|n| format!(" ({n})"))
                            .unwrap_or_default();
                        self.push_info_notice(format!(
                            "Port {}{proc_suffix} listening on {} — run `/open {}` to tunnel over Mux v3",
                            p.port, self.telemetry.host_alias, p.port
                        ));
                    }
                }
                self.telemetry.listening_ports = ports;
            }
            NormalizedSessionEvent::CheckpointCaptured { checkpoint } => {
                self.push_info_notice(format!(
                    "Checkpoint saved: Turn {} ({})",
                    checkpoint.turn_number,
                    &checkpoint.commit_sha[..checkpoint.commit_sha.len().min(7)],
                ));
            }
            NormalizedSessionEvent::ToolCallDiff { diffs, .. } => {
                self.flush_active_stream();
                self.flush_active_exec();
                let width = usize::from(self.viewport_width.max(40));
                let cell = event_translator::build_tool_diff_cell(
                    &diffs,
                    &self.telemetry.workspace,
                    width,
                );
                self.commit_cell(cell);
            }
            NormalizedSessionEvent::PlanUpdate { entries } => {
                self.flush_active_stream();
                self.latest_plan = entries.clone();
                self.commit_cell(event_translator::build_plan_cell(&entries));
            }
            NormalizedSessionEvent::PermissionRequested {
                approval_id,
                tool_call_id,
                title,
                locations,
                options,
                ..
            } => {
                self.flush_active_stream();
                self.telemetry.session_status = SessionStatus::WaitingApproval;
                let req = event_translator::build_permission_request(
                    approval_id,
                    tool_call_id,
                    title,
                    &locations,
                    options,
                );
                let readonly = self.readonly_guard.is_read_only();
                self.approval_view = Some(ApprovalView::new(req, readonly));
                self.ensure_status_indicator("Waiting for permission approval");
            }
            NormalizedSessionEvent::PermissionResolved {
                approval_id,
                decision,
            } => {
                if self
                    .approval_view
                    .as_ref()
                    .is_some_and(|v| v.request().request_id == approval_id)
                {
                    self.approval_view = None;
                }
                let summary = match decision {
                    PermissionDecision::Selected(id) => format!("approved ({id})"),
                    PermissionDecision::Cancelled => "denied / cancelled".to_string(),
                };
                self.commit_cell(event_translator::build_system_pill_cell(
                    "Permission",
                    summary,
                    Color::Green,
                ));
            }
            NormalizedSessionEvent::TurnCompleted { stop_reason } => {
                self.last_user_prompt = None;
                self.flush_active_thought();
                self.flush_active_exec();
                self.flush_active_stream();
                self.telemetry.session_status = SessionStatus::Idle;
                self.composer.set_task_running(false);
                self.status_indicator = None;
                let norm = stop_reason.trim().to_ascii_lowercase();
                if !norm.is_empty()
                    && norm != "end_turn"
                    && norm != "endturn"
                    && norm != "completed"
                {
                    self.commit_cell(event_translator::build_system_pill_cell(
                        "Turn",
                        format!("completed ({stop_reason})"),
                        Color::DarkGray,
                    ));
                }
                // Dequeue next queued prompt if we are the Controller
                if !self.readonly_guard.is_read_only()
                    && let Some(next_prompt) = self.queued_prompts.pop_front()
                {
                    intents.push(BridgeIntent::SubmitPrompt(next_prompt));
                }
            }
            NormalizedSessionEvent::Notice { level, message } => {
                self.commit_cell(event_translator::build_notice_cell(&level, message));
            }
            NormalizedSessionEvent::AuthRequired { message } => {
                self.telemetry.session_status = SessionStatus::WaitingApproval;
                self.commit_cell(Box::new(new_warning_event(format!(
                    "Authentication required: {message} — run /secret to configure local OS keyring"
                ))));
                intents.push(BridgeIntent::OpenSecretModal);
            }
            NormalizedSessionEvent::AgentExited {
                exit_code,
                stderr_tail,
            } => {
                self.flush_active_stream();
                self.flush_active_exec();
                self.telemetry.session_status = SessionStatus::Closed;
                self.composer.set_task_running(false);
                self.status_indicator = None;
                let detail = if stderr_tail.trim().is_empty() {
                    format!("Remote agent exited (code: {exit_code:?})")
                } else {
                    format!(
                        "Remote agent exited (code: {exit_code:?}): {}",
                        stderr_tail.trim()
                    )
                };
                self.commit_cell(Box::new(new_error_event(detail)));
            }
            NormalizedSessionEvent::ControllerChanged {
                new_controller,
                reason,
            } => {
                self.readonly_guard.controller_id = new_controller.clone();
                let who = new_controller.as_deref().unwrap_or("none");
                self.commit_cell(event_translator::build_system_pill_cell(
                    "Controller",
                    format!("active controller: {who} ({reason})"),
                    Color::Cyan,
                ));
            }
            NormalizedSessionEvent::DetachedByTakeover { by_client } => {
                self.set_role(AttachmentRole::Observer, Some(by_client.clone()));
                self.readonly_guard.takeover_toast = Some(format!(
                    "Control transferred to {by_client}; switched to Read-Only Observer"
                ));
                self.commit_cell(Box::new(new_warning_event(format!(
                    "Another client ({by_client}) took over control — now watching in [ReadOnly Observer] mode. Press Ctrl+K or /takeover to reclaim control."
                ))));
            }
            NormalizedSessionEvent::BrokerDisconnected { message } => {
                self.commit_cell(Box::new(new_warning_event(format!(
                    "Model B broker disconnected: {message}"
                ))));
            }
            NormalizedSessionEvent::AvailableCommandsUpdated { commands } => {
                self.composer.set_agent_commands(commands);
            }
            NormalizedSessionEvent::CurrentModeUpdated { mode_id } => {
                self.telemetry.current_mode = Some(mode_id);
            }
            NormalizedSessionEvent::ConfigOptionsUpdated { options } => {
                self.apply_config_options(options);
            }
            NormalizedSessionEvent::UsageUpdated {
                used_tokens,
                context_size,
                cost_amount,
                cost_currency,
                input_tokens,
                output_tokens,
                cached_input_tokens,
                reasoning_tokens,
                rate_limit_summary,
            } => {
                if used_tokens > 0 || context_size > 0 {
                    self.telemetry.used_tokens = Some(used_tokens);
                    self.telemetry.context_size = Some(context_size);
                }
                if cost_amount.is_some() {
                    self.telemetry.cost_amount = cost_amount;
                }
                if cost_currency.is_some() {
                    self.telemetry.cost_currency = cost_currency;
                }
                if input_tokens.is_some() {
                    self.telemetry.input_tokens = input_tokens;
                }
                if output_tokens.is_some() {
                    self.telemetry.output_tokens = output_tokens;
                }
                if cached_input_tokens.is_some() {
                    self.telemetry.cached_input_tokens = cached_input_tokens;
                }
                if reasoning_tokens.is_some() {
                    self.telemetry.reasoning_tokens = reasoning_tokens;
                }
                if rate_limit_summary.is_some() {
                    self.telemetry.rate_limit_summary = rate_limit_summary;
                }
            }
        }
        intents
    }

    /// Apply updated ACP session config options and sync telemetry fields.
    pub fn apply_config_options(&mut self, options: Vec<SessionConfigOptionSummary>) {
        if let Some(model_opt) = options
            .iter()
            .find(|o| o.category.as_deref() == Some("model") || o.config_id == "model")
            && !model_opt.current_value.is_empty()
        {
            self.telemetry.active_model = Some(model_opt.current_value.clone());
        }
        if let Some(effort_opt) = options.iter().find(|o| {
            o.category.as_deref() == Some("thought_level")
                || o.config_id == "reasoning_effort"
                || o.config_id == "effort"
        }) && !effort_opt.current_value.is_empty()
        {
            self.telemetry.reasoning_effort = Some(effort_opt.current_value.clone());
        }
        if let Some(mode_opt) = options
            .iter()
            .find(|o| o.category.as_deref() == Some("mode") || o.config_id == "mode")
            && !mode_opt.current_value.is_empty()
        {
            self.telemetry.current_mode = Some(mode_opt.current_value.clone());
        }
        self.config_options = options;
    }

    /// Handle a terminal mouse event in fullscreen owned-screen mode (wheel scroll,
    /// drag selection, double/triple-click, Shift-click extend, follow pill).
    pub fn handle_mouse_event(&mut self, mouse: MouseEvent) -> Vec<BridgeIntent> {
        let mut intents = Vec::new();
        if !self.owned_screen
            || self.overlay.is_some()
            || self.sessions_modal.is_some()
            || self.secret_modal.is_some()
            || self.list_picker.is_some()
        {
            return intents;
        }
        if let Some(action) = self.transcript_view.handle_mouse(mouse, &self.history) {
            self.handle_transcript_view_action(action, &mut intents);
        }
        intents
    }

    fn handle_transcript_view_action(
        &mut self,
        action: ViewAction,
        intents: &mut Vec<BridgeIntent>,
    ) {
        let selection_copy = self.transcript_view.selection_copy(&action);
        match action {
            ViewAction::CopyOnSelect(text)
            | ViewAction::Copy(text)
            | ViewAction::PrimarySelection(text) => {
                intents.push(BridgeIntent::CopySelection {
                    text,
                    copy_clipboard: selection_copy.copies_clipboard(),
                    publish_primary: selection_copy.publishes_primary(),
                    clear_selection: selection_copy.clear_selection(),
                });
            }
            ViewAction::CopyAndFollow(text) => {
                self.transcript_view.jump_to_latest();
                intents.push(BridgeIntent::CopySelection {
                    text,
                    copy_clipboard: selection_copy.copies_clipboard(),
                    publish_primary: selection_copy.publishes_primary(),
                    clear_selection: selection_copy.clear_selection(),
                });
            }
            ViewAction::Changed
            | ViewAction::ExitSelectMode
            | ViewAction::OpenAgent(_)
            | ViewAction::OpenLink(_)
            | ViewAction::OpenDocument(_) => {}
        }
    }

    /// Handle a terminal paste event.
    pub fn handle_paste(&mut self, text: String) -> Vec<BridgeIntent> {
        let mut intents = Vec::new();
        if self.overlay.is_some() || self.sessions_modal.is_some() || self.secret_modal.is_some() {
            return intents;
        }
        if let Some(picker) = &mut self.list_picker {
            let _ = picker.handle_paste(text);
            return intents;
        }
        let action = self.composer.handle_paste(text);
        self.handle_composer_action(action, &mut intents);
        intents
    }

    fn drain_app_events(&mut self, intents: &mut Vec<BridgeIntent>) {
        let pending = {
            let Ok(mut guard) = self.app_events.lock() else {
                return;
            };
            std::mem::take(&mut *guard)
        };
        for ev in pending {
            match ev {
                AppEvent::SelectConfigOption {
                    config_id,
                    value,
                    chain_reasoning,
                } => {
                    intents.push(BridgeIntent::SetConfigOption {
                        config_id: config_id.clone(),
                        value: value.clone(),
                    });
                    if chain_reasoning && self.find_reasoning_option().is_some() {
                        self.open_reasoning_picker();
                    }
                }
                AppEvent::SelectMode(mode_id) => {
                    intents.push(BridgeIntent::SetMode(mode_id));
                }
                AppEvent::RewindToCheckpoint(turn_number) => {
                    intents.push(BridgeIntent::RewindToTurn(turn_number));
                }
                _ => {}
            }
        }
    }

    /// Handle a terminal key event and return any side-effect intents.
    pub fn handle_key_event(&mut self, key: KeyEvent) -> Vec<BridgeIntent> {
        if key.kind == KeyEventKind::Release {
            return Vec::new();
        }
        let mut intents = Vec::new();

        // 1. Secret modal takes priority
        if let Some(modal) = &mut self.secret_modal {
            match modal.handle_key(key) {
                SecretModalAction::None => {}
                SecretModalAction::Close => {
                    self.secret_modal = None;
                }
                SecretModalAction::SaveSecret { api, secret } => {
                    intents.push(BridgeIntent::SaveSecretToKeyring { api, secret });
                }
                SecretModalAction::DeleteSecret(api) => {
                    intents.push(BridgeIntent::DeleteSecretFromKeyring(api));
                }
            }
            return intents;
        }

        // 2. Sessions switcher modal
        if let Some(modal) = &mut self.sessions_modal {
            match modal.handle_key(key) {
                SessionsOverlayAction::None => {}
                SessionsOverlayAction::Close => {
                    self.sessions_modal = None;
                }
                SessionsOverlayAction::AttachReadOnly(session_id) => {
                    self.sessions_modal = None;
                    intents.push(BridgeIntent::SwitchSession {
                        session_id,
                        takeover: false,
                    });
                }
                SessionsOverlayAction::AttachTakeover(session_id) => {
                    self.sessions_modal = None;
                    intents.push(BridgeIntent::SwitchSession {
                        session_id,
                        takeover: true,
                    });
                }
            }
            return intents;
        }

        // 3. Fullscreen pager overlay (Transcript / Diff / Audit / Hosts)
        if let Some(overlay) = &mut self.overlay {
            let viewport = Rect::new(0, 0, self.viewport_width, 30);
            match overlay {
                Overlay::Transcript(t) => t.handle_key_event(viewport, key),
                Overlay::Static(s) => s.handle_key_event(viewport, key),
            }
            if let Some(text) = overlay.take_copy_request() {
                intents.push(BridgeIntent::CopyToClipboard {
                    label: "overlay".into(),
                    text,
                });
            }
            if overlay.is_done() {
                self.overlay = None;
            }
            return intents;
        }

        // 4. Interactive bottom-pane picker (/model, /reasoning, /mode)
        if let Some(picker) = &mut self.list_picker {
            if matches!(
                (key.code, key.modifiers),
                (KeyCode::Char('c'), KeyModifiers::CONTROL)
            ) {
                picker.on_ctrl_c();
            } else {
                picker.handle_key_event(key);
            }
            let done = picker.is_complete();
            if done {
                self.list_picker = None;
            }
            self.drain_app_events(&mut intents);
            return intents;
        }

        // 5. Global hotkeys
        match (key.code, key.modifiers) {
            (KeyCode::Char('c'), KeyModifiers::CONTROL) => {
                if self.is_task_running() && !self.readonly_guard.is_read_only() {
                    intents.push(BridgeIntent::CancelTurn);
                } else {
                    intents.push(BridgeIntent::Quit);
                }
                return intents;
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) if self.composer.is_empty() => {
                intents.push(BridgeIntent::Detach);
                return intents;
            }
            (KeyCode::Char('t'), KeyModifiers::CONTROL) => {
                self.open_transcript_overlay();
                return intents;
            }
            (KeyCode::Char('g'), KeyModifiers::CONTROL) => {
                intents.push(BridgeIntent::RequestRemoteGitDiff);
                return intents;
            }
            (KeyCode::Char('s'), KeyModifiers::CONTROL) => {
                intents.push(BridgeIntent::RequestListSessions);
                return intents;
            }
            (KeyCode::Char('k'), KeyModifiers::CONTROL) if self.readonly_guard.is_read_only() => {
                intents.push(BridgeIntent::RequestTakeover);
                return intents;
            }
            (KeyCode::Char('o'), KeyModifiers::CONTROL) => {
                self.open_transcript_overlay();
                return intents;
            }
            (KeyCode::Char('l'), KeyModifiers::CONTROL) => {
                intents.push(BridgeIntent::ClearTerminal);
                return intents;
            }
            (KeyCode::Esc, KeyModifiers::NONE)
                if !self.composer.has_popup() && self.approval_view.is_none() =>
            {
                if self.owned_screen && !self.transcript_view.is_following() {
                    self.transcript_view.jump_to_latest();
                    return intents;
                }
                if self.is_task_running() && !self.readonly_guard.is_read_only() {
                    intents.push(BridgeIntent::CancelTurn);
                }
                return intents;
            }
            _ => {}
        }

        // 6. Permission approval view
        if let Some(view) = &mut self.approval_view {
            if let Some(outcome) = view.handle_key(key) {
                self.approval_view = None;
                match outcome {
                    ApprovalOutcome::Selected {
                        request_id,
                        decision,
                    } => {
                        intents.push(BridgeIntent::ResolvePermission {
                            approval_id: request_id,
                            decision,
                        });
                    }
                    ApprovalOutcome::DeniedWithFeedback {
                        request_id,
                        feedback,
                    } => {
                        intents.push(BridgeIntent::DenyPermissionWithFeedback {
                            approval_id: request_id,
                            feedback,
                        });
                    }
                }
            }
            return intents;
        }

        // 7. Fullscreen TranscriptView navigation & selection keys (PgUp/PgDn/Ctrl+Home/Ctrl+End/Copy)
        if self.owned_screen
            && !self.composer.has_popup()
            && (self.transcript_view.owns_interaction_key(key)
                || matches!(key.code, KeyCode::PageUp | KeyCode::PageDown))
            && let Some(action) = self.transcript_view.handle_key(key, &self.history)
        {
            self.handle_transcript_view_action(action, &mut intents);
            return intents;
        }

        // 8. Multi-line composer
        let action = self.composer.handle_key_event(key);
        self.handle_composer_action(action, &mut intents);
        intents
    }

    fn handle_composer_action(&mut self, action: ComposerAction, intents: &mut Vec<BridgeIntent>) {
        match action {
            ComposerAction::None => {}
            ComposerAction::SubmittedPrompt(prompt) => {
                intents.push(BridgeIntent::SubmitPrompt(prompt));
            }
            ComposerAction::SubmittedPromptWithAttachments { text, attachments } => {
                intents.push(BridgeIntent::SubmitPromptWithAttachments { text, attachments });
            }
            ComposerAction::QueuedPrompt(prompt) => {
                self.queued_prompts.push_back(prompt);
            }
            ComposerAction::RequestRemoteFileSearch(query) => {
                intents.push(BridgeIntent::RequestRemoteFileSearch(query));
            }
            ComposerAction::PasteClipboard => {
                intents.push(BridgeIntent::PasteFromClipboard);
            }
            ComposerAction::ReadOnlyBlocked => {
                self.push_warning_notice(
                    "Read-only observer mode: press Ctrl+K or run /takeover to assume control.",
                );
            }
            ComposerAction::AgentCommand { name, args } => {
                let prompt = if args.is_empty() {
                    format!("/{name}")
                } else {
                    format!("/{name} {args}")
                };
                intents.push(BridgeIntent::SubmitPrompt(prompt));
            }
            ComposerAction::BuiltinCommand { command, args } => {
                self.dispatch_builtin_command(command, args, intents);
            }
        }
    }

    fn dispatch_builtin_command(
        &mut self,
        command: SlashCommand,
        args: String,
        intents: &mut Vec<BridgeIntent>,
    ) {
        match command {
            SlashCommand::Sessions => intents.push(BridgeIntent::RequestListSessions),
            SlashCommand::Hosts => intents.push(BridgeIntent::RequestHostsList),
            SlashCommand::Mounts => intents.push(BridgeIntent::RequestMountsList),
            SlashCommand::Diff => intents.push(BridgeIntent::RequestRemoteGitDiff),
            SlashCommand::Plan => {
                if self.latest_plan.is_empty() {
                    self.push_info_notice("No active plan reported by the agent yet.");
                } else {
                    let cell = event_translator::build_plan_cell(&self.latest_plan);
                    let lines = cell.display_lines(self.viewport_width);
                    self.overlay = Some(Overlay::new_static_with_lines(
                        lines,
                        "Current Agent Plan".to_string(),
                        self.keymap.pager.clone(),
                    ));
                }
            }
            SlashCommand::Model => {
                if args.is_empty() {
                    self.open_model_picker();
                } else {
                    let config_id = self
                        .find_model_option()
                        .map(|o| o.config_id.clone())
                        .unwrap_or_else(|| "model".to_string());
                    intents.push(BridgeIntent::SetConfigOption {
                        config_id,
                        value: args,
                    });
                }
            }
            SlashCommand::Reasoning => {
                if args.is_empty() {
                    self.open_reasoning_picker();
                } else {
                    let config_id = self
                        .find_reasoning_option()
                        .map(|o| o.config_id.clone())
                        .unwrap_or_else(|| "reasoning_effort".to_string());
                    intents.push(BridgeIntent::SetConfigOption {
                        config_id,
                        value: args,
                    });
                }
            }
            SlashCommand::Mode => {
                if args.is_empty() {
                    self.open_mode_picker();
                } else {
                    intents.push(BridgeIntent::SetMode(args));
                }
            }
            SlashCommand::Usage => {
                self.commit_cell(event_translator::build_usage_card_cell(
                    &self.telemetry,
                    &self.config_options,
                    self.last_seq,
                ));
            }
            SlashCommand::Takeover => intents.push(BridgeIntent::RequestTakeover),
            SlashCommand::Readonly => intents.push(BridgeIntent::RequestReadOnly),
            SlashCommand::Worktree => {
                let wt = self
                    .telemetry
                    .worktree_name
                    .as_deref()
                    .unwrap_or("(main workspace)");
                let branch = self.telemetry.git_branch.as_deref().unwrap_or("unknown");
                self.push_info_notice(format!(
                    "Workspace: {} | Branch: {branch} | Worktree: {wt}",
                    self.telemetry.workspace
                ));
            }
            SlashCommand::Undo => {
                intents.push(BridgeIntent::UndoLastTurn);
            }
            SlashCommand::Rewind => {
                if let Some(turn) = args
                    .split_whitespace()
                    .next()
                    .and_then(|s| s.parse::<u32>().ok())
                {
                    intents.push(BridgeIntent::RewindToTurn(turn));
                } else {
                    intents.push(BridgeIntent::OpenRewindPicker);
                }
            }
            SlashCommand::Fork => {
                let mut parts = args.split_whitespace();
                match parts.next().and_then(|s| s.parse::<u32>().ok()) {
                    Some(turn_number) => {
                        let name = parts.next().map(str::to_string);
                        intents.push(BridgeIntent::ForkCheckpoint { turn_number, name });
                    }
                    None => {
                        self.push_info_notice("Usage: /fork <turn_number> [worktree-name]");
                    }
                }
            }
            SlashCommand::Ports => {
                intents.push(BridgeIntent::RequestListPorts);
            }
            SlashCommand::Open => {
                let mut parts = args.split_whitespace();
                match parts.next().and_then(|s| s.parse::<u16>().ok()) {
                    Some(remote_port) => {
                        let local_port = parts.next().and_then(|s| s.parse::<u16>().ok());
                        intents.push(BridgeIntent::OpenPortTunnel {
                            remote_port,
                            local_port,
                        });
                    }
                    None => {
                        self.push_info_notice("Usage: /open <remote_port> [local_port]");
                    }
                }
            }
            SlashCommand::Attach => {
                if args.is_empty() {
                    self.push_info_notice("Usage: /attach <local-file-path>");
                } else {
                    intents.push(BridgeIntent::UploadAttachmentPath(args));
                }
            }
            SlashCommand::Secret => intents.push(BridgeIntent::OpenSecretModal),
            SlashCommand::Auth => {
                self.push_info_notice(format!(
                    "Auth mode: {:?} | Use /secret to manage local Model B OS keyring credentials.",
                    self.telemetry.auth_mode
                ));
            }
            SlashCommand::Audit => {
                let limit = args.parse::<usize>().unwrap_or(50).clamp(1, 500);
                intents.push(BridgeIntent::RequestAuditTail { limit });
            }
            SlashCommand::Transcript => self.open_transcript_overlay(),
            SlashCommand::Copy => {
                if let Some(text) = &self.last_assistant_markdown {
                    intents.push(BridgeIntent::CopyToClipboard {
                        label: "last response".into(),
                        text: text.clone(),
                    });
                } else {
                    self.push_info_notice("No assistant response to copy yet.");
                }
            }
            SlashCommand::Status => {
                let role = event_translator::role_label(self.telemetry.role);
                let tokens = match (self.telemetry.used_tokens, self.telemetry.context_size) {
                    (Some(u), Some(c)) if c > 0 => format!("{u}/{c} tokens"),
                    _ => "n/a".to_string(),
                };
                self.push_info_notice(format!(
                    "Session {} on {} | agent={} | role={role} | status={:?} | ctx={tokens} | seq={}",
                    &self.telemetry.session_id.to_string()[..8],
                    self.telemetry.host_alias,
                    self.telemetry.agent_id,
                    self.telemetry.session_status,
                    self.last_seq,
                ));
            }
            SlashCommand::Clear => intents.push(BridgeIntent::ClearTerminal),
            SlashCommand::Detach => intents.push(BridgeIntent::Detach),
            SlashCommand::Quit | SlashCommand::Exit => intents.push(BridgeIntent::Quit),
        }
    }

    fn find_model_option(&self) -> Option<&SessionConfigOptionSummary> {
        self.config_options
            .iter()
            .find(|o| o.category.as_deref() == Some("model") || o.config_id == "model")
    }

    fn find_reasoning_option(&self) -> Option<&SessionConfigOptionSummary> {
        self.config_options.iter().find(|o| {
            o.category.as_deref() == Some("thought_level")
                || o.config_id == "reasoning_effort"
                || o.config_id == "effort"
        })
    }

    fn find_mode_option(&self) -> Option<&SessionConfigOptionSummary> {
        self.config_options
            .iter()
            .find(|o| o.category.as_deref() == Some("mode") || o.config_id == "mode")
    }

    pub fn open_model_picker(&mut self) {
        let Some(opt) = self.find_model_option().cloned() else {
            let current = self
                .telemetry
                .active_model
                .as_deref()
                .unwrap_or(&self.telemetry.agent_id);
            self.push_info_notice(format!(
                "Agent has not advertised selectable models yet (active: {current}). You can pass `/model <id>` directly."
            ));
            return;
        };
        let has_reasoning = self.find_reasoning_option().is_some();
        let config_id = opt.config_id.clone();
        let initial_selected_idx = opt
            .choices
            .iter()
            .position(|c| c.value == opt.current_value);
        let items: Vec<SelectionItem> = opt
            .choices
            .into_iter()
            .map(|choice| {
                let is_current = choice.value == opt.current_value;
                let cid = config_id.clone();
                let val = choice.value.clone();
                let search_value = Some(format!("{} {}", choice.name, choice.value));
                SelectionItem {
                    name: choice.name,
                    description: choice.description,
                    category_tag: choice.group,
                    is_current,
                    dismiss_on_select: true,
                    search_value,
                    actions: vec![Box::new(move |tx: &AppEventSender| {
                        tx.send(AppEvent::SelectConfigOption {
                            config_id: cid.clone(),
                            value: val.clone(),
                            chain_reasoning: has_reasoning,
                        });
                    })],
                    ..SelectionItem::default()
                }
            })
            .collect();
        let params = SelectionViewParams {
            title: Some("Select Model".to_string()),
            subtitle: Some("Type to filter · ↑/↓ navigate · Enter select · Esc cancel".to_string()),
            is_searchable: true,
            search_placeholder: Some("Search models...".to_string()),
            initial_selected_idx,
            items,
            ..SelectionViewParams::default()
        };
        self.list_picker = Some(ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        ));
    }

    pub fn open_reasoning_picker(&mut self) {
        let Some(opt) = self.find_reasoning_option().cloned() else {
            self.push_info_notice(
                "Agent has not advertised reasoning effort levels. Pass `/reasoning <level>` directly if supported.",
            );
            return;
        };
        let config_id = opt.config_id.clone();
        let initial_selected_idx = opt
            .choices
            .iter()
            .position(|c| c.value == opt.current_value);
        let items: Vec<SelectionItem> = opt
            .choices
            .into_iter()
            .map(|choice| {
                let is_current = choice.value == opt.current_value;
                let cid = config_id.clone();
                let val = choice.value.clone();
                SelectionItem {
                    name: choice.name,
                    description: choice.description,
                    is_current,
                    dismiss_on_select: true,
                    actions: vec![Box::new(move |tx: &AppEventSender| {
                        tx.send(AppEvent::SelectConfigOption {
                            config_id: cid.clone(),
                            value: val.clone(),
                            chain_reasoning: false,
                        });
                    })],
                    ..SelectionItem::default()
                }
            })
            .collect();
        let params = SelectionViewParams {
            title: Some("Select Reasoning Effort".to_string()),
            subtitle: Some("↑/↓ navigate · Enter select · Esc keep current".to_string()),
            initial_selected_idx,
            items,
            ..SelectionViewParams::default()
        };
        self.list_picker = Some(ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        ));
    }

    pub fn open_mode_picker(&mut self) {
        let (choices, current_value) = if let Some(opt) = self.find_mode_option().cloned() {
            (
                opt.choices
                    .into_iter()
                    .map(|c| (c.value, c.name, c.description))
                    .collect::<Vec<_>>(),
                opt.current_value,
            )
        } else {
            (
                vec![
                    (
                        "ask".to_string(),
                        "Ask".to_string(),
                        Some("Prompt before edits and commands".to_string()),
                    ),
                    (
                        "accept_edits".to_string(),
                        "Accept Edits".to_string(),
                        Some("Auto-approve file edits".to_string()),
                    ),
                    (
                        "plan".to_string(),
                        "Plan".to_string(),
                        Some("Read-only planning mode".to_string()),
                    ),
                    (
                        "bypass".to_string(),
                        "Bypass".to_string(),
                        Some("Auto-approve all permissions".to_string()),
                    ),
                ],
                self.telemetry
                    .current_mode
                    .clone()
                    .unwrap_or_else(|| "ask".to_string()),
            )
        };
        let initial_selected_idx = choices.iter().position(|(v, _, _)| *v == current_value);
        let items: Vec<SelectionItem> = choices
            .into_iter()
            .map(|(value, name, description)| {
                let is_current = value == current_value;
                let mode_val = value.clone();
                SelectionItem {
                    name,
                    description,
                    is_current,
                    dismiss_on_select: true,
                    actions: vec![Box::new(move |tx: &AppEventSender| {
                        tx.send(AppEvent::SelectMode(mode_val.clone()));
                    })],
                    ..SelectionItem::default()
                }
            })
            .collect();
        let params = SelectionViewParams {
            title: Some("Select Session Mode".to_string()),
            subtitle: Some("↑/↓ navigate · Enter select · Esc cancel".to_string()),
            initial_selected_idx,
            items,
            ..SelectionViewParams::default()
        };
        self.list_picker = Some(ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        ));
    }

    pub fn open_rewind_picker(&mut self, checkpoints: Vec<ra_proto::CheckpointSummary>) {
        if checkpoints.is_empty() {
            self.push_info_notice("No checkpoints captured for this session yet.");
            return;
        }
        let items: Vec<SelectionItem> = checkpoints
            .into_iter()
            .rev()
            .map(|cp| {
                let turn = cp.turn_number;
                let short_sha = &cp.commit_sha[..cp.commit_sha.len().min(7)];
                let stats = if cp.files_changed > 0 {
                    format!(
                        " · +{} -{} ({} files)",
                        cp.added, cp.removed, cp.files_changed
                    )
                } else {
                    String::new()
                };
                SelectionItem {
                    name: format!("Turn {turn} [{short_sha}]{stats}"),
                    description: Some(cp.prompt_preview),
                    dismiss_on_select: true,
                    actions: vec![Box::new(move |tx: &AppEventSender| {
                        tx.send(AppEvent::RewindToCheckpoint(turn));
                    })],
                    ..SelectionItem::default()
                }
            })
            .collect();
        let params = SelectionViewParams {
            title: Some("Rewind Workspace Checkpoint".to_string()),
            subtitle: Some("↑/↓ navigate · Enter restore snapshot · Esc cancel".to_string()),
            is_searchable: true,
            search_placeholder: Some("Filter turns...".to_string()),
            items,
            ..SelectionViewParams::default()
        };
        self.list_picker = Some(ListSelectionView::new(
            params,
            self.app_event_tx.clone(),
            self.keymap.list.clone(),
        ));
    }

    fn ensure_status_indicator(&mut self, header: &str) {
        if self.status_indicator.is_none() {
            self.status_timer.reset(std::time::Duration::ZERO);
            let mut ind = StatusIndicatorWidget::new(
                AppEventSender::noop(),
                self.frame_requester.clone(),
                self.animations_enabled,
                TuiEffects::default(),
            );
            ind.update_header(header.to_string());
            self.status_indicator = Some(ind);
        }
    }

    fn flush_active_stream(&mut self) {
        if let Some(mut sc) = self.stream_controller.take() {
            let (cell, source) = sc.finalize();
            if let Some(src) = source {
                self.last_assistant_markdown = Some(src.clone());
                if cell.is_none() && !src.trim().is_empty() {
                    let cwd = PathBuf::from(&self.telemetry.workspace);
                    let md_cell =
                        AgentMarkdownCell::new_with_inline_visualizations(src, &cwd, None);
                    self.commit_cell(Box::new(md_cell));
                    return;
                }
            }
            if let Some(cell) = cell {
                self.commit_cell(cell);
            }
        }
    }

    fn flush_active_thought(&mut self) {
        if !self.active_thought.trim().is_empty() {
            let thought = std::mem::take(&mut self.active_thought);
            self.commit_cell(event_translator::build_thought_cell(&thought));
        } else {
            self.active_thought.clear();
        }
    }

    fn flush_active_exec(&mut self) {
        if let Some(exec) = self.active_exec_cell.take() {
            self.commit_cell(Box::new(exec));
        }
    }

    fn commit_cell(&mut self, cell: Box<dyn HistoryCell>) {
        let arc: Arc<dyn HistoryCell> = Arc::from(cell);
        let lines = arc.display_lines(self.viewport_width);
        if !lines.is_empty() {
            if !self.history.is_empty() && !arc.is_stream_continuation() {
                self.pending_scrollback.push(Line::from(""));
            }
            self.pending_scrollback.extend(lines);
        }
        if let Some(Overlay::Transcript(t)) = &mut self.overlay {
            t.push_cell(Arc::clone(&arc));
        }
        self.history.push(arc);
    }

    fn sync_transcript_live_tail(&mut self, width: u16) {
        let has_stream = self
            .stream_controller
            .as_ref()
            .is_some_and(StreamController::has_live_tail);
        let has_exec = self.active_exec_cell.is_some();
        if !has_stream && !has_exec {
            self.transcript_view.sync_live_tail(width, None, |_| None);
            return;
        }
        let is_stream_continuation = self
            .stream_controller
            .as_ref()
            .is_some_and(|sc| sc.has_live_tail() && !sc.tail_starts_stream());
        let key = ActiveCellTranscriptKey {
            cacheable: false,
            revision: self.live_tail_revision,
            is_stream_continuation,
        };
        let stream_tail_lines = self.stream_controller.as_ref().and_then(|sc| {
            if sc.has_live_tail() {
                let tail =
                    StreamingAgentTailCell::new(sc.current_tail_lines(), sc.tail_starts_stream());
                Some(tail.display_lines(width))
            } else {
                None
            }
        });
        let exec_lines = self
            .active_exec_cell
            .as_ref()
            .map(|exec| exec.display_lines(width));
        self.transcript_view.sync_live_tail(width, Some(key), |_| {
            let mut combined: Vec<HyperlinkLine> = Vec::new();
            if let Some(lines) = stream_tail_lines {
                combined.extend(lines.into_iter().map(HyperlinkLine::from));
            }
            if let Some(lines) = exec_lines {
                if !combined.is_empty() && !lines.is_empty() {
                    combined.push(HyperlinkLine::from(Line::from("")));
                }
                combined.extend(lines.into_iter().map(HyperlinkLine::from));
            }
            (!combined.is_empty()).then_some(combined)
        });
    }

    fn active_tail_height(&self, width: u16) -> u16 {
        let mut h = 0u16;
        if let Some(sc) = &self.stream_controller
            && sc.has_live_tail()
        {
            let tail =
                StreamingAgentTailCell::new(sc.current_tail_lines(), sc.tail_starts_stream());
            h = h.saturating_add(tail.desired_height(width).min(8));
        }
        if let Some(exec) = &self.active_exec_cell {
            h = h.saturating_add(exec.desired_height(width).min(8));
        }
        h
    }

    /// Desired inline viewport height for `tui.draw(height, ...)`.
    pub fn desired_inline_height(&self, width: u16) -> u16 {
        let header_h = 2u16;
        let banner_h = u16::from(self.readonly_guard.banner_line().is_some());
        let tail_h = self.active_tail_height(width);
        let status_h = self
            .status_indicator
            .as_ref()
            .map(|s| s.with_timer(&self.status_timer).desired_height(width))
            .unwrap_or(0);
        let queue_h = if self.queued_prompts.is_empty() { 0 } else { 1 };
        let bottom_h = if let Some(picker) = &self.list_picker {
            picker.desired_height(width).min(16)
        } else if let Some(approval) = &self.approval_view {
            approval.desired_height(width)
        } else {
            self.composer.desired_height(width)
        };
        let footer_h = 1u16;
        let modal_floor = if self.sessions_modal.is_some() || self.secret_modal.is_some() {
            16
        } else {
            0
        };
        (header_h + banner_h + tail_h + status_h + queue_h + bottom_h + footer_h).max(modal_floor)
    }

    /// Render the full widget (inline viewport OR alt-screen overlay) into `buf` and return cursor pos.
    pub fn render_into(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        self.set_viewport_width(area.width);
        if area.is_empty() {
            return None;
        }

        // Fullscreen overlay mode (`Ctrl+T` transcript, `Ctrl+G` diff, `/audit`, `/plan`)
        if let Some(overlay) = &mut self.overlay {
            overlay.render(area, buf);
            return None;
        }

        if self.owned_screen {
            return self.render_owned_screen(area, buf);
        }

        self.render_inline_viewport(area, buf)
    }

    fn render_owned_screen(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        let total_h = area.height;
        let statusline_h = u16::from(total_h >= 1);
        let mut remaining = total_h.saturating_sub(statusline_h);

        // Fixed bottom pane: ListSelectionView / ApprovalView / RemoteComposer
        let max_bottom = remaining.saturating_sub(2).max(1);
        let bottom_h = if let Some(picker) = &self.list_picker {
            picker.desired_height(area.width).min(max_bottom).min(18)
        } else if let Some(approval) = &self.approval_view {
            approval.desired_height(area.width).min(max_bottom)
        } else {
            self.composer.desired_height(area.width).min(max_bottom)
        };
        remaining = remaining.saturating_sub(bottom_h);

        let queue_h = if !self.queued_prompts.is_empty() && remaining > 0 {
            1
        } else {
            0
        };
        remaining = remaining.saturating_sub(queue_h);

        let banner_h = if self.readonly_guard.banner_line().is_some() && remaining > 0 {
            1
        } else {
            0
        };
        remaining = remaining.saturating_sub(banner_h);

        let shimmer_h = if let Some(ind) = &self.status_indicator {
            ind.with_timer(&self.status_timer)
                .desired_height(area.width)
                .min(remaining)
        } else {
            0
        };
        remaining = remaining.saturating_sub(shimmer_h);

        let gap_h = u16::from(remaining >= 2);
        let transcript_h = remaining.saturating_sub(gap_h);

        let mut y = area.y;

        // 1. Scrollable Codex TranscriptView (history + live streaming tail + active ExecCell)
        if transcript_h > 0 {
            let transcript_area = Rect::new(area.x, y, area.width, transcript_h);
            self.sync_transcript_live_tail(transcript_area.width);
            self.transcript_view
                .render(transcript_area, buf, &self.history);
            y = y.saturating_add(transcript_h);
        }

        // 2. Composer gap: "Copied N chars" toast + "↓ Back to bottom" pill
        if gap_h > 0 {
            let gap_area = Rect::new(area.x, y, area.width, gap_h);
            let _ =
                self.transcript_view
                    .render_composer_gap(Some(gap_area), None, buf, Instant::now());
            y = y.saturating_add(gap_h);
        } else {
            let _ = self
                .transcript_view
                .render_composer_gap(None, None, buf, Instant::now());
        }

        // 3. Shimmer status indicator
        if shimmer_h > 0
            && let Some(ind) = &self.status_indicator
        {
            ind.with_timer(&self.status_timer)
                .render(Rect::new(area.x, y, area.width, shimmer_h), buf);
            y = y.saturating_add(shimmer_h);
        }

        // 4. Read-only / takeover banner
        if banner_h > 0 {
            self.readonly_guard
                .render_banner(Rect::new(area.x, y, area.width, banner_h), buf);
            y = y.saturating_add(banner_h);
        }

        // 5. Queued prompt indicator
        if queue_h > 0 {
            let preview = self
                .queued_prompts
                .front()
                .map(String::as_str)
                .unwrap_or("");
            let line = Line::from(vec![
                Span::styled(
                    format!("  Queued ({}): ", self.queued_prompts.len()),
                    Style::default().fg(accent_color()).bold(),
                ),
                Span::styled(preview.to_string(), secondary_text_style()),
            ]);
            line.render(Rect::new(area.x, y, area.width, 1), buf);
            y = y.saturating_add(1);
        }

        // 6. Active bottom pane (ListSelectionView / ApprovalView / RemoteComposer)
        let mut cursor = None;
        if bottom_h > 0 {
            let bottom_area = Rect::new(area.x, y, area.width, bottom_h);
            if let Some(picker) = &self.list_picker {
                picker.render(bottom_area, buf);
            } else if let Some(approval) = &self.approval_view {
                approval.render(bottom_area, buf);
            } else {
                self.composer.render_with_state(bottom_area, buf);
                cursor = self.composer.cursor_position(bottom_area);
            }
            y = y.saturating_add(bottom_h);
        }

        // 7. 1-line live telemetry statusline
        if statusline_h > 0 && y < area.bottom() {
            self.telemetry
                .statusline_line(area.width)
                .render(Rect::new(area.x, y, area.width, 1), buf);
        }

        // 8. Centered modals (sessions switcher / Model B keyring modal)
        if let Some(modal) = &self.sessions_modal {
            modal.render(area, buf);
            cursor = None;
        }
        if let Some(modal) = &self.secret_modal {
            modal.render(area, buf);
            cursor = None;
        }

        cursor
    }

    fn render_inline_viewport(&mut self, area: Rect, buf: &mut Buffer) -> Option<(u16, u16)> {
        let mut y = area.y;

        // 1. Compact live telemetry header (2 lines)
        let header_h = 2u16.min(area.bottom().saturating_sub(y));
        if header_h > 0 {
            render_header(
                Rect::new(area.x, y, area.width, header_h),
                buf,
                &self.telemetry,
            );
            y = y.saturating_add(header_h);
        }

        // 2. Read-only / takeover banner if active
        if self.readonly_guard.banner_line().is_some() && y < area.bottom() {
            self.readonly_guard
                .render_banner(Rect::new(area.x, y, area.width, 1), buf);
            y = y.saturating_add(1);
        }

        // 3. Live streaming tail + active ExecCell
        if let Some(sc) = &self.stream_controller
            && sc.has_live_tail()
            && y < area.bottom()
        {
            let tail: Box<dyn HistoryCell> = Box::new(StreamingAgentTailCell::new(
                sc.current_tail_lines(),
                sc.tail_starts_stream(),
            ));
            let h = tail
                .desired_height(area.width)
                .min(8)
                .min(area.bottom().saturating_sub(y));
            if h > 0 {
                tail.render(Rect::new(area.x, y, area.width, h), buf);
                y = y.saturating_add(h);
            }
        }
        if let Some(exec) = &self.active_exec_cell
            && y < area.bottom()
        {
            let h = exec
                .desired_height(area.width)
                .min(8)
                .min(area.bottom().saturating_sub(y));
            if h > 0 {
                let lines = exec.display_lines(area.width);
                Paragraph::new(lines).render(Rect::new(area.x, y, area.width, h), buf);
                y = y.saturating_add(h);
            }
        }

        // 4. Shimmer status indicator (while turn active or reconnecting)
        if let Some(ind) = &self.status_indicator
            && y < area.bottom()
        {
            let renderable = ind.with_timer(&self.status_timer);
            let h = renderable
                .desired_height(area.width)
                .min(area.bottom().saturating_sub(y));
            if h > 0 {
                renderable.render(Rect::new(area.x, y, area.width, h), buf);
                y = y.saturating_add(h);
            }
        }

        // 5. Queued prompt indicator
        if !self.queued_prompts.is_empty() && y < area.bottom() {
            let preview = self
                .queued_prompts
                .front()
                .map(String::as_str)
                .unwrap_or("");
            let line = Line::from(vec![
                Span::styled(
                    format!("  Queued ({}): ", self.queued_prompts.len()),
                    Style::default().fg(accent_color()).bold(),
                ),
                Span::styled(preview.to_string(), secondary_text_style()),
            ]);
            line.render(Rect::new(area.x, y, area.width, 1), buf);
            y = y.saturating_add(1);
        }

        // 6. Approval view OR multi-line composer (anchored above 1-line footer)
        let footer_h = u16::from(area.bottom().saturating_sub(y) > 1);
        let bottom_avail = area.bottom().saturating_sub(y).saturating_sub(footer_h);
        let mut cursor = None;
        if bottom_avail > 0 {
            let bottom_area = Rect::new(area.x, y, area.width, bottom_avail);
            if let Some(picker) = &self.list_picker {
                picker.render(bottom_area, buf);
            } else if let Some(approval) = &self.approval_view {
                approval.render(bottom_area, buf);
            } else {
                self.composer.render_with_state(bottom_area, buf);
                cursor = self.composer.cursor_position(bottom_area);
            }
            y = y.saturating_add(bottom_avail);
        }

        // 7. Compact shortcut footer
        if y < area.bottom() {
            let footer_text = if self.readonly_guard.is_read_only() {
                "  Ctrl+K takeover • Ctrl+S sessions • Ctrl+G diff • Ctrl+T transcript • Ctrl+D detach"
            } else if self.is_task_running() {
                "  Esc interrupt • Tab queue • Ctrl+T transcript • Ctrl+G diff • Ctrl+S sessions"
            } else {
                "  / commands • @ remote files • Shift+Enter newline • Ctrl+G diff • Ctrl+T transcript • Ctrl+S sessions"
            };
            Line::from(Span::styled(footer_text, secondary_text_style()))
                .render(Rect::new(area.x, y, area.width, 1), buf);
        }

        // 8. Centered modals (sessions switcher / Model B keyring modal)
        if let Some(modal) = &self.sessions_modal {
            modal.render(area, buf);
            cursor = None;
        }
        if let Some(modal) = &self.secret_modal {
            modal.render(area, buf);
            cursor = None;
        }

        cursor
    }
}
