use crate::client::DaemonClient;
use crate::orchestrator::connect_host_daemon;
use crate::ui::{prompt_permission_decision, render_event};
use anyhow::Context;
use ra_acp::{
    AcpAgentHandle, AcpLaunchSpec, McpStdioServerSpec, RemoteTerminalExit, RemoteTerminalOutput,
    RemoteWorkspaceBackend,
};
use ra_config::{AgentCatalogEntry, AppConfig};
use ra_proto::{
    AcpProtocolPreference, DaemonRequest, DaemonResponse, NormalizedSessionEvent, PermissionMode,
    SequencedEvent, SshBackendKind, WorktreeSpec,
};
use serde_json::{Value, json};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::mpsc;
use uuid::Uuid;

/// `RemoteWorkspaceBackend` forwarding local ACP `fs/*` and `terminal/*` callbacks
/// over a single `Mux v3` tunnel to `remote-agentsd`.
pub struct DaemonRemoteWorkspaceBackend {
    client: Arc<DaemonClient>,
    remote_workspace: String,
    local_shadow_root: Option<PathBuf>,
    additional_directories: Vec<String>,
    allow_outside: bool,
}

impl DaemonRemoteWorkspaceBackend {
    #[must_use]
    pub fn new(
        client: Arc<DaemonClient>,
        remote_workspace: String,
        local_shadow_root: Option<PathBuf>,
        additional_directories: Vec<String>,
        allow_outside: bool,
    ) -> Self {
        Self {
            client,
            remote_workspace,
            local_shadow_root,
            additional_directories,
            allow_outside,
        }
    }

    /// Translate local shadow-stub paths (if an agent prefixes paths with its local `cwd`)
    /// cleanly back into remote workspace paths.
    #[must_use]
    pub fn map_path_to_remote(&self, raw_path: &str) -> String {
        if let Some(shadow) = &self.local_shadow_root {
            let p = Path::new(raw_path);
            if let Ok(rel) = p.strip_prefix(shadow) {
                let rel_str = rel.to_string_lossy();
                if rel_str.is_empty() {
                    return self.remote_workspace.clone();
                }
                return format!(
                    "{}/{}",
                    self.remote_workspace.trim_end_matches('/'),
                    rel_str
                );
            }
        }
        raw_path.to_string()
    }
}

impl RemoteWorkspaceBackend for DaemonRemoteWorkspaceBackend {
    fn read_text_file(
        &self,
        path: String,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        let remote_path = self.map_path_to_remote(&path);
        Box::pin(async move {
            let resp = self
                .client
                .request(DaemonRequest::RemoteFsRead {
                    workspace: self.remote_workspace.clone(),
                    path: remote_path,
                    offset: None,
                    limit: None,
                    additional_directories: self.additional_directories.clone(),
                    allow_outside: self.allow_outside,
                })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::RemoteFsContent { bytes, .. } = resp else {
                return Err("unexpected RemoteFsRead response".into());
            };
            let full = String::from_utf8_lossy(&bytes).into_owned();
            Ok(slice_lines(&full, line, limit))
        })
    }

    fn write_text_file(
        &self,
        path: String,
        content: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        let remote_path = self.map_path_to_remote(&path);
        Box::pin(async move {
            let _ = self
                .client
                .request(DaemonRequest::RemoteFsWrite {
                    workspace: self.remote_workspace.clone(),
                    path: remote_path,
                    bytes: content.into_bytes(),
                    create_dirs: true,
                    additional_directories: self.additional_directories.clone(),
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    fn create_terminal(
        &self,
        cwd: Option<String>,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        let effective_cwd = cwd
            .map(|c| self.map_path_to_remote(&c))
            .unwrap_or_else(|| self.remote_workspace.clone());
        Box::pin(async move {
            let resp = self
                .client
                .request(DaemonRequest::RemotePtySpawn {
                    cwd: effective_cwd,
                    command,
                    args,
                    env,
                    cols: 120,
                    rows: 40,
                })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::RemotePtySpawned { pty_id } = resp else {
                return Err("unexpected RemotePtySpawn response".into());
            };
            Ok(pty_id.to_string())
        })
    }

    fn terminal_output(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalOutput, String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id)
                .map_err(|e| format!("invalid terminal_id `{terminal_id}`: {e}"))?;
            let resp = self
                .client
                .request(DaemonRequest::RemotePtyOutput { pty_id })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::RemotePtyOutputResult {
                output,
                truncated,
                exit_code,
                signal,
            } = resp
            else {
                return Err("unexpected RemotePtyOutput response".into());
            };
            Ok(RemoteTerminalOutput {
                output,
                truncated,
                exit_code,
                signal,
            })
        })
    }

    fn wait_for_terminal_exit(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalExit, String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id)
                .map_err(|e| format!("invalid terminal_id `{terminal_id}`: {e}"))?;
            let resp = self
                .client
                .request(DaemonRequest::RemotePtyWait {
                    pty_id,
                    timeout_ms: None,
                })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::RemotePtyExit { exit_code, signal } = resp else {
                return Err("unexpected RemotePtyWait response".into());
            };
            Ok(RemoteTerminalExit { exit_code, signal })
        })
    }

    fn kill_terminal(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id)
                .map_err(|e| format!("invalid terminal_id `{terminal_id}`: {e}"))?;
            let _ = self
                .client
                .request(DaemonRequest::RemotePtyKill { pty_id })
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }

    fn release_terminal(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id)
                .map_err(|e| format!("invalid terminal_id `{terminal_id}`: {e}"))?;
            let _ = self
                .client
                .request(DaemonRequest::RemotePtyRelease { pty_id })
                .await
                .map_err(|e| e.to_string())?;
            Ok(())
        })
    }
}

/// Apply ACP 1-based `line` and `limit` slicing to UTF-8 file text.
#[must_use]
pub fn slice_lines(text: &str, line: Option<u32>, limit: Option<u32>) -> String {
    if line.is_none() && limit.is_none() {
        return text.to_string();
    }
    let start_idx = line.unwrap_or(1).saturating_sub(1) as usize;
    let lines: Vec<&str> = text.lines().collect();
    if start_idx >= lines.len() {
        return String::new();
    }
    let end_idx = limit
        .map(|l| start_idx.saturating_add(l as usize).min(lines.len()))
        .unwrap_or(lines.len());
    lines[start_idx..end_idx].join("\n")
}

/// Parameters for launching a `--teleport` session (local agent binary + remote FS/PTY over Mux v3).
pub struct TeleportRunParams {
    pub agent: AgentCatalogEntry,
    pub host_alias: String,
    pub workspace: String,
    pub additional_dirs: Vec<String>,
    pub permission_mode: PermissionMode,
    pub protocol_preference: AcpProtocolPreference,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub one_shot_prompt: Option<String>,
    pub attach_files: Vec<PathBuf>,
    pub batch: bool,
    pub json_mode: bool,
    pub use_tui: bool,
    pub inline_mode: bool,
    pub ssh_backend: SshBackendKind,
    pub config_path: Option<PathBuf>,
}

/// Run a `--teleport` session: spawns the agent locally on the main computer (reusing local binary,
/// local login, and local internet) while routing all file I/O and shell commands over `Mux v3`
/// to `remote-agentsd` on the SSH host.
pub async fn run_teleport_session(
    cfg: &AppConfig,
    params: TeleportRunParams,
) -> anyhow::Result<()> {
    let (client, bridge) =
        connect_host_daemon(cfg, &params.host_alias, params.batch, params.ssh_backend).await?;
    let client = Arc::new(client);

    let DaemonResponse::Workspace(ws) = client
        .request(DaemonRequest::WorkspaceInspect {
            path: params.workspace.clone(),
        })
        .await?
    else {
        anyhow::bail!("unexpected WorkspaceInspect response");
    };
    if !ws.exists || !ws.is_dir {
        anyhow::bail!("workspace `{}` does not exist on host", ws.canonical_path);
    }

    let (effective_cwd, active_branch) = if let Some(wt_name) = params.worktree.clone() {
        let DaemonResponse::WorktreeReady {
            worktree_path,
            branch,
            ..
        } = client
            .request(DaemonRequest::WorktreeCreate {
                repo_path: ws.canonical_path.clone(),
                spec: WorktreeSpec {
                    name: Some(wt_name),
                    branch: params.branch.clone(),
                    create_branch: true,
                },
            })
            .await?
        else {
            anyhow::bail!("unexpected WorktreeReady response");
        };
        if !params.json_mode && !params.use_tui {
            println!("[teleport/worktree] ready: {worktree_path} (branch: {branch})");
        }
        (worktree_path, Some(branch))
    } else {
        (ws.canonical_path.clone(), ws.git_branch.clone())
    };

    // Create an isolated empty shadow workspace locally so agents that require `cwd` to exist
    // locally never fail or accidentally read local workstation files.
    let shadow_dir = tempfile::Builder::new()
        .prefix("ra-teleport-")
        .tempdir()
        .context("failed creating local teleport shadow workspace")?;
    let shadow_path = shadow_dir.path().to_path_buf();

    let backend = Arc::new(DaemonRemoteWorkspaceBackend::new(
        Arc::clone(&client),
        effective_cwd.clone(),
        Some(shadow_path.clone()),
        params.additional_dirs.clone(),
        ws.allow_read_outside_workspace,
    ));

    // Attach built-in stdio MCP bridge so agents that prefer MCP tools also execute remotely.
    let mut mcp_servers = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut mcp_args = Vec::new();
        if let Some(cfg_path) = &params.config_path {
            mcp_args.push("--config".to_string());
            mcp_args.push(cfg_path.display().to_string());
        }
        if params.batch {
            mcp_args.push("--batch".to_string());
        }
        mcp_args.push("internal-mcp-bridge".to_string());
        mcp_args.push("--host".to_string());
        mcp_args.push(params.host_alias.clone());
        mcp_args.push("--workspace".to_string());
        mcp_args.push(effective_cwd.clone());
        mcp_servers.push(McpStdioServerSpec {
            name: "remote-workspace".to_string(),
            command: exe,
            args: mcp_args,
            env: Vec::new(),
        });
    }

    // Prefer ACP v1 in teleport mode because ACP v1 natively defines client fs/* & terminal/*.
    let proto_pref = match params.protocol_preference {
        AcpProtocolPreference::Auto => AcpProtocolPreference::V1,
        explicit => explicit,
    };

    let spec = AcpLaunchSpec {
        agent_id: params.agent.id.clone(),
        command: params.agent.command.clone(),
        args: params.agent.args.clone(),
        cwd: shadow_path,
        additional_directories: Vec::new(),
        env: std::env::vars().collect(),
        permission_mode: params.permission_mode,
        protocol_preference: proto_pref,
        resume_upstream_session_id: None,
        broker_providers: Vec::new(),
        native_codex: false,
        remote_backend: Some(backend),
        mcp_servers,
    };

    if !params.json_mode && !params.use_tui {
        println!(
            "[teleport] local agent `{}` -> remote host `{}` ({}) [zero remote install, zero remote login]",
            params.agent.id, params.host_alias, effective_cwd
        );
    }

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<NormalizedSessionEvent>();
    let handle = AcpAgentHandle::spawn_and_start(spec, ev_tx)
        .await
        .with_context(|| {
            format!(
                "failed starting local agent `{}` in --teleport mode",
                params.agent.command
            )
        })?;
    let handle = Arc::new(handle);
    let teleport_sid = Uuid::now_v7();

    if params.use_tui && !params.json_mode {
        let mut telemetry = ra_tui::remote_header::RemoteTelemetry::new(
            teleport_sid,
            params.agent.id.clone(),
            params.host_alias.clone(),
            effective_cwd.clone(),
        );
        telemetry.git_branch = active_branch;
        telemetry.git_dirty = ws.git_dirty;
        telemetry.worktree_name = params.worktree;
        telemetry.execution_badge = Some("Teleport".to_string());
        telemetry.execution_detail =
            Some("Teleport (local agent -> remote host, zero remote install/login)".to_string());

        let (transport, initial_events) =
            crate::tui::local_agent_transport::LocalAcpTuiTransport::new_teleport(
                cfg.clone(),
                teleport_sid,
                params.agent.id.clone(),
                Arc::clone(&handle),
                ev_rx,
                shadow_dir,
                client,
                Some(bridge),
                params.host_alias,
                effective_cwd,
            )?;

        let config = ra_tui::bridge::RemoteTuiConfig {
            telemetry,
            initial_events,
            initial_prompt: params.one_shot_prompt,
            initial_attachments: params
                .attach_files
                .into_iter()
                .map(|p| p.display().to_string())
                .collect(),
            animations_enabled: true,
            inline_mode: params.inline_mode,
            auto_forward_ports: cfg.defaults.auto_forward_ports,
        };

        let tui_result = ra_tui::bridge::run_remote_tui(config, transport).await;
        handle.cancel();
        if let Ok(owned) = Arc::try_unwrap(handle) {
            owned.close().await;
        }
        return tui_result;
    }

    let _bridge = bridge;
    let handle_ev = Arc::downgrade(&handle);
    let json_mode = params.json_mode;
    let ev_task = tokio::spawn(async move {
        let mut seq = 0_u64;
        while let Some(ev) = ev_rx.recv().await {
            seq += 1;
            let wrapped = SequencedEvent {
                session_id: teleport_sid,
                seq,
                timestamp_ms: 0,
                event: ev.clone(),
            };
            render_event(&wrapped, json_mode);
            if let NormalizedSessionEvent::PermissionRequested {
                approval_id,
                options,
                ..
            } = ev
            {
                let decision = prompt_permission_decision(&options);
                if let Some(h) = handle_ev.upgrade() {
                    let _ = h.respond_permission(&approval_id, decision);
                }
            }
        }
    });

    let mut one_shot_stop: Option<String> = None;
    if let Some(prompt_text) = params.one_shot_prompt {
        let stop_reason = handle.send_prompt(prompt_text).await?;
        one_shot_stop = Some(stop_reason);
    } else {
        println!(
            "[teleport] interactive mode ready (type prompts, `/quit` to exit; closing laptop pauses teleported turns)"
        );
        let mut stdin = BufReader::new(tokio::io::stdin()).lines();
        while let Ok(Some(line)) = stdin.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "/quit" || trimmed == "/exit" || trimmed == "/detach" {
                break;
            }
            if trimmed == "/cancel" {
                handle.cancel();
                continue;
            }
            match handle.send_prompt(trimmed.to_string()).await {
                Ok(reason) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    if !params.json_mode {
                        println!("\n[teleport] turn completed ({reason})");
                    }
                }
                Err(err) => eprintln!("[teleport] prompt error: {err}"),
            }
        }
    }

    if let Ok(owned) = Arc::try_unwrap(handle) {
        owned.close().await;
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ev_task).await;
    if let Some(stop_reason) = one_shot_stop
        && !params.json_mode
    {
        println!("\n[teleport] turn completed ({stop_reason})");
    }
    Ok(())
}

/// Lightweight built-in stdio JSON-RPC 2.0 MCP server (`remote-agents internal-mcp-bridge`)
/// forwarding file & shell tool calls over one persistent `Mux v3` bridge to `remote-agentsd`.
pub async fn run_internal_mcp_bridge(
    cfg: &AppConfig,
    host_alias: &str,
    workspace: &str,
    batch: bool,
    ssh_backend: SshBackendKind,
) -> anyhow::Result<()> {
    let (client, _bridge) = connect_host_daemon(cfg, host_alias, batch, ssh_backend).await?;
    let client = Arc::new(client);

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();

    while let Ok(Some(line)) = stdin.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
        let Some(id) = msg.get("id").cloned() else {
            // Notification (e.g. `notifications/initialized`) requires no response.
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let reply = handle_mcp_request(&client, workspace, method, &params).await;
        let payload = match reply {
            Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
            Err(message) => json!({
                "jsonrpc": "2.0",
                "id": id,
                "error": { "code": -32000, "message": message }
            }),
        };
        let encoded = format!("{payload}\n");
        if stdout.write_all(encoded.as_bytes()).await.is_err() || stdout.flush().await.is_err() {
            break;
        }
    }
    Ok(())
}

async fn handle_mcp_request(
    client: &DaemonClient,
    workspace: &str,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "remote-agents-mcp-bridge",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "tools/list" => Ok(json!({
            "tools": [
                {
                    "name": "remote_read_file",
                    "description": "Read a file inside the remote SSH workspace over Mux v3.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "offset": { "type": "integer" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["path"]
                    }
                },
                {
                    "name": "remote_write_file",
                    "description": "Write a file atomically inside the remote SSH workspace over Mux v3.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "content": { "type": "string" },
                            "create_dirs": { "type": "boolean" }
                        },
                        "required": ["path", "content"]
                    }
                },
                {
                    "name": "remote_list_dir",
                    "description": "List files and directories inside the remote SSH workspace.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "path": { "type": "string" },
                            "max_entries": { "type": "integer" }
                        }
                    }
                },
                {
                    "name": "remote_search_files",
                    "description": "Fuzzy-search file paths inside the remote SSH workspace.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "remote_exec",
                    "description": "Run a shell command inside the remote SSH workspace via remote PTY.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "command": { "type": "string" },
                            "args": { "type": "array", "items": { "type": "string" } },
                            "cwd": { "type": "string" },
                            "timeout_ms": { "type": "integer" }
                        },
                        "required": ["command"]
                    }
                }
            ]
        })),
        "tools/call" => {
            let name = params.get("name").and_then(Value::as_str).unwrap_or("");
            let args = params.get("arguments").cloned().unwrap_or(json!({}));
            let text = dispatch_mcp_tool(client, workspace, name, &args).await?;
            Ok(json!({
                "content": [{ "type": "text", "text": text }]
            }))
        }
        other => Err(format!("unsupported MCP method `{other}`")),
    }
}

async fn dispatch_mcp_tool(
    client: &DaemonClient,
    workspace: &str,
    tool_name: &str,
    args: &Value,
) -> Result<String, String> {
    match tool_name {
        "remote_read_file" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or("missing `path`")?
                .to_string();
            let offset = args.get("offset").and_then(Value::as_u64);
            let limit = args.get("limit").and_then(Value::as_u64);
            let resp = client
                .request(DaemonRequest::RemoteFsRead {
                    workspace: workspace.to_string(),
                    path,
                    offset,
                    limit,
                    additional_directories: Vec::new(),
                    allow_outside: false,
                })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::RemoteFsContent { bytes, .. } = resp else {
                return Err("unexpected RemoteFsRead response".into());
            };
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        }
        "remote_write_file" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or("missing `path`")?
                .to_string();
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or("missing `content`")?;
            let create_dirs = args
                .get("create_dirs")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let _ = client
                .request(DaemonRequest::RemoteFsWrite {
                    workspace: workspace.to_string(),
                    path: path.clone(),
                    bytes: content.as_bytes().to_vec(),
                    create_dirs,
                    additional_directories: Vec::new(),
                })
                .await
                .map_err(|e| e.to_string())?;
            Ok(format!("wrote {} bytes to {path}", content.len()))
        }
        "remote_list_dir" => {
            let path = args
                .get("path")
                .and_then(Value::as_str)
                .unwrap_or(".")
                .to_string();
            let max_entries = args
                .get("max_entries")
                .and_then(Value::as_u64)
                .unwrap_or(200) as usize;
            let resp = client
                .request(DaemonRequest::RemoteFsList {
                    workspace: workspace.to_string(),
                    path,
                    max_entries,
                })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::RemoteFsEntries { entries } = resp else {
                return Err("unexpected RemoteFsList response".into());
            };
            Ok(entries.join("\n"))
        }
        "remote_search_files" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or("missing `query`")?
                .to_string();
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            let resp = client
                .request(DaemonRequest::RemoteFsSearch {
                    workspace: workspace.to_string(),
                    query,
                    limit,
                })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::WorkspaceFileSearchResult { matches } = resp else {
                return Err("unexpected RemoteFsSearch response".into());
            };
            let lines: Vec<String> = matches.into_iter().map(|m| m.path).collect();
            Ok(lines.join("\n"))
        }
        "remote_exec" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or("missing `command`")?
                .to_string();
            let cmd_args: Vec<String> = args
                .get("args")
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let cwd = args
                .get("cwd")
                .and_then(Value::as_str)
                .unwrap_or(workspace)
                .to_string();
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .or(Some(60_000));
            let DaemonResponse::RemotePtySpawned { pty_id } = client
                .request(DaemonRequest::RemotePtySpawn {
                    cwd,
                    command,
                    args: cmd_args,
                    env: Vec::new(),
                    cols: 120,
                    rows: 40,
                })
                .await
                .map_err(|e| e.to_string())?
            else {
                return Err("unexpected RemotePtySpawn response".into());
            };
            let _ = client
                .request(DaemonRequest::RemotePtyWait { pty_id, timeout_ms })
                .await
                .map_err(|e| e.to_string())?;
            let DaemonResponse::RemotePtyOutputResult {
                output,
                exit_code,
                signal,
                ..
            } = client
                .request(DaemonRequest::RemotePtyOutput { pty_id })
                .await
                .map_err(|e| e.to_string())?
            else {
                return Err("unexpected RemotePtyOutput response".into());
            };
            let _ = client
                .request(DaemonRequest::RemotePtyRelease { pty_id })
                .await;
            Ok(format!(
                "exit_code={exit_code:?} signal={signal:?}\n{output}"
            ))
        }
        other => Err(format!("unknown remote tool `{other}`")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slices_one_based_lines_cleanly() {
        let src = "a\nb\nc\nd\ne";
        assert_eq!(slice_lines(src, None, None), src);
        assert_eq!(slice_lines(src, Some(2), Some(2)), "b\nc");
        assert_eq!(slice_lines(src, Some(4), None), "d\ne");
        assert_eq!(slice_lines(src, Some(99), Some(5)), "");
    }
}
