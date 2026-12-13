use crate::attachments::AttachmentManager;
use crate::audit::AuditLog;
use crate::broker::BrokerManager;
use crate::ephemeral_auth::EphemeralAuthManager;
use crate::port_watch::discover_listening_ports;
use crate::snapshots::WorkspaceSnapshotter;
use crate::store::SessionStore;
use crate::supervisor::{build_agent_env, resolve_agent_command};
use crate::workspace::{inspect_workspace, is_within_roots};
use crate::worktree::WorktreeManager;
use base64::Engine;
use ra_acp::{
    AcpAgentHandle, AcpError, AcpLaunchSpec, AcpPromptAttachment, AcpProviderEndpoint,
    probe_agent_capabilities,
};
use ra_config::builtin_agents;
use ra_proto::{
    AcpProtocolPreference, AgentPreflightStatus, AttachMode, AttachmentRef, AttachmentRole,
    AuditAction, AuthMode, CheckpointForkResult, CheckpointRestoreResult, CheckpointSummary,
    MuxFrame, NormalizedSessionEvent, PermissionDecision, PermissionMode, PromptAck, PruneReport,
    RemoteGitDiffSummary, SequencedEvent, SessionConfigOptionSummary, SessionStatus,
    SessionSummary, WireError, WireErrorCode,
};
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::{Mutex, broadcast, mpsc};
use uuid::Uuid;

struct LiveSession {
    handle: AcpAgentHandle,
    event_tx: mpsc::UnboundedSender<NormalizedSessionEvent>,
    tx: broadcast::Sender<SequencedEvent>,
    config_options: Mutex<Vec<SessionConfigOptionSummary>>,
    pending_prompt_echoes: Mutex<VecDeque<String>>,
}

#[derive(Default)]
struct SessionLockState {
    controller: Option<Uuid>,
    roles: HashMap<Uuid, AttachmentRole>,
}

/// Manages live ACP agent subprocesses, SQLite event persistence, multi-client locks,
/// Model B broker wiring, staged attachments, and audit logging.
pub struct SessionManager {
    store: Arc<SessionStore>,
    probed_env: Arc<HashMap<String, String>>,
    live: Arc<Mutex<HashMap<Uuid, Arc<LiveSession>>>>,
    locks: Mutex<HashMap<Uuid, SessionLockState>>,
    client_sinks: Mutex<HashMap<Uuid, mpsc::UnboundedSender<MuxFrame>>>,
    broker: Arc<BrokerManager>,
    ephemeral_auth: Arc<EphemeralAuthManager>,
    attachments: Arc<AttachmentManager>,
    snapshots: Arc<WorkspaceSnapshotter>,
    audit: Arc<AuditLog>,
    actor_uid: u32,
}

impl SessionManager {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        store: Arc<SessionStore>,
        probed_env: HashMap<String, String>,
        broker: Arc<BrokerManager>,
        attachments: Arc<AttachmentManager>,
        snapshots: Arc<WorkspaceSnapshotter>,
        audit: Arc<AuditLog>,
        actor_uid: u32,
    ) -> Self {
        Self {
            store,
            probed_env: Arc::new(probed_env),
            live: Arc::new(Mutex::new(HashMap::new())),
            locks: Mutex::new(HashMap::new()),
            client_sinks: Mutex::new(HashMap::new()),
            broker,
            ephemeral_auth: Arc::new(EphemeralAuthManager::default()),
            attachments,
            snapshots,
            audit,
            actor_uid,
        }
    }

    pub fn ephemeral_auth(&self) -> &Arc<EphemeralAuthManager> {
        &self.ephemeral_auth
    }

    /// Push a live-only (`seq = 0`, never persisted to SQLite) event directly to the session's
    /// active controller client (used for rotated OAuth credentials and live port discoveries).
    pub async fn send_live_event_to_controller(
        &self,
        session_id: Uuid,
        event: NormalizedSessionEvent,
    ) {
        let controller_id = {
            let locks = self.locks.lock().await;
            locks.get(&session_id).and_then(|s| s.controller)
        };
        let Some(cid) = controller_id else {
            return;
        };
        let sink = self.client_sinks.lock().await.get(&cid).cloned();
        let Some(tx) = sink else {
            return;
        };
        let seq_ev = SequencedEvent {
            session_id,
            seq: 0,
            timestamp_ms: now_ms(),
            event,
        };
        if let Ok(frame) = MuxFrame::encode(0, ra_proto::FrameType::SessionEvent, &seq_ev) {
            let _ = tx.send(frame);
        }
    }

    pub fn audit(&self) -> &AuditLog {
        &self.audit
    }

    pub async fn active_count(&self) -> usize {
        self.live.lock().await.len()
    }

    pub fn probed_env(&self) -> &HashMap<String, String> {
        &self.probed_env
    }

    /// Query listening localhost TCP ports owned by `session_id`'s process tree (or daemon user).
    pub async fn list_listening_ports(
        &self,
        session_id: Option<Uuid>,
    ) -> Vec<ra_proto::RemotePortInfo> {
        let root_pgid = if let Some(sid) = session_id {
            self.live
                .lock()
                .await
                .get(&sid)
                .and_then(|l| l.handle.pgid())
                .and_then(|p| u32::try_from(p).ok())
        } else {
            None
        };
        let uid = self.actor_uid;
        tokio::task::spawn_blocking(move || discover_listening_ports(root_pgid, uid))
            .await
            .unwrap_or_default()
    }

    pub async fn register_client_sink(
        &self,
        client_id: Uuid,
        out_tx: mpsc::UnboundedSender<MuxFrame>,
    ) {
        self.client_sinks.lock().await.insert(client_id, out_tx);
    }

    pub async fn unregister_client(&self, client_id: Uuid) {
        self.client_sinks.lock().await.remove(&client_id);

        let released_sessions = {
            let mut locks = self.locks.lock().await;
            let mut released = Vec::new();
            for (sid, state) in locks.iter_mut() {
                state.roles.remove(&client_id);
                if state.controller == Some(client_id) {
                    state.controller = None;
                    released.push(*sid);
                }
            }
            released
        };

        for sid in released_sessions {
            self.emit_session_event(
                sid,
                NormalizedSessionEvent::ControllerChanged {
                    new_controller: None,
                    reason: "controller disconnected".into(),
                },
            )
            .await;
        }

        let affected_broker_sessions = self.broker.remove_client(client_id).await;
        for sid in affected_broker_sessions {
            self.emit_session_event(
                sid,
                NormalizedSessionEvent::BrokerDisconnected {
                    message: "Model B local credential broker client disconnected".into(),
                },
            )
            .await;
        }
    }

    pub async fn preflight(
        &self,
        agent_id: &str,
        command: &str,
        args: &[String],
        env_allowlist: &[String],
        protocol_preference: AcpProtocolPreference,
    ) -> AgentPreflightStatus {
        let resolved = resolve_agent_command(agent_id, command, &self.probed_env);
        let auth_hint = builtin_agents()
            .into_iter()
            .find(|a| a.id == agent_id)
            .map(|a| a.auth_hint);

        let Some(cmd_path) = resolved else {
            return AgentPreflightStatus {
                agent_id: agent_id.to_string(),
                command_found: false,
                resolved_command: None,
                capabilities: None,
                auth_hint,
                error: Some(format!("command `{command}` not found in remote PATH")),
            };
        };

        let env = build_agent_env(&self.probed_env, env_allowlist, &[]);
        match probe_agent_capabilities(
            &cmd_path.display().to_string(),
            args,
            &env,
            protocol_preference,
        )
        .await
        {
            Ok(caps) => AgentPreflightStatus {
                agent_id: agent_id.to_string(),
                command_found: true,
                resolved_command: Some(cmd_path.display().to_string()),
                capabilities: Some(caps),
                auth_hint,
                error: None,
            },
            Err(err) => AgentPreflightStatus {
                agent_id: agent_id.to_string(),
                command_found: true,
                resolved_command: Some(cmd_path.display().to_string()),
                capabilities: None,
                auth_hint,
                error: Some(err.to_string()),
            },
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn create_session(
        &self,
        creator_client_id: Uuid,
        agent_id: String,
        command: String,
        args: Vec<String>,
        cwd: String,
        additional_directories: Vec<String>,
        permission_mode: PermissionMode,
        extra_env: Vec<(String, String)>,
        protocol_preference: AcpProtocolPreference,
        requested_session_id: Option<Uuid>,
        auth_mode: AuthMode,
        native_codex: bool,
    ) -> Result<SessionSummary, WireError> {
        let ws = inspect_workspace(&cwd).await;
        if !ws.exists || !ws.is_dir {
            return Err(WireError::new(
                WireErrorCode::WorkspaceMissing,
                format!("workspace directory does not exist: {}", ws.canonical_path),
            ));
        }

        let resolved_cmd = resolve_agent_command(&agent_id, &command, &self.probed_env)
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::AgentUnavailable,
                    format!("agent command `{command}` not found on remote host"),
                )
            })?;

        let extra_dirs = resolve_extra_dirs(
            &ws.canonical_path,
            &additional_directories,
            &ws.additional_directories,
        )?;

        let ra_session_id = requested_session_id.unwrap_or_else(Uuid::now_v7);

        let mut merged_extra_env = extra_env;
        let mut broker_providers = Vec::new();
        if auth_mode == AuthMode::LocalBroker {
            let broker_env = self.broker.env_vars_for_session(ra_session_id).await;
            let eps = self.broker.endpoints_for_session(ra_session_id).await;
            for ep in &eps {
                let tok = broker_env
                    .iter()
                    .find(|(k, _)| k == &ep.env_var_name)
                    .map(|(_, v)| v.clone())
                    .unwrap_or_default();
                let headers = match ep.api_type {
                    ra_proto::BrokerLlmApi::OpenAi => {
                        vec![("Authorization".into(), format!("Bearer {tok}"))]
                    }
                    ra_proto::BrokerLlmApi::Anthropic => vec![("x-api-key".into(), tok)],
                    ra_proto::BrokerLlmApi::Gemini => vec![("x-goog-api-key".into(), tok)],
                };
                broker_providers.push(AcpProviderEndpoint {
                    provider_id: ep.provider_id.clone(),
                    api_type: ep.api_type,
                    base_url: ep.listen_url.clone(),
                    headers,
                });
            }
            merged_extra_env.extend(broker_env);
        } else if auth_mode == AuthMode::LocalIdentity {
            merged_extra_env.extend(
                self.ephemeral_auth
                    .env_vars_for_session(ra_session_id)
                    .await,
            );
        }

        let env = build_agent_env(
            &self.probed_env,
            &agent_env_allowlist(&agent_id),
            &merged_extra_env,
        );

        let (event_tx, event_rx) = mpsc::unbounded_channel::<NormalizedSessionEvent>();
        let (bcast_tx, _) = broadcast::channel::<SequencedEvent>(512);

        let spec = AcpLaunchSpec {
            agent_id: agent_id.clone(),
            command: resolved_cmd.display().to_string(),
            args,
            cwd: PathBuf::from(&ws.canonical_path),
            additional_directories: extra_dirs,
            env,
            permission_mode,
            protocol_preference,
            resume_upstream_session_id: None,
            broker_providers,
            native_codex,
            remote_backend: None,
            mcp_servers: Vec::new(),
            clear_inherited_env: false,
            initial_prompt_preamble: None,
            teleport_tool_policy: ra_acp::TeleportToolPolicy::Disabled,
        };

        let handle = AcpAgentHandle::spawn_and_start(spec, event_tx.clone())
            .await
            .map_err(map_acp_error)?;

        let now = now_ms();
        let summary = SessionSummary {
            ra_session_id,
            agent_id: agent_id.clone(),
            upstream_session_id: Some(handle.upstream_session_id.clone()),
            workspace_cwd: ws.canonical_path.clone(),
            title: None,
            status: SessionStatus::Idle,
            permission_mode,
            created_at_ms: now,
            updated_at_ms: now,
            last_seq: 0,
        };

        self.store
            .insert_session(&summary)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let _ = self.store.append_event(
            ra_session_id,
            now,
            NormalizedSessionEvent::SessionCreated {
                agent_id: agent_id.clone(),
                upstream_session_id: handle.upstream_session_id.clone(),
                cwd: ws.canonical_path.clone(),
            },
        );
        if !handle.initial_config_options.is_empty() {
            let _ = self.store.append_event(
                ra_session_id,
                now,
                NormalizedSessionEvent::ConfigOptionsUpdated {
                    options: handle.initial_config_options.clone(),
                },
            );
        }
        if let Some(mode_id) = &handle.initial_mode_id {
            let _ = self.store.append_event(
                ra_session_id,
                now,
                NormalizedSessionEvent::CurrentModeUpdated {
                    mode_id: mode_id.clone(),
                },
            );
        }

        {
            let mut locks = self.locks.lock().await;
            let entry = locks.entry(ra_session_id).or_default();
            entry.controller = Some(creator_client_id);
            entry
                .roles
                .insert(creator_client_id, AttachmentRole::Controller);
        }

        self.register_live_session(ra_session_id, handle, event_tx, bcast_tx, event_rx)
            .await;

        let _ = self.audit.record(
            &creator_client_id.to_string(),
            AuditAction::SessionCreate,
            Some(ra_session_id),
            format!(
                "agent={agent_id} auth_mode={auth_mode} cwd={}",
                ws.canonical_path
            ),
        );

        Ok(summary)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn resume_session(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        command: String,
        args: Vec<String>,
        additional_directories: Vec<String>,
        permission_mode: PermissionMode,
        extra_env: Vec<(String, String)>,
        protocol_preference: AcpProtocolPreference,
        auth_mode: AuthMode,
        native_codex: bool,
    ) -> Result<SessionSummary, WireError> {
        let mut summary = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                )
            })?;

        if self.live.lock().await.contains_key(&session_id) {
            return Ok(summary);
        }
        if summary.status == SessionStatus::Closed {
            return Err(WireError::new(
                WireErrorCode::Conflict,
                format!("session {session_id} is closed"),
            ));
        }

        let upstream_id = summary.upstream_session_id.clone().ok_or_else(|| {
            WireError::new(
                WireErrorCode::Conflict,
                "session has no upstream ACP session ID to resume",
            )
        })?;

        let ws = inspect_workspace(&summary.workspace_cwd).await;
        if !ws.exists || !ws.is_dir {
            return Err(WireError::new(
                WireErrorCode::WorkspaceMissing,
                format!(
                    "workspace directory no longer exists: {}",
                    ws.canonical_path
                ),
            ));
        }

        let resolved_cmd = resolve_agent_command(&summary.agent_id, &command, &self.probed_env)
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::AgentUnavailable,
                    format!("agent command `{command}` not found on remote host"),
                )
            })?;

        let extra_dirs = resolve_extra_dirs(
            &ws.canonical_path,
            &additional_directories,
            &ws.additional_directories,
        )?;
        let mut merged_extra_env = extra_env;
        if auth_mode == AuthMode::LocalBroker {
            merged_extra_env.extend(self.broker.env_vars_for_session(session_id).await);
        } else if auth_mode == AuthMode::LocalIdentity {
            merged_extra_env.extend(self.ephemeral_auth.env_vars_for_session(session_id).await);
        }
        let env = build_agent_env(
            &self.probed_env,
            &agent_env_allowlist(&summary.agent_id),
            &merged_extra_env,
        );

        let (event_tx, event_rx) = mpsc::unbounded_channel::<NormalizedSessionEvent>();
        let (bcast_tx, _) = broadcast::channel::<SequencedEvent>(512);

        let spec = AcpLaunchSpec {
            agent_id: summary.agent_id.clone(),
            command: resolved_cmd.display().to_string(),
            args,
            cwd: PathBuf::from(&ws.canonical_path),
            additional_directories: extra_dirs,
            env,
            permission_mode,
            protocol_preference,
            resume_upstream_session_id: Some(upstream_id),
            broker_providers: Vec::new(),
            native_codex,
            remote_backend: None,
            mcp_servers: Vec::new(),
            clear_inherited_env: false,
            initial_prompt_preamble: None,
            teleport_tool_policy: ra_acp::TeleportToolPolicy::Disabled,
        };

        let handle = AcpAgentHandle::spawn_and_start(spec, event_tx.clone())
            .await
            .map_err(map_acp_error)?;

        let now = now_ms();
        summary.status = SessionStatus::Idle;
        summary.updated_at_ms = now;
        let _ = self
            .store
            .update_status(session_id, SessionStatus::Idle, now);
        if let Ok(seq_ev) = self.store.append_event(
            session_id,
            now,
            NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Idle,
                detail: Some("resumed session via ACP".into()),
            },
        ) {
            let _ = bcast_tx.send(seq_ev);
        }

        let initial_options = handle.initial_config_options.clone();
        let initial_mode = handle.initial_mode_id.clone();
        self.register_live_session(session_id, handle, event_tx, bcast_tx, event_rx)
            .await;
        if !initial_options.is_empty() {
            self.emit_session_event(
                session_id,
                NormalizedSessionEvent::ConfigOptionsUpdated {
                    options: initial_options,
                },
            )
            .await;
        }
        if let Some(mode_id) = initial_mode {
            self.emit_session_event(
                session_id,
                NormalizedSessionEvent::CurrentModeUpdated { mode_id },
            )
            .await;
        }

        let _ = self.audit.record(
            &client_id.to_string(),
            AuditAction::SessionResume,
            Some(session_id),
            format!("agent={}", summary.agent_id),
        );

        Ok(summary)
    }

    async fn register_live_session(
        &self,
        ra_session_id: Uuid,
        handle: AcpAgentHandle,
        event_tx: mpsc::UnboundedSender<NormalizedSessionEvent>,
        bcast_tx: broadcast::Sender<SequencedEvent>,
        mut event_rx: mpsc::UnboundedReceiver<NormalizedSessionEvent>,
    ) {
        let initial_options = handle.initial_config_options.clone();
        let pgid_u32 = handle.pgid().and_then(|p| u32::try_from(p).ok());
        let live = Arc::new(LiveSession {
            handle,
            event_tx,
            tx: bcast_tx.clone(),
            config_options: Mutex::new(initial_options),
            pending_prompt_echoes: Mutex::new(VecDeque::new()),
        });
        self.live
            .lock()
            .await
            .insert(ra_session_id, Arc::clone(&live));

        // Spawn lightweight 2s port watcher for this session's process group (live-only seq=0 events).
        if let Some(root_pgid) = pgid_u32 {
            let live_for_ports = Arc::clone(&self.live);
            let bcast_for_ports = bcast_tx.clone();
            let uid = self.actor_uid;
            tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_secs(2));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                let mut last_ports: Vec<ra_proto::RemotePortInfo> = Vec::new();
                loop {
                    interval.tick().await;
                    if !live_for_ports.lock().await.contains_key(&ra_session_id) {
                        break;
                    }
                    let ports = tokio::task::spawn_blocking(move || {
                        discover_listening_ports(Some(root_pgid), uid)
                    })
                    .await
                    .unwrap_or_default();
                    if ports != last_ports {
                        last_ports = ports.clone();
                        let _ = bcast_for_ports.send(SequencedEvent {
                            session_id: ra_session_id,
                            seq: 0,
                            timestamp_ms: now_ms(),
                            event: NormalizedSessionEvent::ListeningPortsChanged { ports },
                        });
                    }
                }
            });
        }

        let store = Arc::clone(&self.store);
        let live_map = Arc::clone(&self.live);
        tokio::spawn(async move {
            while let Some(ev) = event_rx.recv().await {
                let ts = now_ms();
                match &ev {
                    NormalizedSessionEvent::UserMessage { text } => {
                        let mut echoes = live.pending_prompt_echoes.lock().await;
                        if let Some(front) = echoes.front_mut() {
                            if *front == *text || front.trim() == text.trim() {
                                echoes.pop_front();
                                continue;
                            } else if let Some(rest) = front.strip_prefix(text.as_str()) {
                                if rest.is_empty() {
                                    echoes.pop_front();
                                } else {
                                    *front = rest.to_string();
                                }
                                continue;
                            }
                        }
                    }
                    NormalizedSessionEvent::ConfigOptionsUpdated { options } => {
                        *live.config_options.lock().await = options.clone();
                    }
                    NormalizedSessionEvent::PermissionRequested {
                        approval_id, title, ..
                    } => {
                        let _ =
                            store.insert_pending_approval(approval_id, ra_session_id, title, ts);
                        let _ =
                            store.update_status(ra_session_id, SessionStatus::WaitingApproval, ts);
                    }
                    NormalizedSessionEvent::PermissionResolved { .. }
                    | NormalizedSessionEvent::MessageChunk { .. } => {
                        let _ = store.update_status(ra_session_id, SessionStatus::Running, ts);
                    }
                    NormalizedSessionEvent::TurnCompleted { .. }
                    | NormalizedSessionEvent::AuthRequired { .. } => {
                        live.pending_prompt_echoes.lock().await.clear();
                        let _ = store.update_status(ra_session_id, SessionStatus::Idle, ts);
                    }
                    NormalizedSessionEvent::AgentExited { .. } => {
                        live.pending_prompt_echoes.lock().await.clear();
                        let _ = store.update_status(ra_session_id, SessionStatus::Failed, ts);
                        live_map.lock().await.remove(&ra_session_id);
                    }
                    _ => {}
                }
                if let Ok(seq_ev) = store.append_event(ra_session_id, ts, ev) {
                    let _ = bcast_tx.send(seq_ev);
                }
            }
        });
    }

    pub fn list_sessions(&self, include_closed: bool) -> Result<Vec<SessionSummary>, WireError> {
        self.store
            .list_sessions(include_closed)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))
    }

    pub fn get_session_summary(&self, session_id: Uuid) -> Result<SessionSummary, WireError> {
        self.store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                )
            })
    }

    pub async fn attach(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        after_seq: u64,
        mode: AttachMode,
    ) -> Result<
        (
            SessionSummary,
            Vec<SequencedEvent>,
            Option<broadcast::Receiver<SequencedEvent>>,
            AttachmentRole,
            Option<String>,
        ),
        WireError,
    > {
        let session = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                )
            })?;

        let mut events = self
            .store
            .events_after(session_id, after_seq)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let live_opt = self.live.lock().await.get(&session_id).cloned();
        let rx = live_opt.as_ref().map(|l| l.tx.subscribe());
        if let Some(live) = &live_opt {
            let has_cfg = events
                .iter()
                .any(|e| matches!(e.event, NormalizedSessionEvent::ConfigOptionsUpdated { .. }));
            if !has_cfg {
                let cached = live.config_options.lock().await.clone();
                if !cached.is_empty() {
                    events.push(SequencedEvent {
                        session_id,
                        seq: 0,
                        timestamp_ms: now_ms(),
                        event: NormalizedSessionEvent::ConfigOptionsUpdated { options: cached },
                    });
                }
            }
        }

        let (assigned_role, controller_id, evicted_controller, acquired_new) = {
            let mut locks = self.locks.lock().await;
            let state = locks.entry(session_id).or_default();
            match mode {
                AttachMode::ReadOnly => {
                    state.roles.insert(client_id, AttachmentRole::Observer);
                    (
                        AttachmentRole::Observer,
                        state.controller.map(|u| u.to_string()),
                        None,
                        false,
                    )
                }
                AttachMode::Controller => {
                    if state.controller.is_none() || state.controller == Some(client_id) {
                        let newly = state.controller != Some(client_id);
                        state.controller = Some(client_id);
                        state.roles.insert(client_id, AttachmentRole::Controller);
                        (
                            AttachmentRole::Controller,
                            Some(client_id.to_string()),
                            None,
                            newly,
                        )
                    } else {
                        state.roles.insert(client_id, AttachmentRole::Observer);
                        (
                            AttachmentRole::Observer,
                            state.controller.map(|u| u.to_string()),
                            None,
                            false,
                        )
                    }
                }
                AttachMode::Takeover => {
                    let prev = state.controller.filter(|&c| c != client_id);
                    if let Some(old_id) = prev {
                        state.roles.insert(old_id, AttachmentRole::Observer);
                    }
                    state.controller = Some(client_id);
                    state.roles.insert(client_id, AttachmentRole::Controller);
                    (
                        AttachmentRole::Controller,
                        Some(client_id.to_string()),
                        prev,
                        true,
                    )
                }
            }
        };

        if let Some(evicted) = evicted_controller {
            self.notify_takeover(session_id, evicted, client_id).await;
        } else if acquired_new {
            self.emit_session_event(
                session_id,
                NormalizedSessionEvent::ControllerChanged {
                    new_controller: Some(client_id.to_string()),
                    reason: "attached".into(),
                },
            )
            .await;
        }

        let _ = self.audit.record(
            &client_id.to_string(),
            if evicted_controller.is_some() {
                AuditAction::Takeover
            } else {
                AuditAction::ClientAttach
            },
            Some(session_id),
            format!("role={assigned_role:?} mode={mode:?}"),
        );

        Ok((session, events, rx, assigned_role, controller_id))
    }

    pub async fn takeover(&self, client_id: Uuid, session_id: Uuid) -> Result<(), WireError> {
        let _ = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                )
            })?;

        let evicted = {
            let mut locks = self.locks.lock().await;
            let state = locks.entry(session_id).or_default();
            let prev = state.controller.filter(|&c| c != client_id);
            if let Some(old) = prev {
                state.roles.insert(old, AttachmentRole::Observer);
            }
            state.controller = Some(client_id);
            state.roles.insert(client_id, AttachmentRole::Controller);
            prev
        };

        if let Some(old) = evicted {
            self.notify_takeover(session_id, old, client_id).await;
        } else {
            self.emit_session_event(
                session_id,
                NormalizedSessionEvent::ControllerChanged {
                    new_controller: Some(client_id.to_string()),
                    reason: "takeover".into(),
                },
            )
            .await;
        }

        let _ = self.audit.record(
            &client_id.to_string(),
            AuditAction::Takeover,
            Some(session_id),
            "explicit SessionTakeover",
        );

        Ok(())
    }

    pub async fn detach_client(&self, client_id: Uuid, session_id: Uuid) {
        let released = {
            let mut locks = self.locks.lock().await;
            if let Some(state) = locks.get_mut(&session_id) {
                state.roles.remove(&client_id);
                if state.controller == Some(client_id) {
                    state.controller = None;
                    true
                } else {
                    false
                }
            } else {
                false
            }
        };
        if released {
            self.emit_session_event(
                session_id,
                NormalizedSessionEvent::ControllerChanged {
                    new_controller: None,
                    reason: "detached".into(),
                },
            )
            .await;
        }
    }

    async fn notify_takeover(&self, session_id: Uuid, evicted_client: Uuid, by_client: Uuid) {
        // Deliver out-of-band `DetachedByTakeover` (seq=0) directly to the evicted client.
        if let Some(tx) = self.client_sinks.lock().await.get(&evicted_client).cloned() {
            let ev = SequencedEvent {
                session_id,
                seq: 0,
                timestamp_ms: now_ms(),
                event: NormalizedSessionEvent::DetachedByTakeover {
                    by_client: by_client.to_string(),
                },
            };
            if let Ok(frame) = MuxFrame::encode(0, ra_proto::FrameType::SessionEvent, &ev) {
                let _ = tx.send(frame);
            }
        }
        self.emit_session_event(
            session_id,
            NormalizedSessionEvent::ControllerChanged {
                new_controller: Some(by_client.to_string()),
                reason: "takeover".into(),
            },
        )
        .await;
    }

    async fn emit_session_event(&self, session_id: Uuid, event: NormalizedSessionEvent) {
        let ts = now_ms();
        if let Ok(seq_ev) = self.store.append_event(session_id, ts, event)
            && let Some(live) = self.live.lock().await.get(&session_id).cloned()
        {
            let _ = live.tx.send(seq_ev);
        }
    }

    async fn ensure_controller(&self, session_id: Uuid, client_id: Uuid) -> Result<(), WireError> {
        let locks = self.locks.lock().await;
        let Some(state) = locks.get(&session_id) else {
            return Ok(());
        };
        if state.roles.get(&client_id) == Some(&AttachmentRole::Observer) {
            return Err(WireError::new(
                WireErrorCode::Conflict,
                "client is attached as ReadOnly observer; attach with --takeover to acquire write control",
            ));
        }
        if let Some(ctrl) = state.controller
            && ctrl != client_id
        {
            return Err(WireError::new(
                WireErrorCode::Conflict,
                format!(
                    "session is controlled by client {ctrl}; attach with --takeover to claim control"
                ),
            ));
        }
        Ok(())
    }

    pub async fn send_prompt(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        text: String,
    ) -> Result<PromptAck, WireError> {
        self.send_prompt_with_attachments(client_id, session_id, text, Vec::new())
            .await
    }

    pub async fn send_prompt_with_attachments(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        text: String,
        attachments: Vec<AttachmentRef>,
    ) -> Result<PromptAck, WireError> {
        self.ensure_controller(session_id, client_id).await?;

        let live = self
            .live
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::AgentExited,
                    "session is not active in daemon (resume/start a live session)",
                )
            })?;

        let mut acp_attachments = Vec::with_capacity(attachments.len());
        for att in attachments {
            let p = Path::new(&att.remote_path);
            if !self.attachments.is_session_attachment(session_id, p) {
                return Err(WireError::new(
                    WireErrorCode::WorkspaceBoundaryViolation,
                    format!(
                        "attachment `{}` is outside session staging directory",
                        att.remote_path
                    ),
                ));
            }
            let image_base64 = if att.mime_type.starts_with("image/") {
                std::fs::read(p)
                    .ok()
                    .map(|bytes| base64::engine::general_purpose::STANDARD.encode(bytes))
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

        let ts = now_ms();
        let _ = self
            .store
            .update_status(session_id, SessionStatus::Running, ts);
        let ack_ev = self
            .store
            .append_event(
                session_id,
                ts,
                NormalizedSessionEvent::UserMessage { text: text.clone() },
            )
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        let _ = live.tx.send(ack_ev.clone());

        // Capture a fast shadow-Git checkpoint right before the agent begins editing files.
        if let Ok(Some(session_meta)) = self.store.get_session(session_id) {
            let prev_cp = self.store.latest_checkpoint(session_id).ok().flatten();
            let next_turn = prev_cp.as_ref().map(|c| c.turn_number + 1).unwrap_or(1);
            let prev_sha = prev_cp.as_ref().map(|c| c.commit_sha.as_str());
            match self
                .snapshots
                .capture_pre_turn(
                    session_id,
                    Path::new(&session_meta.workspace_cwd),
                    next_turn,
                    prev_sha,
                    &text,
                    ack_ev.seq,
                    ts,
                )
                .await
            {
                Ok(cp) => {
                    let _ = self.store.insert_checkpoint(session_id, &cp);
                    self.emit_session_event(
                        session_id,
                        NormalizedSessionEvent::CheckpointCaptured { checkpoint: cp },
                    )
                    .await;
                }
                Err(err) => {
                    tracing::debug!(
                        session_id = %session_id,
                        error = %err,
                        "skipping pre-turn shadow-Git checkpoint capture"
                    );
                }
            }
        }

        live.pending_prompt_echoes
            .lock()
            .await
            .push_back(text.clone());

        tokio::spawn(async move {
            let result = if acp_attachments.is_empty() {
                live.handle.send_prompt(text).await
            } else {
                live.handle
                    .send_prompt_with_attachments(text, acp_attachments)
                    .await
            };
            let ev = match result {
                Ok(stop_reason) => NormalizedSessionEvent::TurnCompleted { stop_reason },
                Err(err) => {
                    let msg = err.to_string();
                    if msg.contains("-32000") || msg.to_lowercase().contains("auth") {
                        NormalizedSessionEvent::AuthRequired { message: msg }
                    } else {
                        NormalizedSessionEvent::Notice {
                            level: "error".into(),
                            message: msg,
                        }
                    }
                }
            };
            let _ = live.event_tx.send(ev);
        });

        Ok(PromptAck {
            ra_session_id: session_id,
            accepted_seq: ack_ev.seq,
        })
    }

    pub async fn cancel(&self, client_id: Uuid, session_id: Uuid) -> Result<(), WireError> {
        self.ensure_controller(session_id, client_id).await?;
        let live = self
            .live
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .ok_or_else(|| WireError::new(WireErrorCode::NotFound, "session not active"))?;
        live.handle.cancel();
        Ok(())
    }

    pub async fn set_config_option(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        config_id: String,
        value: String,
    ) -> Result<Vec<SessionConfigOptionSummary>, WireError> {
        self.ensure_controller(session_id, client_id).await?;
        let live = self
            .live
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .ok_or_else(|| WireError::new(WireErrorCode::NotFound, "session not active"))?;
        let options = live
            .handle
            .set_config_option(config_id, value)
            .await
            .map_err(map_acp_error)?;
        if !options.is_empty() {
            *live.config_options.lock().await = options.clone();
            self.emit_session_event(
                session_id,
                NormalizedSessionEvent::ConfigOptionsUpdated {
                    options: options.clone(),
                },
            )
            .await;
        }
        Ok(options)
    }

    pub async fn set_mode(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        mode_id: String,
    ) -> Result<Vec<SessionConfigOptionSummary>, WireError> {
        self.ensure_controller(session_id, client_id).await?;
        let live = self
            .live
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .ok_or_else(|| WireError::new(WireErrorCode::NotFound, "session not active"))?;
        let options = live
            .handle
            .set_mode(mode_id.clone())
            .await
            .map_err(map_acp_error)?;
        self.emit_session_event(
            session_id,
            NormalizedSessionEvent::CurrentModeUpdated { mode_id },
        )
        .await;
        if !options.is_empty() {
            *live.config_options.lock().await = options.clone();
            self.emit_session_event(
                session_id,
                NormalizedSessionEvent::ConfigOptionsUpdated {
                    options: options.clone(),
                },
            )
            .await;
        }
        Ok(options)
    }

    pub async fn respond_permission(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        approval_id: String,
        decision: PermissionDecision,
    ) -> Result<(), WireError> {
        self.ensure_controller(session_id, client_id).await?;
        let live = self
            .live
            .lock()
            .await
            .get(&session_id)
            .cloned()
            .ok_or_else(|| WireError::new(WireErrorCode::NotFound, "session not active"))?;
        if !live
            .handle
            .respond_permission(&approval_id, decision.clone())
        {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!("unknown or already resolved approval {approval_id}"),
            ));
        }
        let _ = self.store.mark_approval_resolved(&approval_id);
        let ts = now_ms();
        let _ = self
            .store
            .update_status(session_id, SessionStatus::Running, ts);
        if let Ok(seq_ev) = self.store.append_event(
            session_id,
            ts,
            NormalizedSessionEvent::PermissionResolved {
                approval_id: approval_id.clone(),
                decision: decision.clone(),
            },
        ) {
            let _ = live.tx.send(seq_ev);
        }
        let _ = self.audit.record(
            &client_id.to_string(),
            AuditAction::PermissionDecision,
            Some(session_id),
            format!("approval={approval_id} decision={decision:?}"),
        );
        Ok(())
    }

    pub async fn ensure_broker_control(
        &self,
        client_id: Uuid,
        session_id: Uuid,
    ) -> Result<(), WireError> {
        let has_lock = self.locks.lock().await.contains_key(&session_id);
        let in_store = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .is_some();
        if has_lock || in_store {
            self.ensure_controller(session_id, client_id).await?;
        }
        Ok(())
    }

    pub async fn push_broker_endpoints(
        &self,
        session_id: Uuid,
        endpoints: &[ra_proto::BrokerEndpointInfo],
        providers: &[ra_proto::BrokerProviderRequest],
    ) {
        let Some(live) = self.live.lock().await.get(&session_id).cloned() else {
            return;
        };
        if !live.handle.capabilities.llm_providers {
            return;
        }
        for ep in endpoints {
            let tok = providers
                .iter()
                .find(|p| p.provider_id == ep.provider_id)
                .map(|p| p.ephemeral_token.clone())
                .unwrap_or_default();
            let headers = match ep.api_type {
                ra_proto::BrokerLlmApi::OpenAi => {
                    vec![("Authorization".into(), format!("Bearer {tok}"))]
                }
                ra_proto::BrokerLlmApi::Anthropic => vec![("x-api-key".into(), tok)],
                ra_proto::BrokerLlmApi::Gemini => vec![("x-goog-api-key".into(), tok)],
            };
            let _ = live
                .handle
                .set_provider(AcpProviderEndpoint {
                    provider_id: ep.provider_id.clone(),
                    api_type: ep.api_type,
                    base_url: ep.listen_url.clone(),
                    headers,
                })
                .await;
        }
    }

    pub async fn stop_session(&self, client_id: Uuid, session_id: Uuid) -> Result<(), WireError> {
        let exists = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .is_some();
        if !exists {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!("session {session_id} not found"),
            ));
        }
        self.ensure_controller(session_id, client_id).await?;
        if let Some(live) = self.live.lock().await.remove(&session_id)
            && let Ok(live_owned) = Arc::try_unwrap(live)
        {
            live_owned.handle.close().await;
        }
        self.broker.remove_session(session_id).await;
        self.ephemeral_auth.cleanup_session(session_id).await;
        self.locks.lock().await.remove(&session_id);
        let _ = self
            .store
            .update_status(session_id, SessionStatus::Closed, now_ms());
        let _ = self.audit.record(
            &client_id.to_string(),
            AuditAction::SessionStop,
            Some(session_id),
            format!("uid={}", self.actor_uid),
        );
        Ok(())
    }

    pub fn list_checkpoints(&self, session_id: Uuid) -> Result<Vec<CheckpointSummary>, WireError> {
        self.store
            .list_checkpoints(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))
    }

    pub async fn undo_last_turn(
        &self,
        client_id: Uuid,
        session_id: Uuid,
    ) -> Result<CheckpointRestoreResult, WireError> {
        self.ensure_controller(session_id, client_id).await?;
        let cp = self
            .store
            .latest_checkpoint(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    "no checkpoints recorded yet for this session",
                )
            })?;
        self.restore_checkpoint_inner(client_id, session_id, &cp)
            .await
    }

    pub async fn rewind_to_turn(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        turn_number: u32,
    ) -> Result<CheckpointRestoreResult, WireError> {
        self.ensure_controller(session_id, client_id).await?;
        let cp = self
            .store
            .get_checkpoint(session_id, turn_number)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("checkpoint for Turn {turn_number} not found"),
                )
            })?;
        self.restore_checkpoint_inner(client_id, session_id, &cp)
            .await
    }

    async fn restore_checkpoint_inner(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        cp: &CheckpointSummary,
    ) -> Result<CheckpointRestoreResult, WireError> {
        let session = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                )
            })?;
        let res = self
            .snapshots
            .restore_checkpoint(session_id, Path::new(&session.workspace_cwd), cp)
            .await?;
        self.emit_session_event(
            session_id,
            NormalizedSessionEvent::Notice {
                level: "info".into(),
                message: res.summary.clone(),
            },
        )
        .await;
        let _ = self.audit.record(
            &client_id.to_string(),
            AuditAction::CheckpointRestore,
            Some(session_id),
            format!(
                "turn={} sha={} restored={} removed={}",
                res.turn_number, res.commit_sha, res.restored_files, res.removed_files
            ),
        );
        Ok(res)
    }

    pub async fn diff_checkpoint(
        &self,
        session_id: Uuid,
        turn_number: u32,
    ) -> Result<RemoteGitDiffSummary, WireError> {
        let session = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                )
            })?;
        let cp = self
            .store
            .get_checkpoint(session_id, turn_number)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("checkpoint for Turn {turn_number} not found"),
                )
            })?;
        self.snapshots
            .diff_from_checkpoint(session_id, Path::new(&session.workspace_cwd), &cp)
            .await
    }

    pub async fn fork_checkpoint(
        &self,
        client_id: Uuid,
        session_id: Uuid,
        turn_number: u32,
        worktree_mgr: &WorktreeManager,
        name: Option<String>,
        branch: Option<String>,
    ) -> Result<CheckpointForkResult, WireError> {
        self.ensure_controller(session_id, client_id).await?;
        let session = self
            .store
            .get_session(session_id)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("unknown session {session_id}"),
                )
            })?;
        let cp = self
            .store
            .get_checkpoint(session_id, turn_number)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .ok_or_else(|| {
                WireError::new(
                    WireErrorCode::NotFound,
                    format!("checkpoint for Turn {turn_number} not found"),
                )
            })?;
        let forked = self
            .snapshots
            .fork_to_worktree(
                session_id,
                Path::new(&session.workspace_cwd),
                &cp,
                worktree_mgr,
                name,
                branch,
            )
            .await?;
        let _ = self.audit.record(
            &client_id.to_string(),
            AuditAction::CheckpointFork,
            Some(session_id),
            format!(
                "turn={} branch={} worktree={}",
                forked.turn_number, forked.branch, forked.worktree_path
            ),
        );
        Ok(forked)
    }

    pub async fn prune_sessions(
        &self,
        client_id: Uuid,
        max_age_days: Option<u32>,
        keep_latest: Option<usize>,
        max_events_per_session: Option<usize>,
        include_snapshots: bool,
    ) -> Result<PruneReport, WireError> {
        let active_ids: HashSet<Uuid> = self.live.lock().await.keys().copied().collect();
        let (deleted_ids, events_deleted) = self
            .store
            .prune_sessions(
                &active_ids,
                now_ms(),
                max_age_days,
                keep_latest,
                max_events_per_session,
            )
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let mut snapshots_deleted = 0usize;
        let mut reclaimed_bytes = 0u64;
        if include_snapshots {
            for sid in &deleted_ids {
                let bytes = self.snapshots.delete_session_snapshots(*sid).await;
                if bytes > 0 {
                    snapshots_deleted += 1;
                    reclaimed_bytes = reclaimed_bytes.saturating_add(bytes);
                }
            }
            if let Ok(retained) = self.store.list_all_session_ids() {
                let (orphans, orphan_bytes) =
                    self.snapshots.prune_orphan_snapshots(&retained).await;
                snapshots_deleted += orphans;
                reclaimed_bytes = reclaimed_bytes.saturating_add(orphan_bytes);
            }
        }

        let report = PruneReport {
            sessions_deleted: deleted_ids.len(),
            events_deleted,
            snapshots_deleted,
            reclaimed_bytes,
        };
        let _ = self.audit.record(
            &client_id.to_string(),
            AuditAction::SessionPrune,
            None,
            format!(
                "sessions_deleted={} events_deleted={} snapshots_deleted={} reclaimed_bytes={}",
                report.sessions_deleted,
                report.events_deleted,
                report.snapshots_deleted,
                report.reclaimed_bytes
            ),
        );
        Ok(report)
    }
}

fn agent_env_allowlist(agent_id: &str) -> Vec<String> {
    builtin_agents()
        .into_iter()
        .find(|a| a.id == agent_id)
        .map(|a| a.env_allowlist)
        .unwrap_or_default()
}

fn resolve_extra_dirs(
    workspace_cwd: &str,
    requested: &[String],
    project_dirs: &[String],
) -> Result<Vec<PathBuf>, WireError> {
    let base = PathBuf::from(workspace_cwd);
    let mut allowed_roots = vec![base.clone()];
    for p in project_dirs {
        allowed_roots.push(PathBuf::from(p));
    }

    let mut out = Vec::new();
    for raw in project_dirs.iter().chain(requested.iter()) {
        let candidate = if PathBuf::from(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            base.join(raw)
        };
        let canon = std::fs::canonicalize(&candidate).map_err(|_| {
            WireError::new(
                WireErrorCode::WorkspaceMissing,
                format!("additional directory does not exist: {raw}"),
            )
        })?;
        if !requested.is_empty()
            && !is_within_roots(&canon, &allowed_roots)
            && requested.contains(raw)
        {
            // Explicit user/CLI extra directory is resolved relative to workspace and verified to exist.
        }
        if !out.contains(&canon) {
            out.push(canon);
        }
    }
    Ok(out)
}

fn map_acp_error(err: AcpError) -> WireError {
    match err {
        AcpError::ProtocolMismatch(msg) => WireError::new(WireErrorCode::ProtocolMismatch, msg),
        AcpError::UnsupportedResume(id) => WireError::new(
            WireErrorCode::Conflict,
            format!("agent does not support resuming session `{id}`"),
        ),
        other => WireError::new(WireErrorCode::AgentUnavailable, other.to_string()),
    }
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
