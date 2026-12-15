//! Shared `RemoteTuiTransport` implementation for local in-process ACP agents
//! (`--teleport` and `mesh`), running inside the exact same fullscreen `ra-tui` engine
//! (`ra_tui::bridge::run_remote_tui`) as persistent remote daemon sessions.

use std::collections::VecDeque;
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, Result};
use base64::Engine;
use ra_acp::{AcpAgentHandle, AcpPromptAttachment};
use ra_config::{AppConfig, OsKeyringVault, SecretVault};
use ra_proto::{
    AttachmentRole, BrokerLlmApi, DaemonRequest, DaemonResponse, NormalizedSessionEvent, PromptAck,
    RemoteFileMatch, RemoteGitDiffSummary, RemoteGitFileDiff, SequencedEvent, SessionStatus,
};
use ra_ssh::SshBridgeProcess;
use ra_tui::bridge::app_loop::{BoxFuture, RemoteTuiTransport};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use secrecy::SecretString;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

use crate::client::{DaemonClient, TcpTunnelHandle};
use crate::mesh::MeshRouter;
use crate::teleport_history::{
    TeleportHistoryRecorder, current_unix_ms as now_ms, should_suppress_prompt_echo,
};

/// Backing topology for `LocalAcpTuiTransport` (`--teleport` vs Multi-Host `mesh`).
pub enum LocalTransportBacking {
    Teleport {
        client: Arc<DaemonClient>,
        _bridge: Option<Box<SshBridgeProcess>>,
        host_alias: String,
        remote_workspace: String,
        active_tunnels: Vec<TcpTunnelHandle>,
    },
    Mesh {
        router: Arc<MeshRouter>,
        active_tunnels: Vec<TcpTunnelHandle>,
    },
}

/// `RemoteTuiTransport` backed by a local `AcpAgentHandle` (used by `--teleport` and `mesh`).
pub struct LocalAcpTuiTransport {
    cfg: AppConfig,
    session_id: Uuid,
    handle: Arc<AcpAgentHandle>,
    backing: LocalTransportBacking,
    event_rx: mpsc::UnboundedReceiver<SequencedEvent>,
    synthetic_tx: mpsc::UnboundedSender<NormalizedSessionEvent>,
    _shadow_dir: tempfile::TempDir,
    attachment_dir: tempfile::TempDir,
    vault: OsKeyringVault,
    pending_prompt_echoes: Arc<Mutex<VecDeque<String>>>,
    pump_task: tokio::task::JoinHandle<()>,
}

impl Drop for LocalAcpTuiTransport {
    fn drop(&mut self) {
        self.handle.cancel();
        self.pump_task.abort();
    }
}

impl LocalAcpTuiTransport {
    /// Construct a `LocalAcpTuiTransport` for a `--teleport` session along with its
    /// initial welcome/config events for `RemoteTuiConfig::initial_events`.
    #[allow(clippy::too_many_arguments)]
    pub fn new_teleport(
        cfg: AppConfig,
        session_id: Uuid,
        agent_id: String,
        handle: Arc<AcpAgentHandle>,
        agent_ev_rx: mpsc::UnboundedReceiver<NormalizedSessionEvent>,
        shadow_dir: tempfile::TempDir,
        client: Arc<DaemonClient>,
        bridge: Option<SshBridgeProcess>,
        host_alias: String,
        remote_workspace: String,
        history: Option<Arc<TeleportHistoryRecorder>>,
    ) -> Result<(Self, Vec<SequencedEvent>)> {
        let display_workspace = remote_workspace.clone();
        let backing = LocalTransportBacking::Teleport {
            client,
            _bridge: bridge.map(Box::new),
            host_alias,
            remote_workspace,
            active_tunnels: Vec::new(),
        };
        Self::new_inner(
            cfg,
            session_id,
            agent_id,
            display_workspace,
            handle,
            agent_ev_rx,
            shadow_dir,
            backing,
            history,
        )
    }

    /// Construct a `LocalAcpTuiTransport` for a Multi-Host `mesh` session along with its
    /// initial welcome/config events for `RemoteTuiConfig::initial_events`.
    #[allow(clippy::too_many_arguments)]
    pub fn new_mesh(
        cfg: AppConfig,
        session_id: Uuid,
        agent_id: String,
        handle: Arc<AcpAgentHandle>,
        agent_ev_rx: mpsc::UnboundedReceiver<NormalizedSessionEvent>,
        shadow_dir: tempfile::TempDir,
        router: Arc<MeshRouter>,
        history: Option<Arc<TeleportHistoryRecorder>>,
    ) -> Result<(Self, Vec<SequencedEvent>)> {
        let display_workspace = router.primary_workspace();
        let backing = LocalTransportBacking::Mesh {
            router,
            active_tunnels: Vec::new(),
        };
        Self::new_inner(
            cfg,
            session_id,
            agent_id,
            display_workspace,
            handle,
            agent_ev_rx,
            shadow_dir,
            backing,
            history,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn new_inner(
        cfg: AppConfig,
        session_id: Uuid,
        agent_id: String,
        display_workspace: String,
        handle: Arc<AcpAgentHandle>,
        mut agent_ev_rx: mpsc::UnboundedReceiver<NormalizedSessionEvent>,
        shadow_dir: tempfile::TempDir,
        backing: LocalTransportBacking,
        history: Option<Arc<TeleportHistoryRecorder>>,
    ) -> Result<(Self, Vec<SequencedEvent>)> {
        let attachment_dir = tempfile::Builder::new()
            .prefix("ra-local-attachments-")
            .tempdir()
            .context("failed creating private local attachment directory")?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(
                attachment_dir.path(),
                std::fs::Permissions::from_mode(0o700),
            );
        }

        // Build initial startup events (config options & mode first so the welcome card shows active model).
        let mut initial_events = Vec::new();
        let mut seq = 0_u64;
        let ts = now_ms();

        if !handle.initial_config_options.is_empty() {
            seq += 1;
            initial_events.push(SequencedEvent {
                session_id,
                seq,
                timestamp_ms: ts,
                event: NormalizedSessionEvent::ConfigOptionsUpdated {
                    options: handle.initial_config_options.clone(),
                },
            });
        }
        if let Some(mode_id) = handle.initial_mode_id.clone() {
            seq += 1;
            initial_events.push(SequencedEvent {
                session_id,
                seq,
                timestamp_ms: ts,
                event: NormalizedSessionEvent::CurrentModeUpdated { mode_id },
            });
        }
        seq += 1;
        initial_events.push(SequencedEvent {
            session_id,
            seq,
            timestamp_ms: ts,
            event: NormalizedSessionEvent::SessionCreated {
                agent_id,
                upstream_session_id: handle.upstream_session_id.clone(),
                cwd: display_workspace.clone(),
            },
        });

        let (sequenced_tx, event_rx) = mpsc::unbounded_channel::<SequencedEvent>();
        let (synthetic_tx, mut synthetic_rx) = mpsc::unbounded_channel::<NormalizedSessionEvent>();
        let pending_prompt_echoes: Arc<Mutex<VecDeque<String>>> =
            Arc::new(Mutex::new(VecDeque::new()));
        let echoes_for_pump = Arc::clone(&pending_prompt_echoes);

        if let Some(ref rec) = history {
            for ev in &initial_events {
                rec.record_event(ev);
            }
        }

        let pump_task = tokio::spawn(async move {
            let mut next_seq = seq;
            loop {
                tokio::select! {
                    maybe_agent_ev = agent_ev_rx.recv() => {
                        let Some(mut ev) = maybe_agent_ev else {
                            break;
                        };
                        match &mut ev {
                            NormalizedSessionEvent::SessionCreated { cwd, .. } => {
                                *cwd = display_workspace.clone();
                            }
                            NormalizedSessionEvent::UserMessage { text } => {
                                let mut echoes = echoes_for_pump.lock().await;
                                if should_suppress_prompt_echo(&mut echoes, text) {
                                    continue;
                                }
                            }
                            NormalizedSessionEvent::TurnCompleted { .. }
                            | NormalizedSessionEvent::AuthRequired { .. }
                            | NormalizedSessionEvent::AgentExited { .. } => {
                                echoes_for_pump.lock().await.clear();
                            }
                            _ => {}
                        }
                        next_seq += 1;
                        let wrapped = SequencedEvent {
                            session_id,
                            seq: next_seq,
                            timestamp_ms: now_ms(),
                            event: ev,
                        };
                        if let Some(ref rec) = history {
                            rec.record_event(&wrapped);
                        }
                        if sequenced_tx.send(wrapped).is_err() {
                            break;
                        }
                    }
                    maybe_synth_ev = synthetic_rx.recv() => {
                        let Some(ev) = maybe_synth_ev else {
                            break;
                        };
                        if matches!(
                            ev,
                            NormalizedSessionEvent::TurnCompleted { .. }
                                | NormalizedSessionEvent::AuthRequired { .. }
                                | NormalizedSessionEvent::AgentExited { .. }
                        ) {
                            echoes_for_pump.lock().await.clear();
                        }
                        next_seq += 1;
                        let wrapped = SequencedEvent {
                            session_id,
                            seq: next_seq,
                            timestamp_ms: now_ms(),
                            event: ev,
                        };
                        if let Some(ref rec) = history {
                            rec.record_event(&wrapped);
                        }
                        if sequenced_tx.send(wrapped).is_err() {
                            break;
                        }
                    }
                }
            }
        });

        Ok((
            Self {
                cfg,
                session_id,
                handle,
                backing,
                event_rx,
                synthetic_tx,
                _shadow_dir: shadow_dir,
                attachment_dir,
                vault: OsKeyringVault::new(),
                pending_prompt_echoes,
                pump_task,
            },
            initial_events,
        ))
    }

    fn provider_id(api: BrokerLlmApi) -> &'static str {
        match api {
            BrokerLlmApi::OpenAi => "openai",
            BrokerLlmApi::Anthropic => "anthropic",
            BrokerLlmApi::Gemini => "gemini",
        }
    }

    fn spawn_prompt_turn(&self, text: String, acp_attachments: Vec<AcpPromptAttachment>) {
        let handle = Arc::clone(&self.handle);
        let synthetic_tx = self.synthetic_tx.clone();
        let echoes = Arc::clone(&self.pending_prompt_echoes);

        tokio::spawn(async move {
            echoes.lock().await.push_back(text.clone());
            let _ = synthetic_tx.send(NormalizedSessionEvent::UserMessage { text: text.clone() });
            let _ = synthetic_tx.send(NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Running,
                detail: None,
            });

            let result = if acp_attachments.is_empty() {
                handle.send_prompt(text).await
            } else {
                handle
                    .send_prompt_with_attachments(text, acp_attachments)
                    .await
            };

            match result {
                Ok(stop_reason) => {
                    let _ =
                        synthetic_tx.send(NormalizedSessionEvent::TurnCompleted { stop_reason });
                }
                Err(err) => {
                    let msg = err.to_string();
                    let ev = if msg.contains("-32000") || msg.to_lowercase().contains("auth") {
                        NormalizedSessionEvent::AuthRequired { message: msg }
                    } else {
                        NormalizedSessionEvent::Notice {
                            level: "error".into(),
                            message: msg,
                        }
                    };
                    let _ = synthetic_tx.send(ev);
                }
            }
            let _ = synthetic_tx.send(NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Idle,
                detail: None,
            });
        });
    }

    fn active_host_label(&self) -> String {
        match &self.backing {
            LocalTransportBacking::Teleport { host_alias, .. } => host_alias.clone(),
            LocalTransportBacking::Mesh { router, .. } => router.mount_summary_label(),
        }
    }
}

impl RemoteTuiTransport for LocalAcpTuiTransport {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<SequencedEvent>>> {
        Box::pin(async move { Ok(self.event_rx.recv().await) })
    }

    fn supports_reconnect(&self) -> bool {
        false
    }

    fn send_request(&mut self, req: DaemonRequest) -> BoxFuture<'_, Result<DaemonResponse>> {
        Box::pin(async move {
            match req {
                DaemonRequest::SessionSendPrompt { text, .. } => {
                    self.spawn_prompt_turn(text, Vec::new());
                    Ok(DaemonResponse::PromptAccepted(PromptAck {
                        ra_session_id: self.session_id,
                        accepted_seq: 0,
                    }))
                }
                DaemonRequest::SessionSendPromptWithAttachments {
                    text, attachments, ..
                } => {
                    let mut acp_attachments = Vec::with_capacity(attachments.len());
                    for att in attachments {
                        let p = Path::new(&att.remote_path);
                        let image_base64 = if att.mime_type.starts_with("image/") {
                            tokio::fs::read(p)
                                .await
                                .ok()
                                .map(|b| base64::engine::general_purpose::STANDARD.encode(b))
                        } else {
                            None
                        };
                        acp_attachments.push(AcpPromptAttachment {
                            remote_path: att.remote_path,
                            mime_type: att.mime_type,
                            filename: att.filename,
                            image_base64,
                        });
                    }
                    self.spawn_prompt_turn(text, acp_attachments);
                    Ok(DaemonResponse::PromptAccepted(PromptAck {
                        ra_session_id: self.session_id,
                        accepted_seq: 0,
                    }))
                }
                DaemonRequest::SessionRespondPermission {
                    approval_id,
                    decision,
                    ..
                } => {
                    let _ = self
                        .handle
                        .respond_permission(&approval_id, decision.clone());
                    let _ = self
                        .synthetic_tx
                        .send(NormalizedSessionEvent::PermissionResolved {
                            approval_id,
                            decision,
                        });
                    Ok(DaemonResponse::Ack)
                }
                DaemonRequest::SessionCancel { .. } => {
                    self.handle.cancel();
                    Ok(DaemonResponse::Ack)
                }
                DaemonRequest::SessionSetConfigOption {
                    config_id, value, ..
                } => {
                    let options = self.handle.set_config_option(config_id, value).await?;
                    if !options.is_empty() {
                        let _ =
                            self.synthetic_tx
                                .send(NormalizedSessionEvent::ConfigOptionsUpdated {
                                    options: options.clone(),
                                });
                    }
                    Ok(DaemonResponse::SessionConfigOptions { options })
                }
                DaemonRequest::SessionSetMode { mode_id, .. } => {
                    let options = self.handle.set_mode(mode_id.clone()).await?;
                    let _ = self
                        .synthetic_tx
                        .send(NormalizedSessionEvent::CurrentModeUpdated { mode_id });
                    if !options.is_empty() {
                        let _ =
                            self.synthetic_tx
                                .send(NormalizedSessionEvent::ConfigOptionsUpdated {
                                    options: options.clone(),
                                });
                    }
                    Ok(DaemonResponse::SessionConfigOptions { options })
                }
                DaemonRequest::WorkspaceFileSearch { query, limit, .. } => match &self.backing {
                    LocalTransportBacking::Teleport {
                        client,
                        remote_workspace,
                        ..
                    } => {
                        client
                            .request(DaemonRequest::RemoteFsSearch {
                                workspace: remote_workspace.clone(),
                                query,
                                limit,
                            })
                            .await
                    }
                    LocalTransportBacking::Mesh { router, .. } => {
                        let trimmed = query.strip_prefix('@').unwrap_or(&query);
                        let (mount_filter, sub_query) = match trimmed.split_once(':') {
                            Some((alias, rest)) if router.has_mount(alias) => (Some(alias), rest),
                            _ => (None, trimmed),
                        };
                        let paths = router
                            .search_files(sub_query, mount_filter, limit)
                            .await
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let matches: Vec<RemoteFileMatch> = paths
                            .into_iter()
                            .enumerate()
                            .map(|(idx, p)| RemoteFileMatch {
                                // Composer already retains the leading `@` trigger when inserting.
                                path: p.strip_prefix('@').unwrap_or(&p).to_string(),
                                score: idx as i32,
                                indices: None,
                            })
                            .collect();
                        Ok(DaemonResponse::WorkspaceFileSearchResult { matches })
                    }
                },
                DaemonRequest::WorkspaceGitDiff { path, .. } => match &self.backing {
                    LocalTransportBacking::Teleport {
                        client,
                        remote_workspace,
                        ..
                    } => {
                        let summary =
                            fetch_teleport_git_diff(client, remote_workspace, path.as_deref())
                                .await?;
                        Ok(DaemonResponse::WorkspaceGitDiffResult(summary))
                    }
                    LocalTransportBacking::Mesh { router, .. } => {
                        let raw = router
                            .multi_host_git_diff(path.as_deref())
                            .await
                            .map_err(|e| anyhow::anyhow!(e))?;
                        let summary = parse_unified_git_diff(Some("mesh".to_string()), &raw);
                        Ok(DaemonResponse::WorkspaceGitDiffResult(summary))
                    }
                },
                DaemonRequest::SessionListPorts { .. } => match &self.backing {
                    LocalTransportBacking::Teleport { client, .. } => {
                        client
                            .request(DaemonRequest::SessionListPorts { session_id: None })
                            .await
                    }
                    LocalTransportBacking::Mesh { router, .. } => {
                        if let Some((_, client)) = router.primary_remote_client() {
                            client
                                .request(DaemonRequest::SessionListPorts { session_id: None })
                                .await
                        } else {
                            Ok(DaemonResponse::ListeningPorts(Vec::new()))
                        }
                    }
                },
                DaemonRequest::SessionList { include_closed } => match &self.backing {
                    LocalTransportBacking::Teleport { client, .. } => {
                        client
                            .request(DaemonRequest::SessionList { include_closed })
                            .await
                    }
                    LocalTransportBacking::Mesh { router, .. } => {
                        if let Some((_, client)) = router.primary_remote_client() {
                            client
                                .request(DaemonRequest::SessionList { include_closed })
                                .await
                        } else {
                            Ok(DaemonResponse::SessionList(Vec::new()))
                        }
                    }
                },
                DaemonRequest::AuditTail { limit, .. } => match &self.backing {
                    LocalTransportBacking::Teleport { client, .. } => {
                        client
                            .request(DaemonRequest::AuditTail {
                                session_id: None,
                                limit,
                            })
                            .await
                    }
                    LocalTransportBacking::Mesh { router, .. } => {
                        if let Some((_, client)) = router.primary_remote_client() {
                            client
                                .request(DaemonRequest::AuditTail {
                                    session_id: None,
                                    limit,
                                })
                                .await
                        } else {
                            Ok(DaemonResponse::AuditTailResult(Vec::new()))
                        }
                    }
                },
                DaemonRequest::CheckpointList { .. }
                | DaemonRequest::CheckpointUndo { .. }
                | DaemonRequest::CheckpointRewind { .. }
                | DaemonRequest::CheckpointFork { .. } => {
                    anyhow::bail!(
                        "shadow-Git checkpoints (/undo, /rewind, /fork) require persistent remote mode (`remote-agents run` without `--teleport` or `mesh`)"
                    )
                }
                DaemonRequest::SessionTakeover { .. } | DaemonRequest::SessionAttach { .. } => {
                    anyhow::bail!("local agent sessions always run in exclusive [Controller] mode")
                }
                DaemonRequest::SessionDetach { .. } => Ok(DaemonResponse::Ack),
                other => {
                    anyhow::bail!("operation `{other:?}` is unavailable on local agent transport")
                }
            }
        })
    }

    fn upload_attachment(
        &mut self,
        _session_id: Uuid,
        filename: String,
        _mime_type: String,
        bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<String>> {
        let dir_path = self.attachment_dir.path().to_path_buf();
        Box::pin(async move {
            let safe_name = Path::new(&filename)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment.bin");
            let dest = dir_path.join(format!("{}-{safe_name}", Uuid::new_v4().simple()));
            tokio::fs::write(&dest, &bytes).await?;
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&dest, std::fs::Permissions::from_mode(0o600));
            }
            Ok(dest.display().to_string())
        })
    }

    fn reconnect(
        &mut self,
        _session_id: Uuid,
        _after_seq: u64,
        _takeover: bool,
    ) -> BoxFuture<'_, Result<(AttachmentRole, Vec<SequencedEvent>)>> {
        Box::pin(async {
            anyhow::bail!("reconnect is not applicable for local in-process agent sessions")
        })
    }

    fn list_keyring_status(&mut self) -> Vec<(BrokerLlmApi, bool)> {
        [
            BrokerLlmApi::OpenAi,
            BrokerLlmApi::Anthropic,
            BrokerLlmApi::Gemini,
        ]
        .into_iter()
        .map(|api| {
            let present = self
                .vault
                .has_secret(Self::provider_id(api))
                .unwrap_or(false);
            (api, present)
        })
        .collect()
    }

    fn store_keyring_secret(&mut self, api: BrokerLlmApi, secret: String) -> Result<()> {
        self.vault
            .set_secret(Self::provider_id(api), SecretString::from(secret))?;
        Ok(())
    }

    fn delete_keyring_secret(&mut self, api: BrokerLlmApi) -> Result<()> {
        let _ = self.vault.delete_secret(Self::provider_id(api))?;
        Ok(())
    }

    fn format_hosts_lines(&mut self) -> Vec<Line<'static>> {
        let active_host = self.active_host_label();
        let mut lines = vec![
            Line::from(Span::styled(
                format!(" Configured SSH Hosts ({}) ", self.cfg.hosts.len()),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
        ];
        if self.cfg.hosts.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  ● {active_host} (active target)"),
                Style::default().fg(Color::Green),
            )));
            return lines;
        }
        for (alias, host) in &self.cfg.hosts {
            let is_active = alias == &active_host;
            let marker = if is_active { "● " } else { "○ " };
            let port_str = host.port.map(|p| format!(":{p}")).unwrap_or_default();
            let ws_str = host
                .default_workspace
                .as_deref()
                .map(|w| format!("  ws:{w}"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {marker}{alias:<18} "),
                    Style::default()
                        .fg(if is_active { Color::Green } else { Color::Cyan })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("{}{port_str}{ws_str}", host.destination)),
            ]));
        }
        lines
    }

    fn format_mounts_lines(&mut self) -> Vec<Line<'static>> {
        match &self.backing {
            LocalTransportBacking::Teleport {
                host_alias,
                remote_workspace,
                ..
            } => vec![
                Line::from(Span::styled(
                    " Active Workspace Mounts (1 · Teleport) ",
                    Style::default()
                        .fg(Color::Cyan)
                        .add_modifier(Modifier::BOLD),
                )),
                Line::from(""),
                Line::from(vec![
                    Span::styled(
                        "  ● remote             ",
                        Style::default()
                            .fg(Color::Green)
                            .add_modifier(Modifier::BOLD),
                    ),
                    Span::raw(format!("{host_alias}:{remote_workspace}")),
                ]),
            ],
            LocalTransportBacking::Mesh { router, .. } => {
                let entries = router.mount_entries();
                let mut lines = vec![
                    Line::from(Span::styled(
                        format!(" Active Workspace Mounts ({} · Mesh) ", entries.len()),
                        Style::default()
                            .fg(Color::Cyan)
                            .add_modifier(Modifier::BOLD),
                    )),
                    Line::from(""),
                ];
                for (alias, host, workspace, is_primary) in entries {
                    let marker = if is_primary { "● " } else { "○ " };
                    let suffix = if is_primary { " (primary)" } else { "" };
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!("  {marker}{alias:<18} "),
                            Style::default()
                                .fg(if is_primary {
                                    Color::Green
                                } else {
                                    Color::Cyan
                                })
                                .add_modifier(Modifier::BOLD),
                        ),
                        Span::raw(format!("{host}:{workspace}{suffix}")),
                    ]));
                }
                lines
            }
        }
    }

    fn open_port_tunnel(
        &mut self,
        _session_id: Uuid,
        remote_port: u16,
        local_port: Option<u16>,
    ) -> BoxFuture<'_, Result<u16>> {
        Box::pin(async move {
            match &mut self.backing {
                LocalTransportBacking::Teleport {
                    client,
                    active_tunnels,
                    ..
                } => {
                    let tunnel = client
                        .open_tcp_tunnel(None, remote_port, local_port)
                        .await?;
                    let bound = tunnel.local_port;
                    active_tunnels.push(tunnel);
                    Ok(bound)
                }
                LocalTransportBacking::Mesh {
                    router,
                    active_tunnels,
                } => {
                    let Some((_, client)) = router.primary_remote_client() else {
                        anyhow::bail!(
                            "no remote SSH mount available for port tunneling in this local-only mesh session"
                        );
                    };
                    let tunnel = client
                        .open_tcp_tunnel(None, remote_port, local_port)
                        .await?;
                    let bound = tunnel.local_port;
                    active_tunnels.push(tunnel);
                    Ok(bound)
                }
            }
        })
    }
}

async fn fetch_teleport_git_diff(
    client: &DaemonClient,
    remote_workspace: &str,
    path_filter: Option<&str>,
) -> Result<RemoteGitDiffSummary> {
    const SEP: &str = "___RA_TELEPORT_DIFF_SEP___";
    let mut script = format!(
        "git rev-parse --abbrev-ref HEAD 2>/dev/null || true; printf '\\n{SEP}\\n'; git diff --no-color"
    );
    if let Some(p) = path_filter
        && !p.trim().is_empty()
    {
        let quoted = ra_ssh::shell_join_posix(&[p.to_string()]);
        script.push_str(&format!(" -- {quoted}"));
    }

    let DaemonResponse::RemotePtySpawned { pty_id } = client
        .request(DaemonRequest::RemotePtySpawn {
            cwd: remote_workspace.to_string(),
            command: "sh".to_string(),
            args: vec!["-lc".to_string(), script],
            env: Vec::new(),
            cols: 120,
            rows: 40,
        })
        .await?
    else {
        anyhow::bail!("unexpected RemotePtySpawn response while fetching remote git diff");
    };

    let _ = client
        .request(DaemonRequest::RemotePtyWait {
            pty_id,
            timeout_ms: Some(30_000),
        })
        .await?;

    let output = match client
        .request(DaemonRequest::RemotePtyOutput { pty_id })
        .await?
    {
        DaemonResponse::RemotePtyOutputResult { output, .. } => output,
        other => anyhow::bail!("unexpected RemotePtyOutput response: {other:?}"),
    };
    let _ = client
        .request(DaemonRequest::RemotePtyRelease { pty_id })
        .await;

    let clean_out = output.replace("\r\n", "\n");
    let (branch_part, diff_part) = match clean_out.split_once(SEP) {
        Some((b, d)) => (b.trim(), d),
        None => ("", clean_out.as_str()),
    };
    let branch = if branch_part.is_empty() {
        None
    } else {
        Some(
            branch_part
                .lines()
                .next_back()
                .unwrap_or(branch_part)
                .trim()
                .to_string(),
        )
    };
    Ok(parse_unified_git_diff(branch, diff_part))
}

/// Parse standard `git diff --no-color` (and multi-host `=== [alias @ host] ... ===` grouped
/// mesh diff output) into a structured `RemoteGitDiffSummary` for `ra-tui`'s `/diff` overlay.
#[must_use]
pub fn parse_unified_git_diff(branch: Option<String>, raw: &str) -> RemoteGitDiffSummary {
    let mut files: Vec<RemoteGitFileDiff> = Vec::new();
    let mut current_prefix: Option<String> = None;
    let mut current_path: Option<String> = None;
    let mut current_lines: Vec<&str> = Vec::new();

    let flush_current = |files: &mut Vec<RemoteGitFileDiff>,
                         path_opt: &mut Option<String>,
                         lines: &mut Vec<&str>| {
        let Some(path) = path_opt.take() else {
            lines.clear();
            return;
        };
        let unified = lines.join("\n");
        let status = if lines.iter().any(|l| l.starts_with("new file mode ")) {
            "A".to_string()
        } else if lines.iter().any(|l| l.starts_with("deleted file mode ")) {
            "D".to_string()
        } else {
            "M".to_string()
        };
        let mut added = 0u32;
        let mut removed = 0u32;
        for l in lines.iter() {
            if l.starts_with('+') && !l.starts_with("+++") {
                added += 1;
            } else if l.starts_with('-') && !l.starts_with("---") {
                removed += 1;
            }
        }
        files.push(RemoteGitFileDiff {
            path,
            status,
            added,
            removed,
            unified_diff: unified,
        });
        lines.clear();
    };

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("=== [")
            && let Some((alias, _)) = rest.split_once(" @ ")
        {
            flush_current(&mut files, &mut current_path, &mut current_lines);
            current_prefix = Some(format!("@{}:", alias.trim()));
            continue;
        }
        if let Some(rest) = line.strip_prefix("diff --git ") {
            flush_current(&mut files, &mut current_path, &mut current_lines);
            let rel = extract_git_diff_path(rest);
            let full_path = match &current_prefix {
                Some(pref) => format!("{pref}{rel}"),
                None => rel,
            };
            current_path = Some(full_path);
            current_lines.push(line);
            continue;
        }
        if current_path.is_some() {
            current_lines.push(line);
        }
    }
    flush_current(&mut files, &mut current_path, &mut current_lines);

    let changed_files = files.len() as u32;
    let added: u32 = files.iter().map(|f| f.added).sum();
    let removed: u32 = files.iter().map(|f| f.removed).sum();

    RemoteGitDiffSummary {
        branch,
        changed_files,
        added,
        removed,
        files,
    }
}

fn extract_git_diff_path(rest: &str) -> String {
    if let Some((_, b_side)) = rest.split_once(" b/") {
        return b_side.trim().trim_matches('"').to_string();
    }
    rest.split_whitespace()
        .next_back()
        .unwrap_or(rest)
        .trim_start_matches("b/")
        .trim_matches('"')
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_host_and_mesh_grouped_git_diffs() {
        let raw = "\
=== [ui @ local] /home/dev/ui ===
 M src/App.tsx
diff --git a/src/App.tsx b/src/App.tsx
index 111..222 100644
--- a/src/App.tsx
+++ b/src/App.tsx
@@ -1,2 +1,3 @@
-const old = 1;
+const next = 2;
+const extra = 3;
=== [api @ gpu-box] /srv/api ===
diff --git a/src/lib.rs b/src/lib.rs
new file mode 100644
--- /dev/null
+++ b/src/lib.rs
@@ -0,0 +1 @@
+pub fn ok() {}
";
        let summary = parse_unified_git_diff(Some("mesh".into()), raw);
        assert_eq!(summary.branch.as_deref(), Some("mesh"));
        assert_eq!(summary.changed_files, 2);
        assert_eq!(summary.added, 3);
        assert_eq!(summary.removed, 1);
        assert_eq!(summary.files[0].path, "@ui:src/App.tsx");
        assert_eq!(summary.files[0].status, "M");
        assert_eq!(summary.files[1].path, "@api:src/lib.rs");
        assert_eq!(summary.files[1].status, "A");
    }

    #[test]
    fn suppresses_exact_and_chunked_prompt_echoes() {
        let mut echoes = VecDeque::from(["hello world".to_string()]);
        assert!(should_suppress_prompt_echo(&mut echoes, "hello "));
        assert!(should_suppress_prompt_echo(&mut echoes, "world"));
        assert!(echoes.is_empty());
        assert!(!should_suppress_prompt_echo(&mut echoes, "other"));
    }
}
