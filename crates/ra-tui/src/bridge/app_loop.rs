//! Async terminal event loop driving Codex's `tui::Tui` inline viewport against a
//! `RemoteTuiTransport` (implemented by `ra-cli` over SSH + `DaemonClient` + `OsKeyringVault`,
//! and by mock transports in E2E tests).

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;
use std::time::Instant;

use anyhow::Result;
use base64::Engine;
use futures::StreamExt;
use ra_proto::AttachMode;
use ra_proto::AttachmentRole;
use ra_proto::BrokerLlmApi;
use ra_proto::DaemonRequest;
use ra_proto::DaemonResponse;
use ra_proto::PermissionDecision;
use ra_proto::SequencedEvent;
use ratatui::text::Line;
use uuid::Uuid;

use crate::clipboard_copy::CopyFormat;
use crate::clipboard_copy::CopyStatus;
use crate::clipboard_paste;
use crate::codex_config::types::NotificationMethod;
use crate::notifications::detect_backend;
use crate::remote_header::RemoteTelemetry;
use crate::tui;
use crate::tui::SelectionCopy;
use crate::tui::TuiEvent;

use super::session_widget::BridgeIntent;
use super::session_widget::CopyPayloadFormat;
use super::session_widget::RemoteSessionWidget;

const OSC52_WARN_BYTES: usize = 100_000;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Transport abstraction decoupling `ra-tui` from `ra-cli`'s SSH / `DaemonClient` / keyring.
pub trait RemoteTuiTransport: Send {
    /// Receive the next sequenced session event (or `Ok(None)` when the SSH link drops).
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<SequencedEvent>>>;

    /// Send a typed `DaemonRequest` and await the matching `DaemonResponse`.
    fn send_request(&mut self, req: DaemonRequest) -> BoxFuture<'_, Result<DaemonResponse>>;

    /// Upload a local file or clipboard PNG via multiplexed daemon streams and return remote path.
    fn upload_attachment(
        &mut self,
        session_id: Uuid,
        filename: String,
        mime_type: String,
        bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<String>>;

    /// Re-establish the SSH tunnel & daemon connection and re-attach at `after_seq`.
    fn reconnect(
        &mut self,
        session_id: Uuid,
        after_seq: u64,
        takeover: bool,
    ) -> BoxFuture<'_, Result<(AttachmentRole, Vec<SequencedEvent>)>>;

    /// Read current local OS keyring presence for Model B LLM providers.
    fn list_keyring_status(&mut self) -> Vec<(BrokerLlmApi, bool)>;

    /// Store a Model B secret strictly in the local OS keyring (never sent over RPC).
    fn store_keyring_secret(&mut self, api: BrokerLlmApi, secret: String) -> Result<()>;

    /// Delete a Model B secret from the local OS keyring.
    fn delete_keyring_secret(&mut self, api: BrokerLlmApi) -> Result<()>;

    /// Render configured SSH hosts summary lines for `/hosts`.
    fn format_hosts_lines(&mut self) -> Vec<Line<'static>>;

    /// Whether this transport supports SSH reconnect recovery via `reconnect()`.
    /// Local in-process agent transports (`--teleport`, `mesh`) return `false`.
    fn supports_reconnect(&self) -> bool {
        true
    }

    /// Render active workspace mount lines for `/mounts`.
    /// When empty, `app_loop` falls back to rendering the active single workspace.
    fn format_mounts_lines(&mut self) -> Vec<Line<'static>> {
        Vec::new()
    }

    /// Open a Mux v3 TCP port tunnel `127.0.0.1:<local_port>` -> remote `127.0.0.1:<remote_port>`,
    /// returning the bound local port.
    fn open_port_tunnel(
        &mut self,
        _session_id: Uuid,
        _remote_port: u16,
        _local_port: Option<u16>,
    ) -> BoxFuture<'_, Result<u16>> {
        Box::pin(async { anyhow::bail!("port tunneling is unavailable on this transport") })
    }
}

/// Configuration for launching `run_remote_tui`.
pub struct RemoteTuiConfig {
    pub telemetry: RemoteTelemetry,
    pub initial_events: Vec<SequencedEvent>,
    pub initial_prompt: Option<String>,
    pub initial_attachments: Vec<String>,
    pub animations_enabled: bool,
    pub inline_mode: bool,
    pub auto_forward_ports: bool,
}

/// Run the Codex-caliber inline-viewport remote TUI until `/detach`, `/quit`, or `Ctrl+D`.
pub async fn run_remote_tui<T: RemoteTuiTransport>(
    config: RemoteTuiConfig,
    mut transport: T,
) -> Result<()> {
    let initialized = tui::init()?;
    let mut tui = tui::Tui::new(
        initialized.terminal,
        initialized.enhanced_keys_supported,
        initialized.stderr_guard,
    );

    // Default to Codex's fullscreen owned-screen (alternate screen from row 0 + mouse capture)
    // unless `--inline` was explicitly requested.
    if !config.inline_mode {
        tui.set_owned_screen(true)?;
    }

    let frame_requester = tui.frame_requester();
    let mut widget = RemoteSessionWidget::new(
        config.telemetry,
        frame_requester.clone(),
        config.animations_enabled,
    );
    widget.set_owned_screen(tui.is_owned_screen());

    // Replay initial history events returned by SessionAttach
    for ev in config.initial_events {
        let _ = widget.apply_session_event(ev.seq, ev.event);
    }

    // Stage any CLI-provided `--attach` files and initial prompt
    let mut startup_intents: Vec<BridgeIntent> = config
        .initial_attachments
        .into_iter()
        .map(BridgeIntent::UploadAttachmentPath)
        .collect();
    if let Some(prompt) = config.initial_prompt {
        startup_intents.push(BridgeIntent::SubmitPrompt(prompt));
    }

    let result = run_loop(
        &mut tui,
        &mut widget,
        &mut transport,
        startup_intents,
        config.auto_forward_ports,
    )
    .await;

    let _ = tui.leave_alt_screen();
    let _ = tui::restore_after_exit();
    result
}

struct ClipboardLoopState {
    pending_copy: Option<(u64, Option<String>, usize, usize)>,
    primary_owner: Option<Arc<()>>,
}

impl ClipboardLoopState {
    fn new() -> Self {
        Self {
            pending_copy: None,
            primary_owner: None,
        }
    }

    fn poll(&mut self, tui: &mut tui::Tui, widget: &mut RemoteSessionWidget) -> bool {
        let mut updated = false;
        if let Some(&(completed_id, ref result)) = tui.clipboard.poll()
            && let Some((pending_id, ref label, chars, lines)) = self.pending_copy
            && completed_id == pending_id
        {
            widget.show_labeled_copy_feedback(label.clone(), result, chars, lines);
            self.pending_copy = None;
            updated = true;
        }
        tui.clipboard.advance(tui.frame_requester());
        updated
    }
}

async fn run_loop<T: RemoteTuiTransport>(
    tui: &mut tui::Tui,
    widget: &mut RemoteSessionWidget,
    transport: &mut T,
    startup_intents: Vec<BridgeIntent>,
    auto_forward_ports: bool,
) -> Result<()> {
    let mut events = tui.event_stream();
    let mut tick_interval = tokio::time::interval(Duration::from_millis(50));
    tick_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    let mut was_alt_screen = tui.is_owned_screen();
    let mut reconnect_attempt: u32 = 0;
    let mut event_stream_closed = false;
    let mut clip_state = ClipboardLoopState::new();
    let mut terminal_focused = true;
    let mut notifier = detect_backend(NotificationMethod::Auto);

    draw_frame(tui, widget, &mut was_alt_screen)?;

    for intent in startup_intents {
        if execute_intent(tui, widget, transport, &mut clip_state, intent).await? {
            return Ok(());
        }
    }
    draw_frame(tui, widget, &mut was_alt_screen)?;

    loop {
        tokio::select! {
            maybe_tui_event = events.next() => {
                let Some(ev) = maybe_tui_event else {
                    break;
                };
                let intents = match ev {
                    TuiEvent::Key(key) => widget.handle_key_event(key),
                    TuiEvent::Paste(text) => widget.handle_paste(text),
                    TuiEvent::Mouse(mouse) => widget.handle_mouse_event(mouse),
                    TuiEvent::Resize(size) => {
                        widget.set_viewport_width(size.width);
                        Vec::new()
                    }
                    TuiEvent::Draw | TuiEvent::Resume => Vec::new(),
                    TuiEvent::FocusGained => {
                        terminal_focused = true;
                        Vec::new()
                    }
                    TuiEvent::FocusLost => {
                        terminal_focused = false;
                        Vec::new()
                    }
                };
                for intent in intents {
                    if execute_intent(tui, widget, transport, &mut clip_state, intent).await? {
                        return Ok(());
                    }
                }
                clip_state.poll(tui, widget);
                draw_frame(tui, widget, &mut was_alt_screen)?;
            }

            ev_res = transport.next_event(), if !event_stream_closed => {
                match ev_res {
                    Ok(Some(seq_ev)) => {
                        reconnect_attempt = 0;
                        if !widget.telemetry.ssh_connected {
                            widget.set_connected();
                        }
                        if !terminal_focused {
                            match &seq_ev.event {
                                ra_proto::NormalizedSessionEvent::TurnCompleted { stop_reason } => {
                                    let _ = notifier.notify(&format!(
                                        "[{}] {} turn completed ({stop_reason})",
                                        widget.telemetry.host_alias, widget.telemetry.agent_id
                                    ));
                                }
                                ra_proto::NormalizedSessionEvent::PermissionRequested {
                                    title,
                                    ..
                                } => {
                                    let _ = notifier.notify(&format!(
                                        "[{}] {} approval needed: {title}",
                                        widget.telemetry.host_alias, widget.telemetry.agent_id
                                    ));
                                }
                                _ => {}
                            }
                        }
                        let auto_tunnel_ports: Vec<u16> = if auto_forward_ports {
                            if let ra_proto::NormalizedSessionEvent::ListeningPortsChanged {
                                ref ports,
                            } = seq_ev.event
                            {
                                ports
                                    .iter()
                                    .map(|p| p.port)
                                    .filter(|p| {
                                        !widget
                                            .telemetry
                                            .forwarded_ports
                                            .iter()
                                            .any(|(r, _)| r == p)
                                    })
                                    .collect()
                            } else {
                                Vec::new()
                            }
                        } else {
                            Vec::new()
                        };
                        let mut intents = widget.apply_session_event(seq_ev.seq, seq_ev.event);
                        for remote_port in auto_tunnel_ports {
                            intents.push(BridgeIntent::OpenPortTunnel {
                                remote_port,
                                local_port: None,
                            });
                        }
                        for intent in intents {
                            if execute_intent(tui, widget, transport, &mut clip_state, intent).await? {
                                return Ok(());
                            }
                        }
                        draw_frame(tui, widget, &mut was_alt_screen)?;
                    }
                    Ok(None) | Err(_) => {
                        if !transport.supports_reconnect() {
                            event_stream_closed = true;
                            widget.telemetry.session_status = ra_proto::SessionStatus::Closed;
                            widget.composer.set_task_running(false);
                            widget.push_info_notice(
                                "Local agent session ended — press Ctrl+D or /quit to exit.",
                            );
                            draw_frame(tui, widget, &mut was_alt_screen)?;
                            continue;
                        }
                        reconnect_attempt = reconnect_attempt.saturating_add(1);
                        let delay_secs = (1u64 << reconnect_attempt.min(4)).min(15) as f64;
                        widget.set_reconnecting(
                            reconnect_attempt,
                            Some(delay_secs),
                            format!(
                                "SSH link dropped — reconnecting attempt {reconnect_attempt} in {delay_secs:.0}s..."
                            ),
                        );
                        draw_frame(tui, widget, &mut was_alt_screen)?;

                        tokio::time::sleep(Duration::from_secs_f64(delay_secs)).await;
                        let takeover = widget.telemetry.role == AttachmentRole::Controller;
                        match transport
                            .reconnect(widget.telemetry.session_id, widget.last_seq, takeover)
                            .await
                        {
                            Ok((role, missed_events)) => {
                                reconnect_attempt = 0;
                                widget.set_connected();
                                widget.set_role(role, None);
                                for ev in missed_events {
                                    let _ = widget.apply_session_event(ev.seq, ev.event);
                                }
                                widget.push_info_notice(format!(
                                    "Reconnected to {} (replayed through seq {})",
                                    widget.telemetry.host_alias, widget.last_seq
                                ));
                            }
                            Err(err) => {
                                widget.set_reconnecting(
                                    reconnect_attempt,
                                    None,
                                    format!("Reconnect failed ({err}); retrying..."),
                                );
                            }
                        }
                        draw_frame(tui, widget, &mut was_alt_screen)?;
                    }
                }
            }

            _ = tick_interval.tick() => {
                let intents = widget.on_tick(Instant::now());
                for intent in intents {
                    if execute_intent(tui, widget, transport, &mut clip_state, intent).await? {
                        return Ok(());
                    }
                }
                let clip_changed = clip_state.poll(tui, widget);
                if clip_changed || widget.is_task_running() || !widget.telemetry.ssh_connected {
                    draw_frame(tui, widget, &mut was_alt_screen)?;
                }
            }
        }
    }
    Ok(())
}

fn draw_frame(
    tui: &mut tui::Tui,
    widget: &mut RemoteSessionWidget,
    was_alt_screen: &mut bool,
) -> Result<()> {
    let owned_screen = tui.is_owned_screen();
    let want_alt = owned_screen || widget.is_alt_screen_overlay_open();
    if !owned_screen {
        if want_alt && !*was_alt_screen {
            tui.enter_alt_screen()?;
            *was_alt_screen = true;
        } else if !want_alt && *was_alt_screen {
            tui.leave_alt_screen()?;
            *was_alt_screen = false;
        }
    }

    if owned_screen {
        // Owned-screen TranscriptView renders history directly; discard inline scrollback queue.
        let _ = widget.take_pending_scrollback();
    } else if !want_alt {
        let scrollback = widget.take_pending_scrollback();
        if !scrollback.is_empty() {
            tui.insert_history_lines(scrollback);
        }
    }

    let term_size = tui.terminal.last_known_screen_size;
    let width = term_size.width.max(40);
    let height = if want_alt {
        term_size.height.max(10)
    } else {
        widget
            .desired_inline_height(width)
            .min(term_size.height.max(6))
    };

    tui.draw(height, |frame| {
        let area = frame.area();
        if let Some((cx, cy)) = widget.render_into(area, frame.buffer_mut()) {
            frame.set_cursor_position((cx, cy));
        }
    })?;
    Ok(())
}

async fn execute_intent<T: RemoteTuiTransport>(
    tui: &mut tui::Tui,
    widget: &mut RemoteSessionWidget,
    transport: &mut T,
    clip_state: &mut ClipboardLoopState,
    intent: BridgeIntent,
) -> Result<bool> {
    let session_id = widget.telemetry.session_id;
    match intent {
        BridgeIntent::SubmitPrompt(text) => {
            if let Err(err) = transport
                .send_request(DaemonRequest::SessionSendPrompt { session_id, text })
                .await
            {
                widget.push_error_notice(format!("Failed to send prompt: {err}"));
            }
        }
        BridgeIntent::SubmitPromptWithAttachments { text, attachments } => {
            if let Err(err) = transport
                .send_request(DaemonRequest::SessionSendPromptWithAttachments {
                    session_id,
                    text,
                    attachments,
                })
                .await
            {
                widget.push_error_notice(format!("Failed to send prompt with attachments: {err}"));
            }
        }
        BridgeIntent::CancelTurn => {
            let _ = transport
                .send_request(DaemonRequest::SessionCancel { session_id })
                .await;
            widget.push_info_notice("Interrupt requested (Esc / Ctrl+C)");
        }
        BridgeIntent::ResolvePermission {
            approval_id,
            decision,
        } => {
            if let Err(err) = transport
                .send_request(DaemonRequest::SessionRespondPermission {
                    session_id,
                    approval_id,
                    decision,
                })
                .await
            {
                widget.push_error_notice(format!("Permission response failed: {err}"));
            }
        }
        BridgeIntent::DenyPermissionWithFeedback {
            approval_id,
            feedback,
        } => {
            let _ = transport
                .send_request(DaemonRequest::SessionRespondPermission {
                    session_id,
                    approval_id,
                    decision: PermissionDecision::Cancelled,
                })
                .await;
            let _ = transport
                .send_request(DaemonRequest::SessionSendPrompt {
                    session_id,
                    text: feedback,
                })
                .await;
        }
        BridgeIntent::RequestTakeover => {
            match transport
                .send_request(DaemonRequest::SessionTakeover { session_id })
                .await
            {
                Ok(DaemonResponse::SessionAttached { assigned_role, .. }) => {
                    widget.set_role(assigned_role, None);
                    widget.push_info_notice("Assumed [Controller] lock for this session.");
                }
                Ok(_) => {
                    widget.set_role(AttachmentRole::Controller, None);
                    widget.push_info_notice("Assumed [Controller] lock for this session.");
                }
                Err(err) => {
                    widget.push_error_notice(format!("Takeover failed: {err}"));
                }
            }
        }
        BridgeIntent::RequestReadOnly => {
            match transport
                .send_request(DaemonRequest::SessionAttach {
                    session_id,
                    after_seq: widget.last_seq,
                    mode: AttachMode::ReadOnly,
                })
                .await
            {
                Ok(DaemonResponse::SessionAttached { assigned_role, .. }) => {
                    widget.set_role(assigned_role, None);
                    widget.push_info_notice("Switched to [ReadOnly Observer] mode.");
                }
                Err(err) => {
                    widget.push_error_notice(format!("Failed to switch to read-only: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::RequestRemoteFileSearch(query) => {
            if let Ok(DaemonResponse::WorkspaceFileSearchResult { matches }) = transport
                .send_request(DaemonRequest::WorkspaceFileSearch {
                    session_id,
                    query: query.clone(),
                    limit: 30,
                })
                .await
            {
                widget.set_remote_file_matches(&query, matches);
            }
        }
        BridgeIntent::RequestRemoteGitDiff => {
            match transport
                .send_request(DaemonRequest::WorkspaceGitDiff {
                    session_id,
                    path: None,
                })
                .await
            {
                Ok(DaemonResponse::WorkspaceGitDiffResult(diff)) => {
                    widget.open_git_diff_overlay(diff);
                }
                Err(err) => {
                    widget.push_error_notice(format!("Git diff RPC failed: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::RequestAuditTail { limit } => {
            match transport
                .send_request(DaemonRequest::AuditTail {
                    session_id: Some(session_id),
                    limit,
                })
                .await
            {
                Ok(DaemonResponse::AuditTailResult(entries)) => {
                    widget.open_audit_overlay(&entries);
                }
                Err(err) => {
                    widget.push_error_notice(format!("Audit tail RPC failed: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::RequestListSessions => {
            match transport
                .send_request(DaemonRequest::SessionList {
                    include_closed: false,
                })
                .await
            {
                Ok(DaemonResponse::SessionList(sessions)) => {
                    widget.open_sessions_modal(sessions);
                }
                Err(err) => {
                    widget.push_error_notice(format!("Failed to list sessions: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::SwitchSession {
            session_id: target_id,
            takeover,
        } => {
            let mode = if takeover {
                AttachMode::Takeover
            } else {
                AttachMode::ReadOnly
            };
            match transport
                .send_request(DaemonRequest::SessionAttach {
                    session_id: target_id,
                    after_seq: 0,
                    mode,
                })
                .await
            {
                Ok(DaemonResponse::SessionAttached {
                    session,
                    events,
                    assigned_role,
                    ..
                }) => {
                    widget.telemetry.session_id = session.ra_session_id;
                    widget.telemetry.agent_id = session.agent_id;
                    widget.telemetry.workspace = session.workspace_cwd;
                    widget.telemetry.session_status = session.status;
                    widget.last_seq = 0;
                    widget.set_role(assigned_role, None);
                    for ev in events {
                        let _ = widget.apply_session_event(ev.seq, ev.event);
                    }
                    widget.push_info_notice(format!(
                        "Switched to session {}",
                        &session.ra_session_id.to_string()[..8]
                    ));
                }
                Err(err) => {
                    widget.push_error_notice(format!("Switch session failed: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::RequestHostsList => {
            let lines = transport.format_hosts_lines();
            widget.open_hosts_overlay(lines);
        }
        BridgeIntent::RequestMountsList => {
            let mut lines = transport.format_mounts_lines();
            if lines.is_empty() {
                lines = vec![
                    Line::from(ratatui::text::Span::styled(
                        " Active Workspace Mounts (1) ",
                        ratatui::style::Style::default()
                            .fg(ratatui::style::Color::Cyan)
                            .add_modifier(ratatui::style::Modifier::BOLD),
                    )),
                    Line::from(""),
                    Line::from(vec![
                        ratatui::text::Span::styled(
                            "  ● workspace         ",
                            ratatui::style::Style::default()
                                .fg(ratatui::style::Color::Green)
                                .add_modifier(ratatui::style::Modifier::BOLD),
                        ),
                        ratatui::text::Span::raw(format!(
                            "{}:{}",
                            widget.telemetry.host_alias, widget.telemetry.workspace
                        )),
                    ]),
                ];
            }
            widget.open_mounts_overlay(lines);
        }
        BridgeIntent::RequestListPorts => {
            match transport
                .send_request(DaemonRequest::SessionListPorts {
                    session_id: Some(session_id),
                })
                .await
            {
                Ok(DaemonResponse::ListeningPorts(ports)) => {
                    widget.telemetry.listening_ports = ports.clone();
                    if ports.is_empty() && widget.telemetry.forwarded_ports.is_empty() {
                        widget.push_info_notice(
                            "No remote listening ports detected for this session yet. Use `/open <port>` to tunnel any localhost port.",
                        );
                    } else {
                        let listed: Vec<String> = ports
                            .iter()
                            .map(|p| {
                                let proc_name = p
                                    .process_name
                                    .as_deref()
                                    .map(|n| format!(" ({n})"))
                                    .unwrap_or_default();
                                format!("{}:{}{proc_name}", p.address, p.port)
                            })
                            .collect();
                        let fwds: Vec<String> = widget
                            .telemetry
                            .forwarded_ports
                            .iter()
                            .map(|(r, l)| format!("http://127.0.0.1:{l} -> :{r}"))
                            .collect();
                        widget.push_info_notice(format!(
                            "Remote ports: [{}] | Active Mux tunnels: [{}]",
                            if listed.is_empty() {
                                "none".to_string()
                            } else {
                                listed.join(", ")
                            },
                            if fwds.is_empty() {
                                "none".to_string()
                            } else {
                                fwds.join(", ")
                            }
                        ));
                    }
                }
                Err(err) => {
                    widget.push_error_notice(format!("Port query failed: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::OpenPortTunnel {
            remote_port,
            local_port,
        } => {
            match transport
                .open_port_tunnel(session_id, remote_port, local_port)
                .await
            {
                Ok(bound_local) => {
                    if !widget
                        .telemetry
                        .forwarded_ports
                        .iter()
                        .any(|(r, l)| *r == remote_port && *l == bound_local)
                    {
                        widget
                            .telemetry
                            .forwarded_ports
                            .push((remote_port, bound_local));
                    }
                    widget.push_info_notice(format!(
                        "Tunnel ready: http://127.0.0.1:{bound_local} -> {}:127.0.0.1:{remote_port} (over Mux v3)",
                        widget.telemetry.host_alias
                    ));
                }
                Err(err) => {
                    widget.push_error_notice(format!(
                        "Failed opening Mux v3 tunnel for port {remote_port}: {err}"
                    ));
                }
            }
        }
        BridgeIntent::UndoLastTurn => {
            match transport
                .send_request(DaemonRequest::CheckpointUndo { session_id })
                .await
            {
                Ok(DaemonResponse::CheckpointRestored(res)) => {
                    widget.push_info_notice(res.summary);
                }
                Err(err) => {
                    widget.push_error_notice(format!("Undo failed: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::OpenRewindPicker => {
            match transport
                .send_request(DaemonRequest::CheckpointList { session_id })
                .await
            {
                Ok(DaemonResponse::CheckpointList(cps)) => {
                    widget.open_rewind_picker(cps);
                }
                Err(err) => {
                    widget.push_error_notice(format!("Could not list checkpoints: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::RewindToTurn(turn_number) => {
            match transport
                .send_request(DaemonRequest::CheckpointRewind {
                    session_id,
                    turn_number,
                })
                .await
            {
                Ok(DaemonResponse::CheckpointRestored(res)) => {
                    widget.push_info_notice(res.summary);
                }
                Err(err) => {
                    widget.push_error_notice(format!("Rewind to Turn {turn_number} failed: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::ForkCheckpoint { turn_number, name } => {
            match transport
                .send_request(DaemonRequest::CheckpointFork {
                    session_id,
                    turn_number,
                    name,
                    branch: None,
                })
                .await
            {
                Ok(DaemonResponse::CheckpointForked(forked)) => {
                    widget.push_info_notice(format!(
                        "Forked Turn {} -> worktree {} (branch: {})",
                        forked.turn_number, forked.worktree_path, forked.branch
                    ));
                }
                Err(err) => {
                    widget.push_error_notice(format!("Fork Turn {turn_number} failed: {err}"));
                }
                Ok(_) => {}
            }
        }
        BridgeIntent::SetConfigOption { config_id, value } => {
            match transport
                .send_request(DaemonRequest::SessionSetConfigOption {
                    session_id,
                    config_id: config_id.clone(),
                    value: value.clone(),
                })
                .await
            {
                Ok(DaemonResponse::SessionConfigOptions { options }) => {
                    if !options.is_empty() {
                        widget.apply_config_options(options);
                    }
                    widget.push_info_notice(format!("Updated {config_id} -> {value}"));
                }
                Ok(_) => {
                    widget.push_info_notice(format!("Updated {config_id} -> {value}"));
                }
                Err(err) => {
                    widget
                        .push_error_notice(format!("Failed to set {config_id} to {value}: {err}"));
                }
            }
        }
        BridgeIntent::SetMode(mode_id) => {
            match transport
                .send_request(DaemonRequest::SessionSetMode {
                    session_id,
                    mode_id: mode_id.clone(),
                })
                .await
            {
                Ok(DaemonResponse::SessionConfigOptions { options }) => {
                    if !options.is_empty() {
                        widget.apply_config_options(options);
                    }
                    widget.telemetry.current_mode = Some(mode_id.clone());
                    widget.push_info_notice(format!("Switched mode -> {mode_id}"));
                }
                Ok(_) => {
                    widget.telemetry.current_mode = Some(mode_id.clone());
                    widget.push_info_notice(format!("Switched mode -> {mode_id}"));
                }
                Err(err) => {
                    widget.push_error_notice(format!("Failed to switch mode to {mode_id}: {err}"));
                }
            }
        }
        BridgeIntent::UploadAttachmentPath(path) => match tokio::fs::read(&path).await {
            Ok(bytes) => {
                let filename = std::path::Path::new(&path)
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "attachment.bin".to_string());
                let mime_type = guess_mime(&filename).to_string();
                match transport
                    .upload_attachment(session_id, filename.clone(), mime_type.clone(), bytes)
                    .await
                {
                    Ok(remote_path) => {
                        let pill = widget.composer.attach_staged_file(
                            remote_path.clone(),
                            filename.clone(),
                            mime_type,
                        );
                        widget.push_info_notice(format!(
                            "Staged {pill} -> {remote_path} (press Enter to send with prompt)"
                        ));
                    }
                    Err(err) => {
                        widget.push_error_notice(format!("Upload failed: {err}"));
                    }
                }
            }
            Err(err) => {
                widget.push_error_notice(format!("Could not read local file {path}: {err}"));
            }
        },
        BridgeIntent::OpenSecretModal => {
            let providers = transport.list_keyring_status();
            widget.open_secret_modal(providers);
        }
        BridgeIntent::SaveSecretToKeyring { api, secret } => {
            match transport.store_keyring_secret(api, secret) {
                Ok(()) => {
                    let providers = transport.list_keyring_status();
                    if let Some(modal) = &mut widget.secret_modal {
                        modal.providers = providers;
                        modal.status_msg = Some(format!(
                            "Saved {} to local OS keyring (never sent to remote).",
                            api.api_key_env()
                        ));
                    }
                }
                Err(err) => {
                    if let Some(modal) = &mut widget.secret_modal {
                        modal.status_msg = Some(format!("Keyring error: {err}"));
                    }
                }
            }
        }
        BridgeIntent::DeleteSecretFromKeyring(api) => match transport.delete_keyring_secret(api) {
            Ok(()) => {
                let providers = transport.list_keyring_status();
                if let Some(modal) = &mut widget.secret_modal {
                    modal.providers = providers;
                    modal.status_msg = Some(format!(
                        "Deleted {} from local OS keyring.",
                        api.api_key_env()
                    ));
                }
            }
            Err(err) => {
                if let Some(modal) = &mut widget.secret_modal {
                    modal.status_msg = Some(format!("Keyring error: {err}"));
                }
            }
        },
        BridgeIntent::PasteFromClipboard => {
            if let Ok((png_bytes, info)) = clipboard_paste::paste_image_as_png() {
                let filename = format!("clipboard-{}x{}.png", info.width, info.height);
                match transport
                    .upload_attachment(
                        session_id,
                        filename.clone(),
                        "image/png".to_string(),
                        png_bytes,
                    )
                    .await
                {
                    Ok(remote_path) => {
                        let pill = widget.composer.attach_staged_image(
                            remote_path.clone(),
                            filename,
                            "image/png".to_string(),
                            info.width,
                            info.height,
                        );
                        widget.push_info_notice(format!(
                            "Staged {pill} -> {remote_path} (will attach as vision image on submit)"
                        ));
                    }
                    Err(err) => {
                        widget.push_error_notice(format!("Image upload failed: {err}"));
                    }
                }
            } else {
                let mut reader = clipboard_paste::text::reader();
                if let Ok(text) = reader(Instant::now() + Duration::from_secs(2)) {
                    let _ = widget.handle_paste(text);
                } else {
                    widget.push_info_notice("Clipboard is empty or unavailable.");
                }
            }
        }
        BridgeIntent::CopyToClipboard {
            label,
            text,
            format,
        } => {
            let chars = text.chars().count();
            let lines = text.lines().count();
            let copy_format = match format {
                CopyPayloadFormat::PlainText => CopyFormat::PlainText,
                CopyPayloadFormat::Markdown => CopyFormat::Markdown,
            };
            let result = tui.copy_transcript_selection(&text, copy_format);
            if let Ok(CopyStatus::Pending(id)) = result {
                clip_state.pending_copy = Some((id, Some(label.clone()), chars, lines));
            }
            if let Err(ref err) = result
                && text.len() > OSC52_WARN_BYTES
            {
                let kb = text.len() / 1024;
                widget.push_warning_notice(format!(
                    "{label} is {kb} KB (exceeds 100 KB OSC 52/tmux limit: {err}). Run `/export` to save locally, or `/copy all` for compact Q&A."
                ));
            }
            widget.show_labeled_copy_feedback(Some(label.clone()), &result, chars, lines);
            if !widget.owned_screen && result.is_ok() {
                widget.push_info_notice(format!("Copied {label} ({chars} chars) to clipboard."));
            }
        }
        BridgeIntent::ExportTranscript {
            path,
            content,
            summary,
        } => {
            let export_path = std::path::PathBuf::from(&path);
            if let Some(parent) = export_path.parent()
                && !parent.as_os_str().is_empty()
            {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            match tokio::fs::write(&export_path, content.as_bytes()).await {
                Ok(()) => {
                    let kb = content.len().div_ceil(1024);
                    widget.push_info_notice(format!(
                        "Exported {summary} -> {path} ({} bytes / ~{kb} KB)",
                        content.len()
                    ));
                }
                Err(err) => {
                    widget
                        .push_error_notice(format!("Failed to export transcript to {path}: {err}"));
                }
            }
        }
        BridgeIntent::CopySelection {
            text,
            copy_clipboard,
            publish_primary,
            clear_selection,
        } => {
            let chars = text.chars().count();
            let lines = text.lines().count();
            let policy = SelectionCopy::on_select(copy_clipboard, publish_primary, clear_selection);
            let (result, owner) = tui.copy_selection(&text, CopyFormat::PlainText, policy, &text);
            clip_state.primary_owner = owner;
            if let Ok(CopyStatus::Pending(id)) = result {
                clip_state.pending_copy = Some((id, None, chars, lines));
            }
            if copy_clipboard {
                widget.show_copy_feedback(&result, chars);
            }
        }
        BridgeIntent::ClearTerminal => {
            let _ = tui.terminal.clear();
        }
        BridgeIntent::Detach | BridgeIntent::Quit => {
            let _ = transport
                .send_request(DaemonRequest::SessionDetach { session_id })
                .await;
            return Ok(true);
        }
    }
    Ok(false)
}

fn guess_mime(filename: &str) -> &'static str {
    let lower = filename.to_ascii_lowercase();
    if lower.ends_with(".png") {
        "image/png"
    } else if lower.ends_with(".jpg") || lower.ends_with(".jpeg") {
        "image/jpeg"
    } else if lower.ends_with(".gif") {
        "image/gif"
    } else if lower.ends_with(".webp") {
        "image/webp"
    } else if lower.ends_with(".pdf") {
        "application/pdf"
    } else if lower.ends_with(".json") {
        "application/json"
    } else if lower.ends_with(".md") || lower.ends_with(".txt") || lower.ends_with(".rs") {
        "text/plain"
    } else {
        "application/octet-stream"
    }
}
