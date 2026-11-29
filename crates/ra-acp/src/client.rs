use crate::capabilities::{summarize_v1_capabilities, summarize_v2_capabilities};
use crate::normalize::{
    normalize_v1_config_options, normalize_v1_permission_request, normalize_v1_session_update,
    normalize_v2_config_options, normalize_v2_permission_request, normalize_v2_session_update,
};
use agent_client_protocol::schema::{IndexMap, ProtocolVersion};
use agent_client_protocol::{ByteStreams, Client, v1, v2};
use ra_proto::{
    AcpProtocolPreference, AgentCapabilitiesSummary, BrokerLlmApi, NormalizedSessionEvent,
    PermissionDecision, PermissionMode, SessionConfigOptionSummary,
};
use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::process::Stdio;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use thiserror::Error;
use tokio::io::AsyncReadExt;
use tokio::process::{Child, Command};
use tokio::sync::{mpsc, oneshot};
use tokio_util::compat::{TokioAsyncReadCompatExt, TokioAsyncWriteCompatExt};
use tracing::{debug, warn};
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum AcpError {
    #[error("failed spawning agent `{command}`: {source}")]
    Spawn {
        command: String,
        source: std::io::Error,
    },
    #[error("ACP protocol error: {0}")]
    Protocol(#[from] agent_client_protocol::Error),
    #[error("ACP protocol version mismatch: {0}")]
    ProtocolMismatch(String),
    #[error("agent does not support resuming session `{0}`")]
    UnsupportedResume(String),
    #[error("agent disconnected before responding")]
    ChannelClosed,
}

/// Model B provider endpoint configured via ACP `providers/set` or subprocess env.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpProviderEndpoint {
    pub provider_id: String,
    pub api_type: BrokerLlmApi,
    pub base_url: String,
    pub headers: Vec<(String, String)>,
}

/// Staged remote attachment passed to an ACP prompt turn.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AcpPromptAttachment {
    pub remote_path: String,
    pub mime_type: String,
    pub filename: String,
    pub image_base64: Option<String>,
}

/// Stdio MCP server injected into ACP `session/new` / `session/load` (e.g. `--teleport` bridge).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct McpStdioServerSpec {
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// Output snapshot returned by `RemoteWorkspaceBackend::terminal_output`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTerminalOutput {
    pub output: String,
    pub truncated: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}

/// Exit status returned by `RemoteWorkspaceBackend::wait_for_terminal_exit`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteTerminalExit {
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}

/// Client-side execution backend for `--teleport` mode, forwarding ACP `fs/*` and `terminal/*`
/// requests from a local agent process over `Mux v3` to `remote-agentsd`.
pub trait RemoteWorkspaceBackend: Send + Sync {
    fn read_text_file(
        &self,
        path: String,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>>;

    fn write_text_file(
        &self,
        path: String,
        content: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;

    fn create_terminal(
        &self,
        cwd: Option<String>,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>>;

    fn terminal_output(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalOutput, String>> + Send + '_>>;

    fn wait_for_terminal_exit(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalExit, String>> + Send + '_>>;

    fn kill_terminal(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;

    fn release_terminal(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>>;
}

#[derive(Clone)]
pub struct AcpLaunchSpec {
    pub agent_id: String,
    pub command: String,
    pub args: Vec<String>,
    pub cwd: PathBuf,
    pub additional_directories: Vec<PathBuf>,
    pub env: Vec<(String, String)>,
    pub permission_mode: PermissionMode,
    pub protocol_preference: AcpProtocolPreference,
    pub resume_upstream_session_id: Option<String>,
    pub broker_providers: Vec<AcpProviderEndpoint>,
    pub native_codex: bool,
    pub remote_backend: Option<Arc<dyn RemoteWorkspaceBackend>>,
    pub mcp_servers: Vec<McpStdioServerSpec>,
}

impl std::fmt::Debug for AcpLaunchSpec {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AcpLaunchSpec")
            .field("agent_id", &self.agent_id)
            .field("command", &self.command)
            .field("args", &self.args)
            .field("cwd", &self.cwd)
            .field("additional_directories", &self.additional_directories)
            .field("permission_mode", &self.permission_mode)
            .field("protocol_preference", &self.protocol_preference)
            .field(
                "resume_upstream_session_id",
                &self.resume_upstream_session_id,
            )
            .field("native_codex", &self.native_codex)
            .field("has_remote_backend", &self.remote_backend.is_some())
            .field("mcp_servers", &self.mcp_servers)
            .finish()
    }
}

pub(crate) enum ControlCommand {
    Prompt {
        text: String,
        attachments: Vec<AcpPromptAttachment>,
        reply: oneshot::Sender<Result<String, String>>,
    },
    SetProvider {
        endpoint: AcpProviderEndpoint,
        reply: oneshot::Sender<Result<(), String>>,
    },
    SetConfigOption {
        config_id: String,
        value: String,
        reply: oneshot::Sender<Result<Vec<SessionConfigOptionSummary>, String>>,
    },
    SetMode {
        mode_id: String,
        reply: oneshot::Sender<Result<Vec<SessionConfigOptionSummary>, String>>,
    },
    Cancel,
    Close,
}

pub(crate) type PendingApprovalsMap =
    Arc<Mutex<HashMap<String, oneshot::Sender<PermissionDecision>>>>;

/// Live handle to a supervised ACP agent subprocess running on the host.
pub struct AcpAgentHandle {
    pub upstream_session_id: String,
    pub capabilities: AgentCapabilitiesSummary,
    pub initial_config_options: Vec<SessionConfigOptionSummary>,
    pub initial_mode_id: Option<String>,
    pub(crate) cmd_tx: mpsc::UnboundedSender<ControlCommand>,
    pub(crate) pending_approvals: PendingApprovalsMap,
    pub(crate) pgid: Option<i32>,
}

impl AcpAgentHandle {
    /// Spawn the ACP agent subprocess, negotiate v2/v1 per preference, start/resume session, and stream events.
    pub async fn spawn_and_start(
        spec: AcpLaunchSpec,
        event_tx: mpsc::UnboundedSender<NormalizedSessionEvent>,
    ) -> Result<Self, AcpError> {
        if spec.native_codex {
            #[cfg(feature = "native-codex")]
            return crate::codex_native::spawn_codex_native(spec, event_tx).await;
            #[cfg(not(feature = "native-codex"))]
            return Err(AcpError::ProtocolMismatch(
                "ra-acp built without `native-codex` feature".into(),
            ));
        }

        match spec.protocol_preference {
            AcpProtocolPreference::V1 => spawn_with_v1(spec, event_tx).await,
            AcpProtocolPreference::V2 => spawn_with_v2(spec, event_tx).await,
            AcpProtocolPreference::Auto => {
                match spawn_with_v2(spec.clone(), event_tx.clone()).await {
                    Ok(handle) => Ok(handle),
                    Err(AcpError::ProtocolMismatch(reason)) => {
                        debug!(%reason, "agent requires ACP v1; falling back from v2 probe");
                        spawn_with_v1(spec, event_tx).await
                    }
                    Err(err) => Err(err),
                }
            }
        }
    }

    /// Submit a plain text prompt turn and return its ACP `stop_reason` once completed.
    pub async fn send_prompt(&self, text: String) -> Result<String, AcpError> {
        self.send_prompt_with_attachments(text, Vec::new()).await
    }

    /// Submit a prompt turn with staged attachments (`image` / `resource_link`) and return `stop_reason`.
    pub async fn send_prompt_with_attachments(
        &self,
        text: String,
        attachments: Vec<AcpPromptAttachment>,
    ) -> Result<String, AcpError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ControlCommand::Prompt {
                text,
                attachments,
                reply: tx,
            })
            .map_err(|_| AcpError::ChannelClosed)?;
        match rx.await {
            Ok(Ok(stop_reason)) => Ok(stop_reason),
            Ok(Err(msg)) => Err(AcpError::Protocol(
                agent_client_protocol::Error::internal_error().data(msg),
            )),
            Err(_) => Err(AcpError::ChannelClosed),
        }
    }

    /// Configure an LLM provider endpoint dynamically via ACP `providers/set`.
    pub async fn set_provider(&self, endpoint: AcpProviderEndpoint) -> Result<(), AcpError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ControlCommand::SetProvider {
                endpoint,
                reply: tx,
            })
            .map_err(|_| AcpError::ChannelClosed)?;
        match rx.await {
            Ok(Ok(())) => Ok(()),
            Ok(Err(msg)) => Err(AcpError::Protocol(
                agent_client_protocol::Error::internal_error().data(msg),
            )),
            Err(_) => Err(AcpError::ChannelClosed),
        }
    }

    /// Set a session configuration option via ACP `session/set_config_option`.
    pub async fn set_config_option(
        &self,
        config_id: String,
        value: String,
    ) -> Result<Vec<SessionConfigOptionSummary>, AcpError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ControlCommand::SetConfigOption {
                config_id,
                value,
                reply: tx,
            })
            .map_err(|_| AcpError::ChannelClosed)?;
        match rx.await {
            Ok(Ok(options)) => Ok(options),
            Ok(Err(msg)) => Err(AcpError::Protocol(
                agent_client_protocol::Error::internal_error().data(msg),
            )),
            Err(_) => Err(AcpError::ChannelClosed),
        }
    }

    /// Set the session mode via ACP `session/set_mode` (v1) or `session/set_config_option("mode", ...)` (v2).
    pub async fn set_mode(
        &self,
        mode_id: String,
    ) -> Result<Vec<SessionConfigOptionSummary>, AcpError> {
        let (tx, rx) = oneshot::channel();
        self.cmd_tx
            .send(ControlCommand::SetMode { mode_id, reply: tx })
            .map_err(|_| AcpError::ChannelClosed)?;
        match rx.await {
            Ok(Ok(options)) => Ok(options),
            Ok(Err(msg)) => Err(AcpError::Protocol(
                agent_client_protocol::Error::internal_error().data(msg),
            )),
            Err(_) => Err(AcpError::ChannelClosed),
        }
    }

    /// Request cancellation of the currently active prompt turn.
    pub fn cancel(&self) {
        let _ = self.cmd_tx.send(ControlCommand::Cancel);
    }

    /// Resolve a pending `PermissionRequested` interaction.
    pub fn respond_permission(&self, approval_id: &str, decision: PermissionDecision) -> bool {
        let sender = self
            .pending_approvals
            .lock()
            .expect("approvals lock")
            .remove(approval_id);
        match sender {
            Some(tx) => tx.send(decision).is_ok(),
            None => false,
        }
    }

    /// Return the OS process group ID of the spawned agent subprocess, if known.
    #[must_use]
    pub fn pgid(&self) -> Option<i32> {
        self.pgid
    }

    /// Close stdin cleanly and escalate `SIGTERM` -> `SIGKILL` on the process group if needed.
    pub async fn close(self) {
        let _ = self.cmd_tx.send(ControlCommand::Close);
        #[cfg(unix)]
        if let Some(pgid) = self.pgid {
            tokio::time::sleep(std::time::Duration::from_millis(300)).await;
            debug!(pgid, "sending SIGTERM to ACP process group");
            if kill_process_group(pgid, rustix::process::Signal::TERM).is_ok() {
                tokio::time::sleep(std::time::Duration::from_millis(500)).await;
                let _ = kill_process_group(pgid, rustix::process::Signal::KILL);
            }
        }
    }
}

fn build_v1_prompt_blocks(
    text: String,
    attachments: Vec<AcpPromptAttachment>,
    supports_image: bool,
) -> Vec<v1::schema::ContentBlock> {
    let mut blocks = vec![v1::schema::ContentBlock::Text(
        v1::schema::TextContent::new(text),
    )];
    for att in attachments {
        let uri = format!("file://{}", att.remote_path);
        if supports_image
            && att.mime_type.starts_with("image/")
            && let Some(b64) = att.image_base64
        {
            blocks.push(v1::schema::ContentBlock::Image(
                v1::schema::ImageContent::new(b64, att.mime_type).uri(uri),
            ));
        } else {
            blocks.push(v1::schema::ContentBlock::ResourceLink(
                v1::schema::ResourceLink::new(att.filename, uri).mime_type(att.mime_type),
            ));
        }
    }
    blocks
}

fn build_v2_prompt_blocks(
    text: String,
    attachments: Vec<AcpPromptAttachment>,
    supports_image: bool,
) -> Vec<v2::schema::ContentBlock> {
    let mut blocks = vec![v2::schema::ContentBlock::Text(
        v2::schema::TextContent::new(text),
    )];
    for att in attachments {
        let uri = format!("file://{}", att.remote_path);
        if supports_image
            && att.mime_type.starts_with("image/")
            && let Some(b64) = att.image_base64
        {
            blocks.push(v2::schema::ContentBlock::Image(
                v2::schema::ImageContent::new(b64, v2::schema::MediaType::new(att.mime_type))
                    .uri(uri),
            ));
        } else {
            blocks.push(v2::schema::ContentBlock::ResourceLink(
                v2::schema::ResourceLink::new(att.filename, uri)
                    .mime_type(v2::schema::MediaType::new(att.mime_type)),
            ));
        }
    }
    blocks
}

fn to_v1_llm_protocol(api: BrokerLlmApi) -> v1::schema::LlmProtocol {
    match api {
        BrokerLlmApi::OpenAi => v1::schema::LlmProtocol::OpenAi,
        BrokerLlmApi::Anthropic => v1::schema::LlmProtocol::Anthropic,
        BrokerLlmApi::Gemini => v1::schema::LlmProtocol::Other("gemini".into()),
    }
}

fn to_v2_llm_protocol(api: BrokerLlmApi) -> v2::schema::LlmProtocol {
    match api {
        BrokerLlmApi::OpenAi => v2::schema::LlmProtocol::OpenAi,
        BrokerLlmApi::Anthropic => v2::schema::LlmProtocol::Anthropic,
        BrokerLlmApi::Gemini => v2::schema::LlmProtocol::Other("gemini".into()),
    }
}

fn build_v1_set_provider(ep: &AcpProviderEndpoint) -> v1::schema::SetProviderRequest {
    let mut headers = IndexMap::new();
    for (k, v) in &ep.headers {
        headers.insert(k.clone(), v.clone());
    }
    let req = v1::schema::SetProviderRequest::new(
        ep.provider_id.clone(),
        to_v1_llm_protocol(ep.api_type),
        ep.base_url.clone(),
    );
    if headers.is_empty() {
        req
    } else {
        req.headers(headers)
    }
}

fn build_v2_set_provider(ep: &AcpProviderEndpoint) -> v2::schema::SetProviderRequest {
    let mut headers = IndexMap::new();
    for (k, v) in &ep.headers {
        headers.insert(k.clone(), v.clone());
    }
    let req = v2::schema::SetProviderRequest::new(
        ep.provider_id.clone(),
        to_v2_llm_protocol(ep.api_type),
        ep.base_url.clone(),
    );
    if headers.is_empty() {
        req
    } else {
        req.headers(headers)
    }
}

async fn spawn_with_v1(
    spec: AcpLaunchSpec,
    event_tx: mpsc::UnboundedSender<NormalizedSessionEvent>,
) -> Result<AcpAgentHandle, AcpError> {
    let mut child = spawn_agent_process(&spec)?;
    let pgid = child.id().map(|pid| pid as i32);
    let (stdin, stdout, stderr_ring) = take_child_io(&mut child, &spec.command)?;

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ControlCommand>();
    let (init_tx, init_rx) = oneshot::channel::<
        Result<
            (
                String,
                AgentCapabilitiesSummary,
                Vec<SessionConfigOptionSummary>,
                Option<String>,
            ),
            AcpError,
        >,
    >();
    let pending_approvals: PendingApprovalsMap = Arc::new(Mutex::new(HashMap::new()));

    let approvals_for_req = Arc::clone(&pending_approvals);
    let events_for_notif = event_tx.clone();
    let events_for_req = event_tx.clone();
    let events_for_exit = event_tx;
    let cwd_clone = spec.cwd.clone();
    let extra_dirs = spec.additional_directories.clone();
    let resume_id = spec.resume_upstream_session_id.clone();
    let broker_providers = spec.broker_providers.clone();
    let permission_mode = spec.permission_mode;
    let remote_backend = spec.remote_backend.clone();
    let mcp_servers = spec.mcp_servers.clone();
    let initialized = Arc::new(AtomicBool::new(false));
    let init_flag = Arc::clone(&initialized);
    let (exited_tx, mut exited_rx) = tokio::sync::watch::channel(false);
    let (kill_tx, kill_rx) = oneshot::channel::<()>();
    spawn_child_exit_watcher(
        child,
        Arc::clone(&initialized),
        stderr_ring,
        events_for_exit,
        exited_tx,
        kill_rx,
    );

    let rb_read = remote_backend.clone();
    let rb_write = remote_backend.clone();
    let rb_term_create = remote_backend.clone();
    let rb_term_out = remote_backend.clone();
    let rb_term_wait = remote_backend.clone();
    let rb_term_kill = remote_backend.clone();
    let rb_term_rel = remote_backend.clone();
    let advertise_remote_caps = remote_backend.is_some();

    tokio::spawn(async move {
        let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let mut init_tx = Some(init_tx);

        let res = Client
            .v1()
            .name("remote-agentsd")
            .on_receive_notification(
                async move |notif: v1::schema::SessionNotification, _cx| {
                    if let Some(ev) = normalize_v1_session_update(&notif.update) {
                        let _ = events_for_notif.send(ev);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: v1::schema::ReadTextFileRequest, responder, _cx| {
                    let Some(backend) = rb_read.as_ref() else {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found());
                    };
                    match backend
                        .read_text_file(req.path.display().to_string(), req.line, req.limit)
                        .await
                    {
                        Ok(content) => {
                            responder.respond(v1::schema::ReadTextFileResponse::new(content))
                        }
                        Err(err) => responder.respond_with_internal_error(err),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: v1::schema::WriteTextFileRequest, responder, _cx| {
                    let Some(backend) = rb_write.as_ref() else {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found());
                    };
                    match backend
                        .write_text_file(req.path.display().to_string(), req.content)
                        .await
                    {
                        Ok(()) => responder.respond(v1::schema::WriteTextFileResponse::new()),
                        Err(err) => responder.respond_with_internal_error(err),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: v1::schema::CreateTerminalRequest, responder, _cx| {
                    let Some(backend) = rb_term_create.as_ref() else {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found());
                    };
                    let cwd = req.cwd.map(|p| p.display().to_string());
                    let env: Vec<(String, String)> =
                        req.env.into_iter().map(|e| (e.name, e.value)).collect();
                    match backend
                        .create_terminal(cwd, req.command, req.args, env)
                        .await
                    {
                        Ok(tid) => responder.respond(v1::schema::CreateTerminalResponse::new(tid)),
                        Err(err) => responder.respond_with_internal_error(err),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: v1::schema::TerminalOutputRequest, responder, _cx| {
                    let Some(backend) = rb_term_out.as_ref() else {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found());
                    };
                    match backend.terminal_output(req.terminal_id.0.to_string()).await {
                        Ok(out) => {
                            let mut resp =
                                v1::schema::TerminalOutputResponse::new(out.output, out.truncated);
                            if out.exit_code.is_some() || out.signal.is_some() {
                                let status = v1::schema::TerminalExitStatus::new()
                                    .exit_code(out.exit_code.and_then(|c| u32::try_from(c).ok()))
                                    .signal(out.signal);
                                resp = resp.exit_status(status);
                            }
                            responder.respond(resp)
                        }
                        Err(err) => responder.respond_with_internal_error(err),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: v1::schema::WaitForTerminalExitRequest, responder, _cx| {
                    let Some(backend) = rb_term_wait.as_ref() else {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found());
                    };
                    match backend
                        .wait_for_terminal_exit(req.terminal_id.0.to_string())
                        .await
                    {
                        Ok(exit) => {
                            let status = v1::schema::TerminalExitStatus::new()
                                .exit_code(exit.exit_code.and_then(|c| u32::try_from(c).ok()))
                                .signal(exit.signal);
                            responder.respond(v1::schema::WaitForTerminalExitResponse::new(status))
                        }
                        Err(err) => responder.respond_with_internal_error(err),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: v1::schema::KillTerminalRequest, responder, _cx| {
                    let Some(backend) = rb_term_kill.as_ref() else {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found());
                    };
                    match backend.kill_terminal(req.terminal_id.0.to_string()).await {
                        Ok(()) => responder.respond(v1::schema::KillTerminalResponse::new()),
                        Err(err) => responder.respond_with_internal_error(err),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: v1::schema::ReleaseTerminalRequest, responder, _cx| {
                    let Some(backend) = rb_term_rel.as_ref() else {
                        return responder
                            .respond_with_error(agent_client_protocol::Error::method_not_found());
                    };
                    match backend
                        .release_terminal(req.terminal_id.0.to_string())
                        .await
                    {
                        Ok(()) => responder.respond(v1::schema::ReleaseTerminalResponse::new()),
                        Err(err) => responder.respond_with_internal_error(err),
                    }
                },
                agent_client_protocol::on_receive_request!(),
            )
            .on_receive_request(
                async move |req: v1::schema::RequestPermissionRequest, responder, _cx| {
                    if permission_mode == PermissionMode::Bypass {
                        let allow_id = [
                            v1::schema::PermissionOptionKind::AllowOnce,
                            v1::schema::PermissionOptionKind::AllowAlways,
                        ]
                        .iter()
                        .find_map(|k| {
                            req.options
                                .iter()
                                .find(|o| o.kind == *k)
                                .map(|o| o.option_id.clone())
                        });
                        return match allow_id {
                            Some(id) => {
                                responder.respond(v1::schema::RequestPermissionResponse::new(
                                    v1::schema::RequestPermissionOutcome::Selected(
                                        v1::schema::SelectedPermissionOutcome::new(id),
                                    ),
                                ))
                            }
                            None => responder.respond(v1::schema::RequestPermissionResponse::new(
                                v1::schema::RequestPermissionOutcome::Cancelled,
                            )),
                        };
                    }

                    let approval_id = format!("apr_{}", Uuid::new_v4().simple());
                    let (tx, rx) = oneshot::channel();
                    approvals_for_req
                        .lock()
                        .expect("approvals lock")
                        .insert(approval_id.clone(), tx);

                    let ev = normalize_v1_permission_request(approval_id, &req);
                    let _ = events_for_req.send(ev);

                    let outcome = match rx.await {
                        Ok(PermissionDecision::Selected(option_id)) => {
                            v1::schema::RequestPermissionOutcome::Selected(
                                v1::schema::SelectedPermissionOutcome::new(option_id),
                            )
                        }
                        Ok(PermissionDecision::Cancelled) | Err(_) => {
                            v1::schema::RequestPermissionOutcome::Cancelled
                        }
                    };
                    responder.respond(v1::schema::RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(streams, async |cx| {
                let mut client_caps = v1::schema::ClientCapabilities::new();
                if advertise_remote_caps {
                    client_caps = client_caps
                        .fs(v1::schema::FileSystemCapabilities::new()
                            .read_text_file(true)
                            .write_text_file(true))
                        .terminal(true);
                }
                let init_req = v1::schema::InitializeRequest::new(ProtocolVersion::V1)
                    .client_capabilities(client_caps)
                    .client_info(
                        v1::schema::Implementation::new(
                            "remote-agentsd",
                            env!("CARGO_PKG_VERSION"),
                        )
                        .title("remote-agents daemon"),
                    );
                let init_resp = cx.send_request(init_req).block_task().await?;
                let summary = summarize_v1_capabilities(&init_resp);

                let v1_mcps: Vec<v1::schema::McpServer> = mcp_servers
                    .iter()
                    .map(|m| {
                        let env_vars: Vec<v1::schema::EnvVariable> = m
                            .env
                            .iter()
                            .map(|(k, v)| v1::schema::EnvVariable::new(k.clone(), v.clone()))
                            .collect();
                        v1::schema::McpServer::Stdio(
                            v1::schema::McpServerStdio::new(m.name.clone(), m.command.clone())
                                .args(m.args.clone())
                                .env(env_vars),
                        )
                    })
                    .collect();

                let (session_id, initial_config_options, initial_mode_id) =
                    if let Some(target_sid) = &resume_id {
                        if !summary.load_session {
                            if let Some(tx) = init_tx.take() {
                                let _ =
                                    tx.send(Err(AcpError::UnsupportedResume(target_sid.clone())));
                            }
                            return Ok(());
                        }
                        let mut req = v1::schema::LoadSessionRequest::new(
                            target_sid.clone(),
                            cwd_clone.clone(),
                        )
                        .additional_directories(extra_dirs.clone());
                        if !v1_mcps.is_empty() {
                            req = req.mcp_servers(v1_mcps);
                        }
                        let load_resp = cx.send_request(req).block_task().await?;
                        let opts = normalize_v1_config_options(
                            load_resp.config_options.as_deref().unwrap_or(&[]),
                            load_resp.modes.as_ref(),
                        );
                        let mode_id = load_resp
                            .modes
                            .as_ref()
                            .map(|m| m.current_mode_id.0.to_string());
                        (
                            v1::schema::SessionId::new(target_sid.clone()),
                            opts,
                            mode_id,
                        )
                    } else {
                        let mut req = v1::schema::NewSessionRequest::new(cwd_clone.clone())
                            .additional_directories(extra_dirs.clone());
                        if !v1_mcps.is_empty() {
                            req = req.mcp_servers(v1_mcps);
                        }
                        let new_resp = cx.send_request(req).block_task().await?;
                        let opts = normalize_v1_config_options(
                            new_resp.config_options.as_deref().unwrap_or(&[]),
                            new_resp.modes.as_ref(),
                        );
                        let mode_id = new_resp
                            .modes
                            .as_ref()
                            .map(|m| m.current_mode_id.0.to_string());
                        (new_resp.session_id, opts, mode_id)
                    };
                let sid_str = session_id.0.to_string();

                if summary.llm_providers {
                    for ep in &broker_providers {
                        let _ = cx
                            .send_request(build_v1_set_provider(ep))
                            .block_task()
                            .await?;
                    }
                }

                let supports_image = summary.image_prompt;
                if let Some(tx) = init_tx.take() {
                    init_flag.store(true, Ordering::Release);
                    let _ = tx.send(Ok((
                        sid_str,
                        summary,
                        initial_config_options,
                        initial_mode_id,
                    )));
                }

                loop {
                    if *exited_rx.borrow() {
                        break;
                    }
                    let cmd = tokio::select! {
                        _ = exited_rx.changed() => break,
                        maybe = cmd_rx.recv() => match maybe {
                            Some(c) => c,
                            None => break,
                        }
                    };
                    match cmd {
                        ControlCommand::Prompt {
                            text,
                            attachments,
                            reply,
                        } => {
                            let blocks = build_v1_prompt_blocks(text, attachments, supports_image);
                            let prompt_req =
                                v1::schema::PromptRequest::new(session_id.clone(), blocks);
                            let sent = cx.send_request(prompt_req);
                            tokio::spawn(async move {
                                match sent.block_task().await {
                                    Ok(resp) => {
                                        let _ = reply.send(Ok(format!("{:?}", resp.stop_reason)));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::SetProvider { endpoint, reply } => {
                            let sent = cx.send_request(build_v1_set_provider(&endpoint));
                            tokio::spawn(async move {
                                match sent.block_task().await {
                                    Ok(_) => {
                                        let _ = reply.send(Ok(()));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::SetConfigOption {
                            config_id,
                            value,
                            reply,
                        } => {
                            let req = v1::schema::SetSessionConfigOptionRequest::new(
                                session_id.clone(),
                                config_id,
                                v1::schema::SessionConfigOptionValue::value_id(value),
                            );
                            let sent = cx.send_request(req);
                            tokio::spawn(async move {
                                match sent.block_task().await {
                                    Ok(resp) => {
                                        let opts =
                                            normalize_v1_config_options(&resp.config_options, None);
                                        let _ = reply.send(Ok(opts));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::SetMode { mode_id, reply } => {
                            let req =
                                v1::schema::SetSessionModeRequest::new(session_id.clone(), mode_id);
                            let sent = cx.send_request(req);
                            tokio::spawn(async move {
                                match sent.block_task().await {
                                    Ok(_) => {
                                        let _ = reply.send(Ok(Vec::new()));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::Cancel => {
                            let _ = cx.send_notification(v1::schema::CancelNotification::new(
                                v1::schema::SessionId::new(session_id.0.clone()),
                            ));
                        }
                        ControlCommand::Close => {
                            break;
                        }
                    }
                }

                Ok(())
            })
            .await;

        if let Err(err) = res {
            if let Some(tx) = init_tx.take() {
                let _ = tx.send(Err(AcpError::Protocol(err)));
            } else {
                warn!("ACP v1 connection ended with error");
            }
        }

        let _ = kill_tx.send(());
    });

    let (upstream_session_id, capabilities, initial_config_options, initial_mode_id) =
        init_rx.await.map_err(|_| AcpError::ChannelClosed)??;

    Ok(AcpAgentHandle {
        upstream_session_id,
        capabilities,
        initial_config_options,
        initial_mode_id,
        cmd_tx,
        pending_approvals,
        pgid,
    })
}

async fn spawn_with_v2(
    spec: AcpLaunchSpec,
    event_tx: mpsc::UnboundedSender<NormalizedSessionEvent>,
) -> Result<AcpAgentHandle, AcpError> {
    let mut child = spawn_agent_process(&spec)?;
    let pgid = child.id().map(|pid| pid as i32);
    let (stdin, stdout, stderr_ring) = take_child_io(&mut child, &spec.command)?;

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ControlCommand>();
    let (init_tx, init_rx) = oneshot::channel::<
        Result<
            (
                String,
                AgentCapabilitiesSummary,
                Vec<SessionConfigOptionSummary>,
                Option<String>,
            ),
            AcpError,
        >,
    >();
    let pending_approvals: PendingApprovalsMap = Arc::new(Mutex::new(HashMap::new()));
    let idle_waiter: Arc<Mutex<Option<oneshot::Sender<String>>>> = Arc::new(Mutex::new(None));

    let approvals_for_req = Arc::clone(&pending_approvals);
    let idle_for_notif = Arc::clone(&idle_waiter);
    let events_for_notif = event_tx.clone();
    let events_for_req = event_tx.clone();
    let events_for_exit = event_tx;
    let cwd_clone = spec.cwd.clone();
    let extra_dirs = spec.additional_directories.clone();
    let resume_id = spec.resume_upstream_session_id.clone();
    let broker_providers = spec.broker_providers.clone();
    let permission_mode = spec.permission_mode;
    let mcp_servers = spec.mcp_servers.clone();
    let initialized = Arc::new(AtomicBool::new(false));
    let init_flag = Arc::clone(&initialized);
    let (exited_tx, mut exited_rx) = tokio::sync::watch::channel(false);
    let (kill_tx, kill_rx) = oneshot::channel::<()>();
    spawn_child_exit_watcher(
        child,
        Arc::clone(&initialized),
        stderr_ring,
        events_for_exit,
        exited_tx,
        kill_rx,
    );

    tokio::spawn(async move {
        let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
        let mut init_tx = Some(init_tx);

        let res = Client
            .v2()
            .name("remote-agentsd")
            .on_receive_notification(
                async move |notif: v2::schema::UpdateSessionNotification, _cx| {
                    if let v2::schema::SessionUpdate::StateUpdate(v2::schema::StateUpdate::Idle(
                        idle,
                    )) = &notif.update
                        && let Some(tx) = idle_for_notif.lock().expect("idle waiter").take()
                    {
                        let reason = idle
                            .stop_reason
                            .as_ref()
                            .map(|r| format!("{r:?}"))
                            .unwrap_or_else(|| "EndTurn".to_string());
                        let _ = tx.send(reason);
                    }
                    if let Some(ev) = normalize_v2_session_update(&notif.update) {
                        let _ = events_for_notif.send(ev);
                    }
                    Ok(())
                },
                agent_client_protocol::on_receive_notification!(),
            )
            .on_receive_request(
                async move |req: v2::schema::RequestPermissionRequest, responder, _cx| {
                    if permission_mode == PermissionMode::Bypass {
                        let allow_id = [
                            v2::schema::PermissionOptionKind::AllowOnce,
                            v2::schema::PermissionOptionKind::AllowAlways,
                        ]
                        .iter()
                        .find_map(|k| {
                            req.options
                                .iter()
                                .find(|o| o.kind == *k)
                                .map(|o| o.option_id.clone())
                        });
                        return match allow_id {
                            Some(id) => {
                                responder.respond(v2::schema::RequestPermissionResponse::new(
                                    v2::schema::RequestPermissionOutcome::Selected(
                                        v2::schema::SelectedPermissionOutcome::new(id),
                                    ),
                                ))
                            }
                            None => responder.respond(v2::schema::RequestPermissionResponse::new(
                                v2::schema::CancelledPermissionOutcome::new().into(),
                            )),
                        };
                    }

                    let approval_id = format!("apr_{}", Uuid::new_v4().simple());
                    let (tx, rx) = oneshot::channel();
                    approvals_for_req
                        .lock()
                        .expect("approvals lock")
                        .insert(approval_id.clone(), tx);

                    let ev = normalize_v2_permission_request(approval_id, &req);
                    let _ = events_for_req.send(ev);

                    let outcome = match rx.await {
                        Ok(PermissionDecision::Selected(option_id)) => {
                            v2::schema::RequestPermissionOutcome::Selected(
                                v2::schema::SelectedPermissionOutcome::new(option_id),
                            )
                        }
                        Ok(PermissionDecision::Cancelled) | Err(_) => {
                            v2::schema::CancelledPermissionOutcome::new().into()
                        }
                    };
                    responder.respond(v2::schema::RequestPermissionResponse::new(outcome))
                },
                agent_client_protocol::on_receive_request!(),
            )
            .connect_with(streams, async |cx| {
                let init_req = v2::schema::InitializeRequest::new(
                    ProtocolVersion::V2,
                    v2::schema::Implementation::new("remote-agentsd", env!("CARGO_PKG_VERSION"))
                        .title("remote-agents daemon"),
                )
                .capabilities(v2::schema::ClientCapabilities::new());

                let init_resp = match cx.send_initialize(init_req).block_task().await? {
                    v2::InitializeOutcome::Initialized(resp) => resp,
                    v2::InitializeOutcome::LowerVersion(lower) => {
                        if let Some(tx) = init_tx.take() {
                            let _ = tx.send(Err(AcpError::ProtocolMismatch(format!(
                                "agent negotiated protocol v{}",
                                lower.selected().as_u16()
                            ))));
                        }
                        return Ok(());
                    }
                    _ => {
                        if let Some(tx) = init_tx.take() {
                            let _ = tx.send(Err(AcpError::ProtocolMismatch(
                                "unsupported ACP v2 initialize outcome".into(),
                            )));
                        }
                        return Ok(());
                    }
                };

                if init_resp.capabilities.session.is_none() {
                    if let Some(tx) = init_tx.take() {
                        let _ = tx.send(Err(AcpError::ProtocolMismatch(
                            "agent omitted v2 session capability".into(),
                        )));
                    }
                    return Ok(());
                }

                let summary = summarize_v2_capabilities(&init_resp);
                let (active_session, initial_config_options) = if let Some(target_sid) = &resume_id
                {
                    let req = v2::schema::ResumeSessionRequest::new(
                        target_sid.clone(),
                        cwd_clone.clone(),
                    )
                    .additional_directories(
                        extra_dirs
                            .iter()
                            .cloned()
                            .map(Into::into)
                            .collect::<Vec<v2::schema::AbsolutePath>>(),
                    );
                    let setup = cx
                        .resume_session_from(req)
                        .start_session()
                        .block_task()
                        .await?;
                    let opts = normalize_v2_config_options(&setup.response.config_options);
                    (setup.session, opts)
                } else {
                    let mut req = v2::schema::NewSessionRequest::new(cwd_clone.clone())
                        .additional_directories(
                            extra_dirs
                                .iter()
                                .cloned()
                                .map(Into::into)
                                .collect::<Vec<v2::schema::AbsolutePath>>(),
                        );
                    if !mcp_servers.is_empty() {
                        let v2_mcps: Vec<v2::schema::McpServer> = mcp_servers
                            .iter()
                            .map(|m| {
                                let env_vars: Vec<v2::schema::EnvVariable> = m
                                    .env
                                    .iter()
                                    .map(|(k, v)| {
                                        v2::schema::EnvVariable::new(k.clone(), v.clone())
                                    })
                                    .collect();
                                v2::schema::McpServer::Stdio(
                                    v2::schema::McpServerStdio::new(
                                        m.name.clone(),
                                        m.command.clone(),
                                    )
                                    .args(m.args.clone())
                                    .env(env_vars),
                                )
                            })
                            .collect();
                        req = req.mcp_servers(v2_mcps);
                    }
                    let setup = cx
                        .build_session_from(req)
                        .start_session()
                        .block_task()
                        .await?;
                    let opts = normalize_v2_config_options(&setup.response.config_options);
                    (setup.session, opts)
                };
                let initial_mode_id = initial_config_options
                    .iter()
                    .find(|o| o.category.as_deref() == Some("mode") || o.config_id == "mode")
                    .map(|o| o.current_value.clone());
                let sid_str = active_session.session_id().0.to_string();

                if summary.llm_providers {
                    for ep in &broker_providers {
                        let _ = cx
                            .send_request(build_v2_set_provider(ep))
                            .block_task()
                            .await?;
                    }
                }

                let supports_image = summary.image_prompt;
                if let Some(tx) = init_tx.take() {
                    init_flag.store(true, Ordering::Release);
                    let _ = tx.send(Ok((
                        sid_str,
                        summary,
                        initial_config_options,
                        initial_mode_id,
                    )));
                }

                loop {
                    if *exited_rx.borrow() {
                        break;
                    }
                    let cmd = tokio::select! {
                        _ = exited_rx.changed() => break,
                        maybe = cmd_rx.recv() => match maybe {
                            Some(c) => c,
                            None => break,
                        }
                    };
                    match cmd {
                        ControlCommand::Prompt {
                            text,
                            attachments,
                            reply,
                        } => {
                            let (done_tx, done_rx) = oneshot::channel();
                            *idle_waiter.lock().expect("idle waiter") = Some(done_tx);
                            let idle_waiter_ref = Arc::clone(&idle_waiter);
                            let req = if attachments.is_empty() {
                                active_session.send_prompt(&text)
                            } else {
                                let blocks =
                                    build_v2_prompt_blocks(text, attachments, supports_image);
                                active_session.send_prompt_blocks(blocks)
                            };
                            tokio::spawn(async move {
                                match req.block_task().await {
                                    Ok(_) => {
                                        let reason =
                                            done_rx.await.unwrap_or_else(|_| "EndTurn".to_string());
                                        let _ = reply.send(Ok(reason));
                                    }
                                    Err(err) => {
                                        *idle_waiter_ref.lock().expect("idle waiter") = None;
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::SetProvider { endpoint, reply } => {
                            let sent = cx.send_request(build_v2_set_provider(&endpoint));
                            tokio::spawn(async move {
                                match sent.block_task().await {
                                    Ok(_) => {
                                        let _ = reply.send(Ok(()));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::SetConfigOption {
                            config_id,
                            value,
                            reply,
                        } => {
                            let val = v2::schema::SessionConfigOptionValue::Id {
                                value: v2::schema::SessionConfigValueId::new(value),
                            };
                            let sent = active_session.set_config_option(config_id, val);
                            tokio::spawn(async move {
                                match sent.block_task().await {
                                    Ok(resp) => {
                                        let opts =
                                            normalize_v2_config_options(&resp.config_options);
                                        let _ = reply.send(Ok(opts));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::SetMode { mode_id, reply } => {
                            let val = v2::schema::SessionConfigOptionValue::Id {
                                value: v2::schema::SessionConfigValueId::new(mode_id),
                            };
                            let sent = active_session.set_config_option("mode", val);
                            tokio::spawn(async move {
                                match sent.block_task().await {
                                    Ok(resp) => {
                                        let opts =
                                            normalize_v2_config_options(&resp.config_options);
                                        let _ = reply.send(Ok(opts));
                                    }
                                    Err(err) => {
                                        let _ = reply.send(Err(err.to_string()));
                                    }
                                }
                            });
                        }
                        ControlCommand::Cancel => {
                            let _ = active_session.cancel_active_work();
                        }
                        ControlCommand::Close => {
                            let _ = active_session.close().block_task().await;
                            break;
                        }
                    }
                }

                Ok(())
            })
            .await;

        if let Err(err) = res {
            if let Some(tx) = init_tx.take() {
                let msg = err.to_string();
                if msg.contains("-32022") || msg.contains("protocol") {
                    let _ = tx.send(Err(AcpError::ProtocolMismatch(msg)));
                } else {
                    let _ = tx.send(Err(AcpError::Protocol(err)));
                }
            } else {
                warn!("ACP v2 connection ended with error");
            }
        }

        let _ = kill_tx.send(());
    });

    match init_rx.await {
        Ok(Ok((upstream_session_id, capabilities, initial_config_options, initial_mode_id))) => {
            Ok(AcpAgentHandle {
                upstream_session_id,
                capabilities,
                initial_config_options,
                initial_mode_id,
                cmd_tx,
                pending_approvals,
                pgid,
            })
        }
        Ok(Err(err)) => {
            #[cfg(unix)]
            if let Some(pgid) = pgid {
                let _ = kill_process_group(pgid, rustix::process::Signal::KILL);
            }
            Err(err)
        }
        Err(_) => {
            #[cfg(unix)]
            if let Some(pgid) = pgid {
                let _ = kill_process_group(pgid, rustix::process::Signal::KILL);
            }
            Err(AcpError::ChannelClosed)
        }
    }
}

/// Probe an agent's ACP `initialize` capabilities without creating a session.
pub async fn probe_agent_capabilities(
    command: &str,
    args: &[String],
    env: &[(String, String)],
    preference: AcpProtocolPreference,
) -> Result<AgentCapabilitiesSummary, AcpError> {
    match preference {
        AcpProtocolPreference::V1 => probe_v1(command, args, env).await,
        AcpProtocolPreference::V2 => probe_v2(command, args, env).await,
        AcpProtocolPreference::Auto => match probe_v2(command, args, env).await {
            Ok(summary) => Ok(summary),
            Err(AcpError::ProtocolMismatch(_)) => probe_v1(command, args, env).await,
            Err(err) => Err(err),
        },
    }
}

async fn probe_v1(
    command: &str,
    args: &[String],
    env: &[(String, String)],
) -> Result<AgentCapabilitiesSummary, AcpError> {
    let spec = AcpLaunchSpec {
        agent_id: "probe".into(),
        command: command.to_string(),
        args: args.to_vec(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        additional_directories: Vec::new(),
        env: env.to_vec(),
        permission_mode: PermissionMode::Ask,
        protocol_preference: AcpProtocolPreference::V1,
        resume_upstream_session_id: None,
        broker_providers: Vec::new(),
        native_codex: false,
        remote_backend: None,
        mcp_servers: Vec::new(),
    };
    let mut child = spawn_agent_process(&spec)?;
    let stdin = child.stdin.take().ok_or(AcpError::ChannelClosed)?;
    let stdout = child.stdout.take().ok_or(AcpError::ChannelClosed)?;

    let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        Client
            .v1()
            .name("remote-agents-probe")
            .connect_with(streams, async |cx| {
                let resp = cx
                    .send_request(
                        v1::schema::InitializeRequest::new(ProtocolVersion::V1)
                            .client_capabilities(v1::schema::ClientCapabilities::new())
                            .client_info(v1::schema::Implementation::new(
                                "remote-agentsd",
                                env!("CARGO_PKG_VERSION"),
                            )),
                    )
                    .block_task()
                    .await?;
                Ok(summarize_v1_capabilities(&resp))
            }),
    )
    .await;

    let _ = child.kill().await;
    match out {
        Ok(Ok(summary)) => Ok(summary),
        Ok(Err(e)) => Err(AcpError::Protocol(e)),
        Err(_) => Err(AcpError::ChannelClosed),
    }
}

async fn probe_v2(
    command: &str,
    args: &[String],
    env: &[(String, String)],
) -> Result<AgentCapabilitiesSummary, AcpError> {
    let spec = AcpLaunchSpec {
        agent_id: "probe".into(),
        command: command.to_string(),
        args: args.to_vec(),
        cwd: std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")),
        additional_directories: Vec::new(),
        env: env.to_vec(),
        permission_mode: PermissionMode::Ask,
        protocol_preference: AcpProtocolPreference::V2,
        resume_upstream_session_id: None,
        broker_providers: Vec::new(),
        native_codex: false,
        remote_backend: None,
        mcp_servers: Vec::new(),
    };
    let mut child = spawn_agent_process(&spec)?;
    let stdin = child.stdin.take().ok_or(AcpError::ChannelClosed)?;
    let stdout = child.stdout.take().ok_or(AcpError::ChannelClosed)?;

    let streams = ByteStreams::new(stdin.compat_write(), stdout.compat());
    let out = tokio::time::timeout(
        std::time::Duration::from_secs(10),
        Client
            .v2()
            .name("remote-agents-probe")
            .connect_with(streams, async |cx| {
                let req = v2::schema::InitializeRequest::new(
                    ProtocolVersion::V2,
                    v2::schema::Implementation::new("remote-agentsd", env!("CARGO_PKG_VERSION")),
                )
                .capabilities(v2::schema::ClientCapabilities::new());
                match cx.send_initialize(req).block_task().await? {
                    v2::InitializeOutcome::Initialized(resp) => {
                        if resp.capabilities.session.is_none() {
                            return Ok(Err(AcpError::ProtocolMismatch(
                                "agent omitted v2 session capability".into(),
                            )));
                        }
                        Ok(Ok(summarize_v2_capabilities(&resp)))
                    }
                    v2::InitializeOutcome::LowerVersion(lower) => {
                        Ok(Err(AcpError::ProtocolMismatch(format!(
                            "agent negotiated protocol v{}",
                            lower.selected().as_u16()
                        ))))
                    }
                    _ => Ok(Err(AcpError::ProtocolMismatch(
                        "unsupported ACP v2 initialize outcome".into(),
                    ))),
                }
            }),
    )
    .await;

    let _ = child.kill().await;
    match out {
        Ok(Ok(inner)) => inner,
        Ok(Err(e)) => {
            let msg = e.to_string();
            if msg.contains("-32022") || msg.contains("protocol") {
                Err(AcpError::ProtocolMismatch(msg))
            } else {
                Err(AcpError::Protocol(e))
            }
        }
        Err(_) => Err(AcpError::ChannelClosed),
    }
}

pub(crate) type ChildIo = (
    tokio::process::ChildStdin,
    tokio::process::ChildStdout,
    Arc<Mutex<VecDeque<u8>>>,
);

pub(crate) fn take_child_io(child: &mut Child, command: &str) -> Result<ChildIo, AcpError> {
    let stdin = child.stdin.take().ok_or_else(|| AcpError::Spawn {
        command: command.to_string(),
        source: std::io::Error::other("missing stdin"),
    })?;
    let stdout = child.stdout.take().ok_or_else(|| AcpError::Spawn {
        command: command.to_string(),
        source: std::io::Error::other("missing stdout"),
    })?;
    let stderr_ring = Arc::new(Mutex::new(VecDeque::<u8>::with_capacity(65536)));
    if let Some(mut err_reader) = child.stderr.take() {
        let ring = Arc::clone(&stderr_ring);
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err_reader.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                let mut guard = ring.lock().expect("stderr ring lock");
                for &b in &buf[..n] {
                    if guard.len() >= 65536 {
                        guard.pop_front();
                    }
                    guard.push_back(b);
                }
            }
        });
    }
    Ok((stdin, stdout, stderr_ring))
}

pub(crate) fn spawn_child_exit_watcher(
    mut child: Child,
    initialized: Arc<AtomicBool>,
    stderr_ring: Arc<Mutex<VecDeque<u8>>>,
    events_for_exit: mpsc::UnboundedSender<NormalizedSessionEvent>,
    exited_tx: tokio::sync::watch::Sender<bool>,
    mut kill_rx: oneshot::Receiver<()>,
) {
    tokio::spawn(async move {
        tokio::select! {
            status = child.wait() => {
                if initialized.load(Ordering::Acquire) {
                    let exit_code = status.ok().and_then(|s| s.code());
                    let tail_bytes: Vec<u8> = stderr_ring.lock().expect("ring").iter().copied().collect();
                    let stderr_tail = String::from_utf8_lossy(&tail_bytes).trim().to_string();
                    let _ = events_for_exit.send(NormalizedSessionEvent::AgentExited {
                        exit_code,
                        stderr_tail,
                    });
                }
            }
            _ = &mut kill_rx => {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
        }
        let _ = exited_tx.send(true);
    });
}

#[cfg(feature = "native-codex")]
pub(crate) async fn emit_exit_event(
    mut child: Child,
    stderr_ring: Arc<Mutex<VecDeque<u8>>>,
    events_for_exit: mpsc::UnboundedSender<NormalizedSessionEvent>,
) {
    let status = child.wait().await.ok().and_then(|s| s.code());
    let tail_bytes: Vec<u8> = stderr_ring.lock().expect("ring").iter().copied().collect();
    let stderr_tail = String::from_utf8_lossy(&tail_bytes).trim().to_string();
    let _ = events_for_exit.send(NormalizedSessionEvent::AgentExited {
        exit_code: status,
        stderr_tail,
    });
}

pub(crate) fn spawn_agent_process(spec: &AcpLaunchSpec) -> Result<Child, AcpError> {
    let mut cmd = Command::new(&spec.command);
    cmd.args(&spec.args);
    cmd.current_dir(&spec.cwd);
    cmd.stdin(Stdio::piped());
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    for (k, v) in &spec.env {
        cmd.env(k, v);
    }

    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            rustix::process::setsid().map_err(std::io::Error::other)?;
            Ok(())
        });
    }

    cmd.spawn().map_err(|source| AcpError::Spawn {
        command: spec.command.clone(),
        source,
    })
}

#[cfg(unix)]
pub(crate) fn kill_process_group(
    pgid: i32,
    sig: rustix::process::Signal,
) -> Result<(), rustix::io::Errno> {
    if let Some(pid) = rustix::process::Pid::from_raw(pgid) {
        rustix::process::kill_process_group(pid, sig)?;
    }
    Ok(())
}
