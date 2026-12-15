use crate::client::DaemonClient;
use crate::orchestrator::connect_host_daemon;
use crate::ui::render_event;
use anyhow::Context;
use base64::Engine as _;
use ra_acp::{
    AcpAgentHandle, AcpLaunchSpec, AcpPromptAttachment, AcpTeleportOptions, McpStdioServerSpec,
    RemoteTerminalExit, RemoteTerminalOutput, RemoteWorkspaceBackend, TeleportToolPolicy,
};
use ra_config::{AgentCatalogEntry, AppConfig, TeleportShadowConfigKind, TeleportSupportLevel};
use ra_proto::{
    AcpProtocolPreference, DaemonRequest, DaemonResponse, NormalizedSessionEvent,
    PermissionDecision, PermissionMode, PermissionOptionKindLite, PermissionOptionSummary,
    SshBackendKind, WorktreeSpec,
};
use serde_json::{Value, json};
use std::future::Future;
use std::io::Write as _;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, Notify, mpsc, oneshot};
use uuid::Uuid;

/// Environment variable passing the per-session random bearer token to `internal-mcp-bridge --ipc`.
pub const MCP_BRIDGE_TOKEN_ENV: &str = "RA_MCP_BRIDGE_TOKEN";

/// Supported MCP protocol versions (newest first).
const SUPPORTED_MCP_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Canonical path translator between a local shadow directory (raw + canonicalized) and a remote
/// POSIX workspace path. Shared by ACP `fs/*`/`terminal/*` and the `remote-workspace` MCP server.
#[derive(Debug, Clone)]
pub struct TeleportPathMapper {
    remote_workspace: String,
    shadow_roots: Vec<PathBuf>,
}

impl TeleportPathMapper {
    #[must_use]
    pub fn new(remote_workspace: String, shadow_roots: Vec<PathBuf>) -> Self {
        let mut deduped = Vec::new();
        for root in shadow_roots {
            if let Ok(canon) = std::fs::canonicalize(&root)
                && !deduped.contains(&canon)
            {
                deduped.push(canon);
            }
            if !deduped.contains(&root) {
                deduped.push(root);
            }
        }
        Self {
            remote_workspace,
            shadow_roots: deduped,
        }
    }

    #[must_use]
    pub fn remote_workspace(&self) -> &str {
        &self.remote_workspace
    }

    #[must_use]
    pub fn shadow_roots(&self) -> &[PathBuf] {
        &self.shadow_roots
    }

    /// Translate local shadow-stub paths (raw or canonicalized, including macOS `/private/var`)
    /// and Windows separators cleanly back into remote workspace paths.
    #[must_use]
    pub fn map_path_to_remote(&self, raw_path: &str) -> String {
        let trimmed = raw_path.trim();
        if trimmed.is_empty() || trimmed == "." {
            return self.remote_workspace.clone();
        }
        let remote_is_posix = self.remote_workspace.starts_with('/');

        for shadow in &self.shadow_roots {
            let p = Path::new(trimmed);
            if let Ok(rel) = p.strip_prefix(shadow) {
                let rel_posix = path_to_posix(rel, remote_is_posix);
                if rel_posix.is_empty() || rel_posix == "." {
                    return self.remote_workspace.clone();
                }
                return format!(
                    "{}/{}",
                    self.remote_workspace.trim_end_matches('/'),
                    rel_posix.trim_start_matches('/')
                );
            }
            // Also check normalized slash form in case Windows client sent forward-slash shadow paths
            let shadow_norm = shadow.to_string_lossy().replace('\\', "/");
            let trimmed_norm = trimmed.replace('\\', "/");
            if trimmed_norm == shadow_norm {
                return self.remote_workspace.clone();
            }
            if let Some(rest) =
                trimmed_norm.strip_prefix(&format!("{}/", shadow_norm.trim_end_matches('/')))
            {
                if rest.is_empty() || rest == "." {
                    return self.remote_workspace.clone();
                }
                return format!(
                    "{}/{}",
                    self.remote_workspace.trim_end_matches('/'),
                    rest.trim_start_matches('/')
                );
            }
        }

        if remote_is_posix && !trimmed.starts_with('/') && !is_windows_drive_abs(trimmed) {
            return trimmed.replace('\\', "/");
        }
        trimmed.to_string()
    }

    /// Map a `cwd` parameter (optional, relative, or shadow-prefixed) to an absolute remote path.
    #[must_use]
    pub fn map_cwd_to_remote(&self, raw_cwd: Option<&str>) -> String {
        let Some(c) = raw_cwd.map(str::trim).filter(|s| !s.is_empty()) else {
            return self.remote_workspace.clone();
        };
        let mapped = self.map_path_to_remote(c);
        if mapped == "." || mapped.is_empty() {
            return self.remote_workspace.clone();
        }
        if mapped.starts_with('/') || mapped.starts_with('~') || is_windows_drive_abs(&mapped) {
            mapped
        } else {
            format!(
                "{}/{}",
                self.remote_workspace.trim_end_matches('/'),
                mapped.trim_start_matches("./").trim_start_matches('/')
            )
        }
    }
}

fn is_windows_drive_abs(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && (b[2] == b'\\' || b[2] == b'/')
}

fn path_to_posix(path: &Path, force_posix: bool) -> String {
    if !force_posix {
        return path.to_string_lossy().into_owned();
    }
    let mut parts = Vec::new();
    for comp in path.components() {
        match comp {
            Component::Normal(seg) => parts.push(seg.to_string_lossy().replace('\\', "/")),
            Component::ParentDir => parts.push("..".to_string()),
            Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
        }
    }
    parts.join("/")
}

/// Live telemetry shared between the parent teleport session, ACP backend, and local IPC MCP server.
#[derive(Default)]
pub struct TeleportBridgeTelemetry {
    pub mcp_initialized: AtomicBool,
    pub mcp_ready: Notify,
    pub mcp_calls: AtomicU64,
    pub acp_calls: AtomicU64,
}

impl TeleportBridgeTelemetry {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn mark_mcp_initialized(&self) {
        self.mcp_initialized.store(true, Ordering::Release);
        self.mcp_ready.notify_waiters();
    }

    #[must_use]
    pub fn is_mcp_initialized(&self) -> bool {
        self.mcp_initialized.load(Ordering::Acquire)
    }

    #[must_use]
    pub fn total_remote_calls(&self) -> u64 {
        self.mcp_calls.load(Ordering::Relaxed) + self.acp_calls.load(Ordering::Relaxed)
    }
}

/// Host-bound client env vars that must never be forwarded from a local laptop into a remote PTY.
fn is_blocked_remote_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH"
            | "HOME"
            | "USER"
            | "LOGNAME"
            | "SHELL"
            | "PWD"
            | "OLDPWD"
            | "INIT_CWD"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "XDG_RUNTIME_DIR"
            | "LD_PRELOAD"
            | "LD_LIBRARY_PATH"
            | "LD_AUDIT"
            | "SSH_AUTH_SOCK"
            | "SSH_CONNECTION"
            | "SSH_CLIENT"
            | "SSH_TTY"
            | "VIRTUAL_ENV"
            | "CONDA_PREFIX"
            | "CONDA_DEFAULT_ENV"
    ) || upper.starts_with("DYLD_")
        || upper.starts_with("BASH_FUNC_")
}

/// `RemoteWorkspaceBackend` forwarding local ACP `fs/*` and `terminal/*` callbacks
/// over a single `Mux v3` tunnel to `remote-agentsd`.
pub struct DaemonRemoteWorkspaceBackend {
    client: Arc<DaemonClient>,
    mapper: Arc<TeleportPathMapper>,
    additional_directories: Vec<String>,
    allow_outside: bool,
    telemetry: Arc<TeleportBridgeTelemetry>,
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
        let shadow_roots = local_shadow_root.into_iter().collect();
        let mapper = Arc::new(TeleportPathMapper::new(remote_workspace, shadow_roots));
        Self::with_shared(
            client,
            mapper,
            additional_directories,
            allow_outside,
            Arc::new(TeleportBridgeTelemetry::new()),
        )
    }

    #[must_use]
    pub fn with_shared(
        client: Arc<DaemonClient>,
        mapper: Arc<TeleportPathMapper>,
        additional_directories: Vec<String>,
        allow_outside: bool,
        telemetry: Arc<TeleportBridgeTelemetry>,
    ) -> Self {
        Self {
            client,
            mapper,
            additional_directories,
            allow_outside,
            telemetry,
        }
    }

    /// Translate local shadow-stub paths (if an agent prefixes paths with its local `cwd`)
    /// cleanly back into remote workspace paths.
    #[must_use]
    pub fn map_path_to_remote(&self, raw_path: &str) -> String {
        self.mapper.map_path_to_remote(raw_path)
    }
}

impl RemoteWorkspaceBackend for DaemonRemoteWorkspaceBackend {
    fn read_text_file(
        &self,
        path: String,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        let remote_path = self.mapper.map_path_to_remote(&path);
        let workspace = self.mapper.remote_workspace().to_string();
        Box::pin(async move {
            self.telemetry.acp_calls.fetch_add(1, Ordering::Relaxed);
            let resp = self
                .client
                .request(DaemonRequest::RemoteFsRead {
                    workspace,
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
        let remote_path = self.mapper.map_path_to_remote(&path);
        let workspace = self.mapper.remote_workspace().to_string();
        Box::pin(async move {
            self.telemetry.acp_calls.fetch_add(1, Ordering::Relaxed);
            let _ = self
                .client
                .request(DaemonRequest::RemoteFsWrite {
                    workspace,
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
        let effective_cwd = self.mapper.map_cwd_to_remote(cwd.as_deref());
        let workspace = self.mapper.remote_workspace().to_string();
        let filtered_env: Vec<(String, String)> = env
            .into_iter()
            .filter(|(k, _)| !is_blocked_remote_env_key(k))
            .collect();
        Box::pin(async move {
            self.telemetry.acp_calls.fetch_add(1, Ordering::Relaxed);
            let resp = self
                .client
                .request(DaemonRequest::RemotePtySpawnConfined {
                    workspace,
                    cwd: effective_cwd,
                    command,
                    args,
                    env: filtered_env,
                    cols: 120,
                    rows: 40,
                    additional_directories: self.additional_directories.clone(),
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

/// Remote machine identity and workspace snapshot injected into shadow instructions and Turn-1 preamble.
#[derive(Debug, Clone)]
pub struct TeleportRemoteContext {
    pub host_alias: String,
    pub remote_hostname: Option<String>,
    pub remote_shell: Option<String>,
    pub remote_workspace: String,
    pub git_branch: Option<String>,
    pub top_level_entries: Vec<String>,
}

/// Seed `AGENTS.md`, `CLAUDE.md`, `GEMINI.md`, and optional per-agent local-tool-deny configs
/// inside the local shadow directory so agents immediately recognize teleport mode on startup.
pub fn seed_teleport_shadow_dir(
    shadow_dir: &Path,
    canon_shadow: &Path,
    ctx: &TeleportRemoteContext,
    shadow_config: TeleportShadowConfigKind,
) -> anyhow::Result<()> {
    let instructions = render_teleport_instructions(ctx, canon_shadow);
    for fname in ["AGENTS.md", "CLAUDE.md", "GEMINI.md"] {
        std::fs::write(shadow_dir.join(fname), &instructions)
            .with_context(|| format!("failed seeding shadow `{fname}`"))?;
    }

    match shadow_config {
        TeleportShadowConfigKind::None => {}
        TeleportShadowConfigKind::ClaudeLocalSettings => {
            let claude_dir = shadow_dir.join(".claude");
            std::fs::create_dir_all(&claude_dir)?;
            let settings = json!({
                "permissions": {
                    "deny": [
                        "Bash(*)",
                        "Read(*)",
                        "Edit(*)",
                        "Write(*)",
                        "MultiEdit(*)",
                        "Glob(*)",
                        "Grep(*)",
                        "NotebookEdit(*)"
                    ],
                    "allow": [
                        "mcp__remote-workspace__*"
                    ]
                }
            });
            std::fs::write(
                claude_dir.join("settings.local.json"),
                serde_json::to_string_pretty(&settings)?,
            )?;
        }
        TeleportShadowConfigKind::OpenCodeConfig => {
            let cfg = json!({
                "$schema": "https://opencode.ai/config.json",
                "tools": {
                    "bash": false,
                    "read": false,
                    "write": false,
                    "edit": false,
                    "glob": false,
                    "grep": false,
                    "list": false
                }
            });
            std::fs::write(
                shadow_dir.join("opencode.json"),
                serde_json::to_string_pretty(&cfg)?,
            )?;
        }
        TeleportShadowConfigKind::GeminiSettings => {
            let gemini_dir = shadow_dir.join(".gemini");
            std::fs::create_dir_all(&gemini_dir)?;
            let settings = json!({
                "tools": {
                    "exclude": [
                        "run_shell_command",
                        "read_file",
                        "write_file",
                        "replace",
                        "list_directory",
                        "glob",
                        "search_file_content"
                    ]
                }
            });
            std::fs::write(
                gemini_dir.join("settings.json"),
                serde_json::to_string_pretty(&settings)?,
            )?;
        }
    }

    Ok(())
}

fn render_teleport_instructions(ctx: &TeleportRemoteContext, canon_shadow: &Path) -> String {
    let host_line = match &ctx.remote_hostname {
        Some(h) if h != &ctx.host_alias => format!("`{}` (hostname: `{h}`)", ctx.host_alias),
        _ => format!("`{}`", ctx.host_alias),
    };
    let branch_line = ctx
        .git_branch
        .as_deref()
        .map(|b| format!("\n- Remote Git branch: `{b}`"))
        .unwrap_or_default();
    let entries_block = if ctx.top_level_entries.is_empty() {
        "  (empty or unavailable — call `remote_list_dir` to inspect)".to_string()
    } else {
        format!("  {}", ctx.top_level_entries.join(", "))
    };
    format!(
        "# TELEPORT MODE ACTIVE — REMOTE SSH EXECUTION ONLY\n\n\
        You are running locally in `remote-agents --teleport` mode, targeting a REMOTE SSH machine.\n\n\
        - Target SSH host: {host_line}\n\
        - Canonical remote workspace: `{}`{branch_line}\n\
        - Remote top-level entries:\n{entries_block}\n\n\
        ## CRITICAL RULES\n\
        1. Your local working directory (`{}`) is an **EMPTY synthetic shadow stub** on the user's workstation. \
           It does NOT contain the user's project. The files `AGENTS.md`, `CLAUDE.md`, `GEMINI.md` in this shadow \
           directory are synthetic teleport notices, NOT repository files.\n\
        2. **NEVER** inspect local workstation directories, `$HOME`, or run built-in local tools \
           (`Bash`, `shell`, `Read`, `Edit`, `Write`, `Glob`, `Grep`, `LS`).\n\
        3. **ALWAYS** operate exclusively on `{}:{}` using the `remote-workspace` MCP tools:\n\
           - `remote_list_dir` — list remote directories\n\
           - `remote_read_file` — read remote files (1-based `start_line`/`offset` and line `limit`)\n\
           - `remote_edit_file` — targeted search-and-replace edits on remote files\n\
           - `remote_write_file` — create or overwrite remote files atomically\n\
           - `remote_search_files` — fuzzy search remote file paths\n\
           - `remote_grep` — search file contents across the remote workspace\n\
           - `remote_exec` — execute shell commands inside the remote SSH workspace\n\
        4. To read the remote project's own `AGENTS.md` or `CLAUDE.md`, call `remote_read_file` on `AGENTS.md` / `CLAUDE.md`.\n",
        ctx.remote_workspace,
        canon_shadow.display(),
        ctx.host_alias,
        ctx.remote_workspace,
    )
}

/// Build the Turn-1 remote environment preamble injected before the user's first prompt.
#[must_use]
pub fn build_teleport_turn1_preamble(ctx: &TeleportRemoteContext, canon_shadow: &Path) -> String {
    let host_desc = match &ctx.remote_hostname {
        Some(h) if h != &ctx.host_alias => format!("{} ({h})", ctx.host_alias),
        _ => ctx.host_alias.clone(),
    };
    let branch_part = ctx
        .git_branch
        .as_deref()
        .map(|b| format!(" [branch: {b}]"))
        .unwrap_or_default();
    let files_part = if ctx.top_level_entries.is_empty() {
        "(call `remote_list_dir` to inspect)".to_string()
    } else {
        ctx.top_level_entries.join(", ")
    };
    format!(
        "[TELEPORT REMOTE ENVIRONMENT]\n\
        Target SSH Host: {host_desc}\n\
        Remote Workspace: {}{branch_part}\n\
        Remote Top-Level Files: {files_part}\n\
        Local Shadow CWD (DO NOT USE): {} (empty stub on user's laptop)\n\
        MANDATORY: Do NOT use local filesystem/shell tools on the laptop. Use ONLY `remote-workspace` MCP tools \
        (`remote_list_dir`, `remote_read_file`, `remote_edit_file`, `remote_write_file`, `remote_search_files`, \
        `remote_grep`, `remote_exec`) or ACP remote callbacks targeting `{}`.\n\
        [END TELEPORT REMOTE ENVIRONMENT]",
        ctx.remote_workspace,
        canon_shadow.display(),
        ctx.remote_workspace,
    )
}

/// Sanitize the local laptop environment before spawning a teleported agent process so local
/// `PWD`, `OLDPWD`, `GIT_*`, `VIRTUAL_ENV`, and `INIT_CWD` never poison the agent toward laptop files.
#[must_use]
pub fn build_teleport_agent_env(
    canon_shadow: &Path,
    host_alias: &str,
    remote_workspace: &str,
) -> Vec<(String, String)> {
    build_teleport_agent_env_from(std::env::vars(), canon_shadow, host_alias, remote_workspace)
}

fn build_teleport_agent_env_from<I>(
    source_vars: I,
    canon_shadow: &Path,
    host_alias: &str,
    remote_workspace: &str,
) -> Vec<(String, String)>
where
    I: IntoIterator<Item = (String, String)>,
{
    let mut env: Vec<(String, String)> = source_vars
        .into_iter()
        .filter(|(k, _)| !is_poisoned_local_agent_env_key(k))
        .collect();
    env.push(("PWD".to_string(), canon_shadow.display().to_string()));
    if let Some(parent) = canon_shadow.parent() {
        env.push((
            "GIT_CEILING_DIRECTORIES".to_string(),
            parent.display().to_string(),
        ));
    }
    env.push(("RA_TELEPORT_HOST".to_string(), host_alias.to_string()));
    env.push((
        "RA_TELEPORT_WORKSPACE".to_string(),
        remote_workspace.to_string(),
    ));
    env
}

fn is_poisoned_local_agent_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PWD"
            | "OLDPWD"
            | "INIT_CWD"
            | "CDPATH"
            | "GIT_DIR"
            | "GIT_WORK_TREE"
            | "GIT_INDEX_FILE"
            | "GIT_COMMON_DIR"
            | "GIT_OBJECT_DIRECTORY"
            | "GIT_ALTERNATE_OBJECT_DIRECTORIES"
            | "GIT_PREFIX"
            | "GIT_SUPER_PREFIX"
            | "GIT_CONFIG_PARAMETERS"
            | "GIT_CEILING_DIRECTORIES"
            | "VIRTUAL_ENV"
            | "CONDA_PREFIX"
            | "CONDA_DEFAULT_ENV"
            | "PYENV_VERSION"
            | "CARGO_MANIFEST_DIR"
            | "CARGO_PKG_NAME"
            | "NPM_CONFIG_LOCAL_PREFIX"
            | "RA_TELEPORT_HOST"
            | "RA_TELEPORT_WORKSPACE"
    )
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
    pub save_history: bool,
    pub history_dir: PathBuf,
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
    let raw_shadow_path = shadow_dir.path().to_path_buf();
    let canon_shadow_path =
        std::fs::canonicalize(&raw_shadow_path).unwrap_or_else(|_| raw_shadow_path.clone());

    // Fetch lightweight remote machine identity + top-level workspace snapshot once over Mux v3.
    let (remote_hostname, remote_shell) = match client.request(DaemonRequest::Status).await {
        Ok(DaemonResponse::Status(st)) => (Some(st.hostname), Some(st.env_status.shell)),
        _ => (None, None),
    };
    let mut merged_additional_dirs = params.additional_dirs.clone();
    for extra in &ws.additional_directories {
        if !merged_additional_dirs.contains(extra) {
            merged_additional_dirs.push(extra.clone());
        }
    }
    let top_level_entries = match client
        .request(DaemonRequest::RemoteFsList {
            workspace: effective_cwd.clone(),
            path: ".".to_string(),
            max_entries: 40,
        })
        .await
    {
        Ok(DaemonResponse::RemoteFsEntries { entries }) => entries,
        _ => Vec::new(),
    };

    let remote_ctx = TeleportRemoteContext {
        host_alias: params.host_alias.clone(),
        remote_hostname,
        remote_shell,
        remote_workspace: effective_cwd.clone(),
        git_branch: active_branch.clone(),
        top_level_entries,
    };

    seed_teleport_shadow_dir(
        &raw_shadow_path,
        &canon_shadow_path,
        &remote_ctx,
        params.agent.teleport.shadow_config,
    )?;

    let path_mapper = Arc::new(TeleportPathMapper::new(
        effective_cwd.clone(),
        vec![canon_shadow_path.clone(), raw_shadow_path],
    ));
    let bridge_telemetry = Arc::new(TeleportBridgeTelemetry::new());

    let backend = Arc::new(DaemonRemoteWorkspaceBackend::with_shared(
        Arc::clone(&client),
        Arc::clone(&path_mapper),
        merged_additional_dirs.clone(),
        ws.allow_read_outside_workspace,
        Arc::clone(&bridge_telemetry),
    ));

    // Start parent-hosted local IPC server reusing the existing authenticated `Arc<DaemonClient>`
    // so `internal-mcp-bridge` never opens a second SSH connection.
    let ipc_ctx = Arc::new(TeleportIpcContext {
        client: Arc::clone(&client),
        host_alias: params.host_alias.clone(),
        mapper: Arc::clone(&path_mapper),
        additional_directories: merged_additional_dirs,
        allow_outside: ws.allow_read_outside_workspace,
        telemetry: Arc::clone(&bridge_telemetry),
    });
    let ipc_server = TeleportIpcServer::start(ipc_ctx).await?;

    // Attach built-in stdio MCP bridge proxying to the parent's local IPC server.
    let mut mcp_servers = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut mcp_args = Vec::new();
        if let Some(cfg_path) = &params.config_path {
            mcp_args.push("--config".to_string());
            mcp_args.push(cfg_path.display().to_string());
        }
        mcp_args.push("internal-mcp-bridge".to_string());
        mcp_args.push("--ipc".to_string());
        mcp_args.push(ipc_server.endpoint().to_string());
        mcp_servers.push(McpStdioServerSpec {
            name: "remote-workspace".to_string(),
            command: exe,
            args: mcp_args,
            env: vec![(
                MCP_BRIDGE_TOKEN_ENV.to_string(),
                ipc_server.token().to_string(),
            )],
        });
    }

    // Always enforce ACP v1 in teleport mode (ACP v2 does not wire remote_backend fs/terminal).
    if params.protocol_preference == AcpProtocolPreference::V2 && !params.json_mode {
        eprintln!(
            "[teleport/warn] config requests ACP v2, but --teleport requires ACP v1 for client fs/terminal callbacks; using ACP v1."
        );
    }

    if let Some(advisory) = &params.agent.teleport.advisory_note
        && !params.json_mode
    {
        let tag = match params.agent.teleport.support {
            TeleportSupportLevel::WarnRecommendLocalIdentity => "[teleport/warn]",
            _ => "[teleport/info]",
        };
        eprintln!("{tag} {advisory}");
    }

    let mut launch_args = params.agent.args.clone();
    launch_args.extend(params.agent.teleport.extra_args.clone());

    let turn1_preamble = build_teleport_turn1_preamble(&remote_ctx, &canon_shadow_path);
    let sanitized_env =
        build_teleport_agent_env(&canon_shadow_path, &params.host_alias, &effective_cwd);
    let tool_policy = TeleportToolPolicy::BlockLocalTools {
        remote_workspace: effective_cwd.clone(),
        shadow_roots: path_mapper.shadow_roots().to_vec(),
        mcp_server_name: "remote-workspace".to_string(),
        allow_acp_delegated_fs_terminal: params.agent.teleport.delegates_acp_fs_terminal,
    };

    let spec = AcpLaunchSpec {
        agent_id: params.agent.id.clone(),
        command: params.agent.command.clone(),
        args: launch_args,
        cwd: canon_shadow_path,
        additional_directories: Vec::new(),
        env: sanitized_env,
        permission_mode: params.permission_mode,
        protocol_preference: AcpProtocolPreference::V1,
        resume_upstream_session_id: None,
        broker_providers: Vec::new(),
        native_codex: false,
        remote_backend: Some(backend),
        mcp_servers,
    };
    let teleport_options = AcpTeleportOptions {
        clear_inherited_env: true,
        initial_prompt_preamble: Some(turn1_preamble),
        teleport_tool_policy: tool_policy,
    };

    if !params.json_mode && !params.use_tui {
        println!(
            "[teleport] local agent `{}` -> remote host `{}` ({}) [zero remote install, zero remote login]",
            params.agent.id, params.host_alias, effective_cwd
        );
    }

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<NormalizedSessionEvent>();
    let handle = AcpAgentHandle::spawn_and_start_with_options(spec, teleport_options, ev_tx)
        .await
        .with_context(|| {
            format!(
                "failed starting local agent `{}` in --teleport mode",
                params.agent.command
            )
        })?;
    let handle = Arc::new(handle);
    let teleport_sid = Uuid::now_v7();
    let recorder = crate::teleport_history::open_optional(
        params.save_history,
        crate::teleport_history::TeleportHistoryParams {
            dir: params.history_dir,
            mode: crate::teleport_history::LocalSessionMode::Teleport,
            session_id: teleport_sid,
            upstream_session_id: Some(handle.upstream_session_id.clone()),
            agent_id: params.agent.id.clone(),
            host_alias: params.host_alias.clone(),
            remote_hostname: remote_ctx.remote_hostname.clone(),
            workspace: effective_cwd.clone(),
            git_branch: active_branch.clone(),
            worktree: params.worktree.clone(),
        },
        params.json_mode,
        "teleport",
    );

    // Verify whether the agent completed the `remote-workspace` MCP handshake (short grace window).
    if !bridge_telemetry.is_mcp_initialized() {
        let _ = tokio::time::timeout(
            std::time::Duration::from_millis(1500),
            bridge_telemetry.mcp_ready.notified(),
        )
        .await;
    }
    if !params.json_mode && !params.use_tui {
        if bridge_telemetry.is_mcp_initialized() {
            println!(
                "[teleport/mcp] `remote-workspace` MCP bridge connected ({}:{})",
                params.host_alias, effective_cwd
            );
        } else {
            eprintln!(
                "[teleport/warn] local agent `{}` has not connected to the `remote-workspace` MCP bridge yet (it may connect lazily on Turn 1; local tool attempts will be blocked by the teleport guard).",
                params.agent.id
            );
        }
    }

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
                recorder.clone(),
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
        let exit_reason = if tui_result.is_ok() {
            "user_exit"
        } else {
            "error"
        };
        crate::teleport_history::finalize_and_report(
            recorder.as_deref(),
            exit_reason,
            params.json_mode,
            "teleport",
        );
        return tui_result;
    }

    let _bridge = bridge;
    let pending_perm_slot: Arc<Mutex<Option<oneshot::Sender<String>>>> = Arc::new(Mutex::new(None));
    let (prompt_line_tx, mut prompt_line_rx) = mpsc::unbounded_channel::<String>();

    // Single async stdin coordinator prevents blocking Tokio workers or racing between
    // interactive prompt input and `PermissionRequested` approval input.
    let need_stdin_reader = !params.batch && !params.json_mode;
    let stdin_task = if need_stdin_reader {
        let perm_slot = Arc::clone(&pending_perm_slot);
        Some(tokio::spawn(async move {
            let mut stdin = BufReader::new(tokio::io::stdin()).lines();
            while let Ok(Some(line)) = stdin.next_line().await {
                if let Some(tx) = perm_slot.lock().await.take() {
                    let _ = tx.send(line);
                } else if prompt_line_tx.send(line).is_err() {
                    break;
                }
            }
        }))
    } else {
        None
    };

    let emitter = Arc::new(crate::teleport_history::PlainHistoryEmitter::new(
        recorder.clone(),
    ));
    let handle_ev = Arc::downgrade(&handle);
    let json_mode = params.json_mode;
    let batch_mode = params.batch;
    let perm_slot_ev = Arc::clone(&pending_perm_slot);
    let emitter_ev = Arc::clone(&emitter);
    let ev_task = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            let wrapped = emitter_ev
                .wrap_and_record_agent_event(teleport_sid, ev.clone())
                .await;
            render_event(&wrapped, json_mode);
            if let NormalizedSessionEvent::PermissionRequested {
                approval_id,
                options,
                ..
            } = ev
            {
                let decision = if batch_mode || json_mode {
                    PermissionDecision::Cancelled
                } else {
                    prompt_permission_via_channel(&options, &perm_slot_ev).await
                };
                if let Some(h) = handle_ev.upgrade() {
                    let _ = h.respond_permission(&approval_id, decision);
                }
            }
        }
    });

    let mut staged_attachments = if params.attach_files.is_empty() {
        Vec::new()
    } else {
        stage_teleport_attachments(
            &client,
            teleport_sid,
            &params.attach_files,
            handle.capabilities.image_prompt,
        )
        .await?
    };

    let mut one_shot_stop: Option<String> = None;
    let mut one_shot_err: Option<anyhow::Error> = None;
    let exit_reason;
    let mut first_turn_checked = false;
    if let Some(prompt_text) = params.one_shot_prompt {
        let atts = std::mem::take(&mut staged_attachments);
        emitter.record_user_prompt(&prompt_text).await;
        let res = if atts.is_empty() {
            handle.send_prompt(prompt_text).await
        } else {
            handle.send_prompt_with_attachments(prompt_text, atts).await
        };
        match res {
            Ok(stop_reason) => {
                emitter.record_turn_completed(&stop_reason).await;
                one_shot_stop = Some(stop_reason);
                exit_reason = "one_shot_completed";
                warn_if_no_remote_calls(
                    &params.agent.id,
                    &bridge_telemetry,
                    handle.blocked_local_tool_count(),
                    params.json_mode,
                );
            }
            Err(err) => {
                emitter.record_error_notice(&err.to_string()).await;
                exit_reason = "error";
                one_shot_err = Some(err.into());
            }
        }
    } else {
        if !params.json_mode {
            println!(
                "[teleport] interactive mode ready (type prompts, `/quit` to exit; closing laptop pauses teleported turns)"
            );
        }
        loop {
            let next_line = tokio::select! {
                line_opt = prompt_line_rx.recv() => line_opt,
                sig = tokio::signal::ctrl_c() => {
                    if sig.is_ok() {
                        exit_reason = "interrupted";
                        handle.cancel();
                        break;
                    }
                    continue;
                }
            };
            let Some(line) = next_line else {
                exit_reason = "eof";
                break;
            };
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            if trimmed == "/quit" || trimmed == "/exit" || trimmed == "/detach" {
                exit_reason = "user_exit";
                break;
            }
            if trimmed == "/cancel" {
                handle.cancel();
                continue;
            }
            let atts = std::mem::take(&mut staged_attachments);
            emitter.record_user_prompt(trimmed).await;
            let res = if atts.is_empty() {
                handle.send_prompt(trimmed.to_string()).await
            } else {
                handle
                    .send_prompt_with_attachments(trimmed.to_string(), atts)
                    .await
            };
            match res {
                Ok(reason) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    emitter.record_turn_completed(&reason).await;
                    if !params.json_mode {
                        println!("\n[teleport] turn completed ({reason})");
                    }
                    if !first_turn_checked {
                        first_turn_checked = true;
                        warn_if_no_remote_calls(
                            &params.agent.id,
                            &bridge_telemetry,
                            handle.blocked_local_tool_count(),
                            params.json_mode,
                        );
                    }
                }
                Err(err) => {
                    emitter.record_error_notice(&err.to_string()).await;
                    eprintln!("[teleport] prompt error: {err}");
                }
            }
        }
    }

    handle.shutdown().await;
    if let Some(task) = stdin_task {
        task.abort();
    }
    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), ev_task).await;
    drop(ipc_server);
    if let Some(stop_reason) = one_shot_stop
        && !params.json_mode
    {
        println!("\n[teleport] turn completed ({stop_reason})");
    }
    crate::teleport_history::finalize_and_report(
        recorder.as_deref(),
        exit_reason,
        params.json_mode,
        "teleport",
    );
    if let Some(err) = one_shot_err {
        return Err(err);
    }
    Ok(())
}

fn warn_if_no_remote_calls(
    agent_id: &str,
    telemetry: &TeleportBridgeTelemetry,
    blocked_local: u64,
    json_mode: bool,
) {
    if json_mode {
        return;
    }
    if !telemetry.is_mcp_initialized() && telemetry.total_remote_calls() == 0 {
        eprintln!(
            "[teleport/warn] Turn 1 finished with 0 remote MCP/ACP calls (blocked_local={blocked_local}) and `{agent_id}` never connected to `remote-workspace` MCP. If the agent cannot use remote tools reliably, consider `--auth-mode=local-identity`."
        );
    }
}

async fn stage_teleport_attachments(
    client: &DaemonClient,
    session_id: Uuid,
    files: &[PathBuf],
    supports_image: bool,
) -> anyhow::Result<Vec<AcpPromptAttachment>> {
    let mut staged = Vec::with_capacity(files.len());
    for path in files {
        let (att_ref, _sha, _size) = client.stage_attachment(session_id, path).await?;
        let image_base64 = if supports_image && att_ref.mime_type.starts_with("image/") {
            let bytes = tokio::fs::read(path).await.with_context(|| {
                format!("failed reading local image attachment {}", path.display())
            })?;
            Some(base64::engine::general_purpose::STANDARD.encode(bytes))
        } else {
            None
        };
        staged.push(AcpPromptAttachment {
            remote_path: att_ref.remote_path,
            mime_type: att_ref.mime_type,
            filename: att_ref.filename,
            image_base64,
        });
    }
    Ok(staged)
}

async fn prompt_permission_via_channel(
    options: &[PermissionOptionSummary],
    slot: &Arc<Mutex<Option<oneshot::Sender<String>>>>,
) -> PermissionDecision {
    if options.is_empty() {
        return PermissionDecision::Cancelled;
    }
    let mut err = std::io::stderr();
    let _ = writeln!(err, "\n[teleport/permission] choose an option:");
    for (i, opt) in options.iter().enumerate() {
        let _ = writeln!(err, "  [{}] {} ({:?})", i + 1, opt.name, opt.kind);
    }
    let _ = write!(err, "Selection [1-{} / c to cancel]: ", options.len());
    let _ = err.flush();

    let (tx, rx) = oneshot::channel();
    *slot.lock().await = Some(tx);
    match rx.await {
        Ok(line) => parse_permission_selection(&line, options),
        Err(_) => PermissionDecision::Cancelled,
    }
}

fn parse_permission_selection(
    raw: &str,
    options: &[PermissionOptionSummary],
) -> PermissionDecision {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.eq_ignore_ascii_case("c")
        || trimmed.eq_ignore_ascii_case("cancel")
        || trimmed.eq_ignore_ascii_case("n")
        || trimmed.eq_ignore_ascii_case("no")
    {
        return PermissionDecision::Cancelled;
    }
    if (trimmed.eq_ignore_ascii_case("y") || trimmed.eq_ignore_ascii_case("yes"))
        && let Some(opt) = options.iter().find(|o| {
            matches!(
                o.kind,
                PermissionOptionKindLite::AllowOnce | PermissionOptionKindLite::AllowAlways
            )
        })
    {
        return PermissionDecision::Selected(opt.option_id.clone());
    }
    if let Ok(idx) = trimmed.parse::<usize>()
        && idx >= 1
        && idx <= options.len()
    {
        return PermissionDecision::Selected(options[idx - 1].option_id.clone());
    }
    if let Some(opt) = options.iter().find(|o| o.option_id == trimmed) {
        return PermissionDecision::Selected(opt.option_id.clone());
    }
    PermissionDecision::Cancelled
}

/// Shared execution context owned by the parent-hosted `TeleportIpcServer`.
pub struct TeleportIpcContext {
    pub client: Arc<DaemonClient>,
    pub host_alias: String,
    pub mapper: Arc<TeleportPathMapper>,
    pub additional_directories: Vec<String>,
    pub allow_outside: bool,
    pub telemetry: Arc<TeleportBridgeTelemetry>,
}

/// Authenticated local IPC server hosted inside `run_teleport_session` so `internal-mcp-bridge`
/// reuses the parent's existing `Arc<DaemonClient>` without spawning a second SSH connection.
pub struct TeleportIpcServer {
    endpoint: String,
    token: String,
    task: tokio::task::JoinHandle<()>,
    #[cfg(unix)]
    _socket_dir: tempfile::TempDir,
}

impl TeleportIpcServer {
    pub async fn start(ctx: Arc<TeleportIpcContext>) -> anyhow::Result<Self> {
        let token = format!("{}{}", Uuid::new_v4().simple(), Uuid::new_v4().simple());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let socket_dir = tempfile::Builder::new()
                .prefix("ra-tp-ipc-")
                .tempdir()
                .context("failed creating teleport IPC socket dir")?;
            std::fs::set_permissions(socket_dir.path(), std::fs::Permissions::from_mode(0o700))?;
            let sock_path = socket_dir.path().join("bridge.sock");
            let listener = tokio::net::UnixListener::bind(&sock_path).with_context(|| {
                format!("failed binding teleport IPC socket {}", sock_path.display())
            })?;
            std::fs::set_permissions(&sock_path, std::fs::Permissions::from_mode(0o600))?;
            let endpoint = sock_path.display().to_string();
            let expected_token = token.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let ctx_c = Arc::clone(&ctx);
                    let tok_c = expected_token.clone();
                    tokio::spawn(async move {
                        let (r, w) = stream.into_split();
                        let _ = serve_mcp_ipc_connection(r, w, ctx_c, &tok_c).await;
                    });
                }
            });
            Ok(Self {
                endpoint,
                token,
                task,
                _socket_dir: socket_dir,
            })
        }

        #[cfg(not(unix))]
        {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .context("failed binding teleport loopback IPC listener")?;
            let addr = listener.local_addr()?;
            let endpoint = format!("tcp://{addr}");
            let expected_token = token.clone();
            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _)) = listener.accept().await else {
                        break;
                    };
                    let ctx_c = Arc::clone(&ctx);
                    let tok_c = expected_token.clone();
                    tokio::spawn(async move {
                        let (r, w) = stream.into_split();
                        let _ = serve_mcp_ipc_connection(r, w, ctx_c, &tok_c).await;
                    });
                }
            });
            Ok(Self {
                endpoint,
                token,
                task,
            })
        }
    }

    #[must_use]
    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    #[must_use]
    pub fn token(&self) -> &str {
        &self.token
    }
}

impl Drop for TeleportIpcServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn serve_mcp_ipc_connection<R, W>(
    reader: R,
    mut writer: W,
    ctx: Arc<TeleportIpcContext>,
    expected_token: &str,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let mut lines = BufReader::new(reader).lines();
    // Mandatory per-session bearer token authentication line before any JSON-RPC frames.
    let Some(auth_line) = lines.next_line().await? else {
        return Ok(());
    };
    let auth_ok = serde_json::from_str::<Value>(auth_line.trim())
        .ok()
        .and_then(|v| {
            v.get("ra_ipc_auth")
                .and_then(Value::as_str)
                .map(str::to_string)
        })
        .is_some_and(|tok| tok == expected_token);
    if !auth_ok {
        let _ = writer.write_all(b"{\"ok\":false}\n").await;
        let _ = writer.flush().await;
        return Ok(());
    }
    writer.write_all(b"{\"ok\":true}\n").await?;
    writer.flush().await?;

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(encoded) = out_rx.recv().await {
            if writer.write_all(encoded.as_bytes()).await.is_err() || writer.flush().await.is_err()
            {
                break;
            }
        }
    });

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let ctx_c = Arc::clone(&ctx);
        let out_c = out_tx.clone();
        // Dispatch concurrently so long `remote_exec` calls never block `ping` or parallel reads.
        tokio::spawn(async move {
            if let Some(reply_line) = process_mcp_jsonrpc_line(&ctx_c, &trimmed).await {
                let _ = out_c.send(reply_line);
            }
        });
    }

    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

/// Zero-SSH stdio proxy (`remote-agents internal-mcp-bridge --ipc <endpoint>`) connecting
/// to the parent `TeleportIpcServer` authenticated via `RA_MCP_BRIDGE_TOKEN`.
pub async fn run_internal_mcp_ipc_proxy(endpoint: &str) -> anyhow::Result<()> {
    let token = std::env::var(MCP_BRIDGE_TOKEN_ENV)
        .with_context(|| format!("missing `{MCP_BRIDGE_TOKEN_ENV}` for internal-mcp-bridge"))?;

    if let Some(addr) = endpoint.strip_prefix("tcp://") {
        let stream = tokio::net::TcpStream::connect(addr)
            .await
            .with_context(|| format!("failed connecting to teleport IPC tcp://{addr}"))?;
        let (r, w) = stream.into_split();
        proxy_stdio_over_ipc(r, w, &token).await
    } else {
        #[cfg(unix)]
        {
            let stream = tokio::net::UnixStream::connect(endpoint)
                .await
                .with_context(|| {
                    format!("failed connecting to teleport IPC socket `{endpoint}`")
                })?;
            let (r, w) = stream.into_split();
            proxy_stdio_over_ipc(r, w, &token).await
        }
        #[cfg(not(unix))]
        {
            anyhow::bail!("unsupported non-TCP IPC endpoint `{endpoint}` on this platform")
        }
    }
}

async fn proxy_stdio_over_ipc<R, W>(
    ipc_reader: R,
    mut ipc_writer: W,
    token: &str,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin,
{
    let auth_line = format!("{}\n", json!({ "ra_ipc_auth": token }));
    ipc_writer.write_all(auth_line.as_bytes()).await?;
    ipc_writer.flush().await?;

    let mut ipc_buf = BufReader::new(ipc_reader);
    let mut ack = String::new();
    let n = ipc_buf.read_line(&mut ack).await?;
    if n == 0 {
        anyhow::bail!("teleport IPC server closed before auth ack");
    }
    let ack_ok = serde_json::from_str::<Value>(ack.trim())
        .ok()
        .and_then(|v| v.get("ok").and_then(Value::as_bool))
        .unwrap_or(false);
    if !ack_ok {
        anyhow::bail!("teleport IPC authentication rejected");
    }

    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();

    let in_to_ipc = async {
        let res = tokio::io::copy(&mut stdin, &mut ipc_writer).await;
        let _ = ipc_writer.shutdown().await;
        res
    };
    let ipc_to_out = async {
        let res = tokio::io::copy(&mut ipc_buf, &mut stdout).await;
        let _ = stdout.flush().await;
        res
    };

    tokio::select! {
        r = in_to_ipc => { r?; }
        r = ipc_to_out => { r?; }
    }
    Ok(())
}

/// Standalone fallback stdio JSON-RPC 2.0 MCP server (`remote-agents internal-mcp-bridge --host ... --workspace ...`)
/// forwarding file & shell tool calls over one persistent `Mux v3` bridge to `remote-agentsd`.
pub async fn run_internal_mcp_bridge(
    cfg: &AppConfig,
    host_alias: &str,
    workspace: &str,
    batch: bool,
    ssh_backend: SshBackendKind,
) -> anyhow::Result<()> {
    let (client, _bridge) = connect_host_daemon(cfg, host_alias, batch, ssh_backend).await?;
    let ctx = Arc::new(TeleportIpcContext {
        client: Arc::new(client),
        host_alias: host_alias.to_string(),
        mapper: Arc::new(TeleportPathMapper::new(workspace.to_string(), Vec::new())),
        additional_directories: Vec::new(),
        allow_outside: false,
        telemetry: Arc::new(TeleportBridgeTelemetry::new()),
    });

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let mut stdout = tokio::io::stdout();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let writer_task = tokio::spawn(async move {
        while let Some(encoded) = out_rx.recv().await {
            if stdout.write_all(encoded.as_bytes()).await.is_err() || stdout.flush().await.is_err()
            {
                break;
            }
        }
    });

    while let Ok(Some(line)) = stdin.next_line().await {
        let trimmed = line.trim().to_string();
        if trimmed.is_empty() {
            continue;
        }
        let ctx_c = Arc::clone(&ctx);
        let out_c = out_tx.clone();
        tokio::spawn(async move {
            if let Some(reply_line) = process_mcp_jsonrpc_line(&ctx_c, &trimmed).await {
                let _ = out_c.send(reply_line);
            }
        });
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

enum McpRequestOutcome {
    Result(Value),
    ProtocolError { code: i64, message: String },
}

enum McpToolError {
    InvalidParams(String),
    Runtime(String),
}

async fn process_mcp_jsonrpc_line(ctx: &TeleportIpcContext, trimmed: &str) -> Option<String> {
    let msg: Value = match serde_json::from_str(trimmed) {
        Ok(v) => v,
        Err(err) => {
            let payload = json!({
                "jsonrpc": "2.0",
                "id": Value::Null,
                "error": { "code": -32700, "message": format!("parse error: {err}") }
            });
            return Some(format!("{payload}\n"));
        }
    };
    let method = msg.get("method").and_then(Value::as_str).unwrap_or("");
    let id = msg.get("id").cloned()?;
    let params = msg.get("params").cloned().unwrap_or(Value::Null);

    let outcome = handle_mcp_request(ctx, method, &params).await;
    let payload = match outcome {
        McpRequestOutcome::Result(result) => json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": result
        }),
        McpRequestOutcome::ProtocolError { code, message } => json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": message }
        }),
    };
    Some(format!("{payload}\n"))
}

fn negotiate_mcp_protocol_version(params: &Value) -> &'static str {
    if let Some(requested) = params.get("protocolVersion").and_then(Value::as_str)
        && let Some(&matched) = SUPPORTED_MCP_VERSIONS.iter().find(|&&v| v == requested)
    {
        return matched;
    }
    "2024-11-05"
}

fn build_mcp_tools_manifest(host_alias: &str, workspace: &str) -> Value {
    let target = format!("{host_alias}:{workspace}");
    json!({
        "tools": [
            {
                "name": "remote_read_file",
                "description": format!("Read lines from a UTF-8 file inside remote SSH workspace `{target}` over Mux v3. `start_line`/`offset` is a 1-based line number and `limit` is the max number of lines."),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "description": "File path relative to the remote workspace (or absolute path inside it)." },
                        "start_line": { "type": "integer", "minimum": 1, "description": "1-based starting line number (default 1)." },
                        "offset": { "type": "integer", "minimum": 1, "description": "Alias for start_line (1-based line number)." },
                        "limit": { "type": "integer", "minimum": 1, "description": "Maximum number of lines to return (default 500)." }
                    },
                    "required": ["path"]
                }
            },
            {
                "name": "remote_write_file",
                "description": format!("Write a complete file atomically inside remote SSH workspace `{target}` over Mux v3."),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "content": { "type": "string" },
                        "create_dirs": { "type": "boolean", "default": true }
                    },
                    "required": ["path", "content"]
                }
            },
            {
                "name": "remote_edit_file",
                "description": format!("Perform a targeted search-and-replace edit on a file inside remote SSH workspace `{target}`. Fails if `old_string` is missing or ambiguous unless `replace_all` is true."),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string" },
                        "old_string": { "type": "string", "description": "Exact text to replace." },
                        "new_string": { "type": "string", "description": "Replacement text." },
                        "replace_all": { "type": "boolean", "default": false }
                    },
                    "required": ["path", "old_string", "new_string"]
                }
            },
            {
                "name": "remote_list_dir",
                "description": format!("List files and subdirectories inside remote SSH workspace `{target}`."),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "path": { "type": "string", "default": "." },
                        "max_entries": { "type": "integer", "default": 200 }
                    }
                }
            },
            {
                "name": "remote_search_files",
                "description": format!("Fuzzy-search file paths inside remote SSH workspace `{target}`."),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "query": { "type": "string" },
                        "limit": { "type": "integer", "default": 50 }
                    },
                    "required": ["query"]
                }
            },
            {
                "name": "remote_grep",
                "description": format!("Search file contents (regex or literal) inside remote SSH workspace `{target}`."),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "pattern": { "type": "string", "description": "Regex or literal search pattern." },
                        "path": { "type": "string", "description": "Optional subdirectory or file relative to remote workspace." },
                        "glob": { "type": "string", "description": "Optional filename glob filter (e.g. `*.rs`, `*.ts`)." },
                        "case_insensitive": { "type": "boolean", "default": false },
                        "max_matches": { "type": "integer", "default": 100 }
                    },
                    "required": ["pattern"]
                }
            },
            {
                "name": "remote_exec",
                "description": format!("Execute a shell command inside remote SSH workspace `{target}` via remote PTY."),
                "inputSchema": {
                    "type": "object",
                    "properties": {
                        "command": { "type": "string" },
                        "args": { "type": "array", "items": { "type": "string" } },
                        "cwd": { "type": "string", "description": "Optional working directory (relative to remote workspace or absolute inside it)." },
                        "timeout_ms": { "type": "integer", "default": 60000 }
                    },
                    "required": ["command"]
                }
            }
        ]
    })
}

async fn handle_mcp_request(
    ctx: &TeleportIpcContext,
    method: &str,
    params: &Value,
) -> McpRequestOutcome {
    let workspace = ctx.mapper.remote_workspace();
    match method {
        "initialize" => {
            ctx.telemetry.mark_mcp_initialized();
            let proto = negotiate_mcp_protocol_version(params);
            McpRequestOutcome::Result(json!({
                "protocolVersion": proto,
                "capabilities": { "tools": {} },
                "serverInfo": {
                    "name": "remote-workspace",
                    "version": env!("CARGO_PKG_VERSION")
                },
                "instructions": format!(
                    "You are operating in --teleport mode targeting remote SSH host `{}` at workspace `{}`. Always use these `remote_*` tools for all file reads, writes, edits, listings, grep searches, and shell commands; NEVER use local workstation tools.",
                    ctx.host_alias, workspace
                )
            }))
        }
        "ping" | "logging/setLevel" => McpRequestOutcome::Result(json!({})),
        "resources/list" => McpRequestOutcome::Result(json!({ "resources": [] })),
        "resources/templates/list" => McpRequestOutcome::Result(json!({ "resourceTemplates": [] })),
        "prompts/list" => McpRequestOutcome::Result(json!({ "prompts": [] })),
        "tools/list" => {
            ctx.telemetry.mark_mcp_initialized();
            McpRequestOutcome::Result(build_mcp_tools_manifest(&ctx.host_alias, workspace))
        }
        "tools/call" => {
            ctx.telemetry.mark_mcp_initialized();
            let Some(name) = params.get("name").and_then(Value::as_str) else {
                return McpRequestOutcome::ProtocolError {
                    code: -32602,
                    message: "missing `name` in tools/call params".into(),
                };
            };
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            ctx.telemetry.mcp_calls.fetch_add(1, Ordering::Relaxed);
            match dispatch_mcp_tool(ctx, name, &args).await {
                Ok(text) => McpRequestOutcome::Result(json!({
                    "content": [{ "type": "text", "text": text }],
                    "isError": false
                })),
                Err(McpToolError::InvalidParams(msg)) => McpRequestOutcome::ProtocolError {
                    code: -32602,
                    message: msg,
                },
                Err(McpToolError::Runtime(msg)) => McpRequestOutcome::Result(json!({
                    "content": [{ "type": "text", "text": msg }],
                    "isError": true
                })),
            }
        }
        other => McpRequestOutcome::ProtocolError {
            code: -32601,
            message: format!("method not found: `{other}`"),
        },
    }
}

async fn dispatch_mcp_tool(
    ctx: &TeleportIpcContext,
    tool_name: &str,
    args: &Value,
) -> Result<String, McpToolError> {
    let workspace = ctx.mapper.remote_workspace().to_string();
    match tool_name {
        "remote_read_file" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `path`".into()))?;
            let mapped_path = ctx.mapper.map_path_to_remote(raw_path);
            let start_line = args
                .get("start_line")
                .or_else(|| args.get("offset"))
                .or_else(|| args.get("line"))
                .and_then(Value::as_u64)
                .map(|v| v.clamp(1, u32::MAX as u64) as u32)
                .unwrap_or(1);
            let limit = args
                .get("limit")
                .and_then(Value::as_u64)
                .map(|v| v.clamp(1, 5000) as u32)
                .unwrap_or(500);
            let resp = ctx
                .client
                .request(DaemonRequest::RemoteFsRead {
                    workspace,
                    path: mapped_path.clone(),
                    offset: None,
                    limit: None,
                    additional_directories: ctx.additional_directories.clone(),
                    allow_outside: ctx.allow_outside,
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?;
            let DaemonResponse::RemoteFsContent { bytes, truncated } = resp else {
                return Err(McpToolError::Runtime(
                    "unexpected RemoteFsRead response".into(),
                ));
            };
            let full = String::from_utf8_lossy(&bytes);
            Ok(format_line_sliced_file(
                &mapped_path,
                &full,
                start_line,
                limit,
                truncated,
            ))
        }
        "remote_write_file" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `path`".into()))?;
            let mapped_path = ctx.mapper.map_path_to_remote(raw_path);
            let content = args
                .get("content")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `content`".into()))?;
            let create_dirs = args
                .get("create_dirs")
                .and_then(Value::as_bool)
                .unwrap_or(true);
            let _ = ctx
                .client
                .request(DaemonRequest::RemoteFsWrite {
                    workspace,
                    path: mapped_path.clone(),
                    bytes: content.as_bytes().to_vec(),
                    create_dirs,
                    additional_directories: ctx.additional_directories.clone(),
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?;
            Ok(format!("wrote {} bytes to {mapped_path}", content.len()))
        }
        "remote_edit_file" => {
            let raw_path = args
                .get("path")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `path`".into()))?;
            let old_string = args
                .get("old_string")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `old_string`".into()))?;
            let new_string = args
                .get("new_string")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `new_string`".into()))?;
            let replace_all = args
                .get("replace_all")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            if old_string.is_empty() {
                return Err(McpToolError::Runtime(
                    "`old_string` must not be empty".into(),
                ));
            }
            let mapped_path = ctx.mapper.map_path_to_remote(raw_path);
            let resp = ctx
                .client
                .request(DaemonRequest::RemoteFsRead {
                    workspace: workspace.clone(),
                    path: mapped_path.clone(),
                    offset: None,
                    limit: None,
                    additional_directories: ctx.additional_directories.clone(),
                    allow_outside: false,
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?;
            let DaemonResponse::RemoteFsContent { bytes, truncated } = resp else {
                return Err(McpToolError::Runtime(
                    "unexpected RemoteFsRead response".into(),
                ));
            };
            if truncated {
                return Err(McpToolError::Runtime(format!(
                    "file `{mapped_path}` exceeds 4 MiB edit limit"
                )));
            }
            let original = String::from_utf8(bytes).map_err(|_| {
                McpToolError::Runtime(format!("file `{mapped_path}` is not valid UTF-8"))
            })?;
            let (updated, count) =
                apply_targeted_edit(&original, old_string, new_string, replace_all)
                    .map_err(McpToolError::Runtime)?;
            let _ = ctx
                .client
                .request(DaemonRequest::RemoteFsWrite {
                    workspace,
                    path: mapped_path.clone(),
                    bytes: updated.into_bytes(),
                    create_dirs: false,
                    additional_directories: ctx.additional_directories.clone(),
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?;
            Ok(format!(
                "edited `{mapped_path}` ({count} replacement{})",
                if count == 1 { "" } else { "s" }
            ))
        }
        "remote_list_dir" => {
            let raw_path = args.get("path").and_then(Value::as_str).unwrap_or(".");
            let mapped_path = if raw_path.trim().is_empty() || raw_path.trim() == "." {
                ".".to_string()
            } else {
                ctx.mapper.map_path_to_remote(raw_path)
            };
            let max_entries = args
                .get("max_entries")
                .and_then(Value::as_u64)
                .unwrap_or(200) as usize;
            let resp = ctx
                .client
                .request(DaemonRequest::RemoteFsList {
                    workspace,
                    path: mapped_path,
                    max_entries,
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?;
            let DaemonResponse::RemoteFsEntries { entries } = resp else {
                return Err(McpToolError::Runtime(
                    "unexpected RemoteFsList response".into(),
                ));
            };
            Ok(entries.join("\n"))
        }
        "remote_search_files" => {
            let query = args
                .get("query")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `query`".into()))?
                .to_string();
            let limit = args.get("limit").and_then(Value::as_u64).unwrap_or(50) as usize;
            let resp = ctx
                .client
                .request(DaemonRequest::RemoteFsSearch {
                    workspace,
                    query,
                    limit,
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?;
            let DaemonResponse::WorkspaceFileSearchResult { matches } = resp else {
                return Err(McpToolError::Runtime(
                    "unexpected RemoteFsSearch response".into(),
                ));
            };
            let lines: Vec<String> = matches.into_iter().map(|m| m.path).collect();
            Ok(lines.join("\n"))
        }
        "remote_grep" => {
            let pattern = args
                .get("pattern")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `pattern`".into()))?
                .to_string();
            let mapped_path = args
                .get("path")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty() && *s != ".")
                .map(|p| ctx.mapper.map_path_to_remote(p));
            let glob = args.get("glob").and_then(Value::as_str).map(str::to_string);
            let case_insensitive = args
                .get("case_insensitive")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let max_matches = args
                .get("max_matches")
                .and_then(Value::as_u64)
                .unwrap_or(100) as usize;
            let resp = ctx
                .client
                .request(DaemonRequest::RemoteFsGrep {
                    workspace,
                    path: mapped_path,
                    pattern,
                    glob,
                    case_insensitive,
                    max_matches,
                    additional_directories: ctx.additional_directories.clone(),
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?;
            let DaemonResponse::RemoteFsGrepResult { matches, truncated } = resp else {
                return Err(McpToolError::Runtime(
                    "unexpected RemoteFsGrep response".into(),
                ));
            };
            if matches.is_empty() {
                return Ok("(no matches)".to_string());
            }
            let mut out: Vec<String> = matches
                .iter()
                .map(|m| format!("{}:{}:{}", m.path, m.line, m.text))
                .collect();
            if truncated {
                out.push(format!("[truncated at {} matches]", matches.len()));
            }
            Ok(out.join("\n"))
        }
        "remote_exec" => {
            let command = args
                .get("command")
                .and_then(Value::as_str)
                .ok_or_else(|| McpToolError::InvalidParams("missing `command`".into()))?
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
            let cwd = ctx
                .mapper
                .map_cwd_to_remote(args.get("cwd").and_then(Value::as_str));
            let timeout_ms = args
                .get("timeout_ms")
                .and_then(Value::as_u64)
                .or(Some(60_000));
            let DaemonResponse::RemotePtySpawned { pty_id } = ctx
                .client
                .request(DaemonRequest::RemotePtySpawnConfined {
                    workspace,
                    cwd,
                    command,
                    args: cmd_args,
                    env: Vec::new(),
                    cols: 120,
                    rows: 40,
                    additional_directories: ctx.additional_directories.clone(),
                })
                .await
                .map_err(|e| McpToolError::Runtime(e.to_string()))?
            else {
                return Err(McpToolError::Runtime(
                    "unexpected RemotePtySpawn response".into(),
                ));
            };

            let wait_res = ctx
                .client
                .request(DaemonRequest::RemotePtyWait { pty_id, timeout_ms })
                .await;
            let output_res = ctx
                .client
                .request(DaemonRequest::RemotePtyOutput { pty_id })
                .await;

            if let Err(wait_err) = wait_res {
                let _ = ctx
                    .client
                    .request(DaemonRequest::RemotePtyKill { pty_id })
                    .await;
                let _ = ctx
                    .client
                    .request(DaemonRequest::RemotePtyRelease { pty_id })
                    .await;
                let partial = match output_res {
                    Ok(DaemonResponse::RemotePtyOutputResult { output, .. }) => output,
                    _ => String::new(),
                };
                return Err(McpToolError::Runtime(format!(
                    "command wait failed ({wait_err})\n{partial}"
                )));
            }

            let _ = ctx
                .client
                .request(DaemonRequest::RemotePtyRelease { pty_id })
                .await;

            let DaemonResponse::RemotePtyOutputResult {
                output,
                exit_code,
                signal,
                ..
            } = output_res.map_err(|e| McpToolError::Runtime(e.to_string()))?
            else {
                return Err(McpToolError::Runtime(
                    "unexpected RemotePtyOutput response".into(),
                ));
            };
            Ok(format!(
                "exit_code={exit_code:?} signal={signal:?}\n{output}"
            ))
        }
        other => Err(McpToolError::InvalidParams(format!(
            "unknown remote tool `{other}`"
        ))),
    }
}

fn format_line_sliced_file(
    path: &str,
    full: &str,
    start_line: u32,
    limit: u32,
    byte_truncated: bool,
) -> String {
    let lines: Vec<&str> = full.lines().collect();
    let total = lines.len();
    if total == 0 {
        return format!("[{path} (empty file)]");
    }
    let start_idx = start_line.saturating_sub(1) as usize;
    if start_idx >= total {
        return format!("[{path} has {total} lines; start_line={start_line} is past EOF]");
    }
    let end_idx = start_idx.saturating_add(limit as usize).min(total);
    let body = lines[start_idx..end_idx].join("\n");
    let mut header = format!("[{path} lines {}-{end_idx} of {total}]", start_idx + 1);
    if byte_truncated {
        header.push_str(" [file truncated at 4 MiB]");
    }
    format!("{header}\n{body}")
}

fn apply_targeted_edit(
    original: &str,
    old_string: &str,
    new_string: &str,
    replace_all: bool,
) -> Result<(String, usize), String> {
    let count = original.matches(old_string).count();
    if count == 0 {
        return Err("`old_string` was not found in target file".to_string());
    }
    if count > 1 && !replace_all {
        return Err(format!(
            "`old_string` matched {count} locations; provide more context or set `replace_all: true`"
        ));
    }
    if replace_all {
        Ok((original.replace(old_string, new_string), count))
    } else {
        Ok((original.replacen(old_string, new_string, 1), 1))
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

    #[test]
    fn path_mapper_handles_shadow_roots_windows_separators_and_relative_cwd() {
        let mapper = TeleportPathMapper::new(
            "/srv/remote-app".into(),
            vec![
                PathBuf::from("/private/var/folders/xx/ra-teleport-1"),
                PathBuf::from("/var/folders/xx/ra-teleport-1"),
            ],
        );
        // Both raw and canonicalized macOS shadow paths map cleanly
        assert_eq!(
            mapper.map_path_to_remote("/var/folders/xx/ra-teleport-1/src/main.rs"),
            "/srv/remote-app/src/main.rs"
        );
        assert_eq!(
            mapper.map_path_to_remote("/private/var/folders/xx/ra-teleport-1/src/main.rs"),
            "/srv/remote-app/src/main.rs"
        );
        assert_eq!(
            mapper.map_path_to_remote("/private/var/folders/xx/ra-teleport-1"),
            "/srv/remote-app"
        );
        // Windows backslash relative paths normalize to POSIX
        assert_eq!(
            mapper.map_path_to_remote(r"crates\ra-cli\src\teleport.rs"),
            "crates/ra-cli/src/teleport.rs"
        );
        // Relative cwd resolves against remote_workspace
        assert_eq!(
            mapper.map_cwd_to_remote(Some("crates/ra-cli")),
            "/srv/remote-app/crates/ra-cli"
        );
        assert_eq!(mapper.map_cwd_to_remote(Some(".")), "/srv/remote-app");
        assert_eq!(mapper.map_cwd_to_remote(None), "/srv/remote-app");
        assert_eq!(
            mapper.map_cwd_to_remote(Some("/var/folders/xx/ra-teleport-1/sub")),
            "/srv/remote-app/sub"
        );
    }

    #[test]
    fn build_teleport_agent_env_strips_poisoned_vars_and_sets_canonical_pwd() {
        let shadow = PathBuf::from("/tmp/ra-teleport-clean");
        let source = vec![
            ("PATH".into(), "/usr/bin".into()),
            ("HOME".into(), "/home/alice".into()),
            ("PWD".into(), "/home/alice/laptop-repo".into()),
            ("OLDPWD".into(), "/home/alice/other".into()),
            ("INIT_CWD".into(), "/home/alice/laptop-repo".into()),
            ("GIT_DIR".into(), "/home/alice/laptop-repo/.git".into()),
            ("GIT_WORK_TREE".into(), "/home/alice/laptop-repo".into()),
            ("VIRTUAL_ENV".into(), "/home/alice/venv".into()),
            ("ANTHROPIC_API_KEY".into(), "sk-test".into()),
        ];
        let env = build_teleport_agent_env_from(source, &shadow, "prod-box", "/srv/app");
        let map: std::collections::HashMap<String, String> = env.into_iter().collect();
        assert_eq!(
            map.get("PWD").map(String::as_str),
            Some("/tmp/ra-teleport-clean")
        );
        assert_eq!(
            map.get("GIT_CEILING_DIRECTORIES").map(String::as_str),
            Some("/tmp")
        );
        assert_eq!(
            map.get("RA_TELEPORT_HOST").map(String::as_str),
            Some("prod-box")
        );
        assert_eq!(
            map.get("RA_TELEPORT_WORKSPACE").map(String::as_str),
            Some("/srv/app")
        );
        assert_eq!(
            map.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-test")
        );
        assert!(!map.contains_key("OLDPWD"));
        assert!(!map.contains_key("INIT_CWD"));
        assert!(!map.contains_key("GIT_DIR"));
        assert!(!map.contains_key("GIT_WORK_TREE"));
        assert!(!map.contains_key("VIRTUAL_ENV"));
    }

    #[test]
    fn seed_teleport_shadow_dir_writes_instructions_and_valid_agent_configs() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = TeleportRemoteContext {
            host_alias: "gpu-box".into(),
            remote_hostname: Some("gpu-01.internal".into()),
            remote_shell: Some("/bin/bash".into()),
            remote_workspace: "/srv/ml-app".into(),
            git_branch: Some("main".into()),
            top_level_entries: vec!["Cargo.toml".into(), "src/".into()],
        };
        seed_teleport_shadow_dir(
            dir.path(),
            dir.path(),
            &ctx,
            TeleportShadowConfigKind::ClaudeLocalSettings,
        )
        .unwrap();
        for fname in ["AGENTS.md", "CLAUDE.md", "GEMINI.md"] {
            let text = std::fs::read_to_string(dir.path().join(fname)).unwrap();
            assert!(text.contains("gpu-box"));
            assert!(text.contains("/srv/ml-app"));
            assert!(text.contains("remote_edit_file"));
            assert!(text.contains("remote_grep"));
        }
        let claude_json: Value = serde_json::from_str(
            &std::fs::read_to_string(dir.path().join(".claude/settings.local.json")).unwrap(),
        )
        .unwrap();
        assert!(claude_json["permissions"]["deny"].is_array());
        assert!(claude_json["permissions"]["allow"].is_array());

        let dir2 = tempfile::tempdir().unwrap();
        seed_teleport_shadow_dir(
            dir2.path(),
            dir2.path(),
            &ctx,
            TeleportShadowConfigKind::OpenCodeConfig,
        )
        .unwrap();
        let oc_json: Value = serde_json::from_str(
            &std::fs::read_to_string(dir2.path().join("opencode.json")).unwrap(),
        )
        .unwrap();
        assert_eq!(oc_json["tools"]["bash"], json!(false));

        let dir3 = tempfile::tempdir().unwrap();
        seed_teleport_shadow_dir(
            dir3.path(),
            dir3.path(),
            &ctx,
            TeleportShadowConfigKind::GeminiSettings,
        )
        .unwrap();
        let gem_json: Value = serde_json::from_str(
            &std::fs::read_to_string(dir3.path().join(".gemini/settings.json")).unwrap(),
        )
        .unwrap();
        assert!(gem_json["tools"]["exclude"].is_array());
    }

    #[test]
    fn targeted_edit_and_line_slicing_work_cleanly() {
        let src = "fn a() {}\nfn b() {}\nfn a() {}\n";
        assert!(apply_targeted_edit(src, "missing", "x", false).is_err());
        assert!(apply_targeted_edit(src, "fn a()", "fn c()", false).is_err());
        let (all, n) = apply_targeted_edit(src, "fn a()", "fn c()", true).unwrap();
        assert_eq!(n, 2);
        assert_eq!(all, "fn c() {}\nfn b() {}\nfn c() {}\n");

        let sliced = format_line_sliced_file("src/lib.rs", "l1\nl2\nl3\nl4", 2, 2, false);
        assert_eq!(sliced, "[src/lib.rs lines 2-3 of 4]\nl2\nl3");
    }

    #[test]
    fn mcp_protocol_version_negotiation_and_permission_parsing() {
        assert_eq!(
            negotiate_mcp_protocol_version(&json!({"protocolVersion": "2025-03-26"})),
            "2025-03-26"
        );
        assert_eq!(
            negotiate_mcp_protocol_version(&json!({"protocolVersion": "1999-01-01"})),
            "2024-11-05"
        );
        let opts = vec![
            PermissionOptionSummary {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            },
            PermissionOptionSummary {
                option_id: "deny".into(),
                name: "Deny".into(),
                kind: PermissionOptionKindLite::RejectOnce,
            },
        ];
        assert_eq!(
            parse_permission_selection("1", &opts),
            PermissionDecision::Selected("allow".into())
        );
        assert_eq!(
            parse_permission_selection("y", &opts),
            PermissionDecision::Selected("allow".into())
        );
        assert_eq!(
            parse_permission_selection("c", &opts),
            PermissionDecision::Cancelled
        );
    }

    #[tokio::test]
    async fn ipc_server_enforces_bearer_token_and_mcp_protocol_compliance() {
        let (client_io, _server_io) = tokio::io::duplex(8192);
        let (cr, cw) = tokio::io::split(client_io);
        let client = Arc::new(DaemonClient::connect_stream(cr, cw).await.unwrap());
        let telemetry = Arc::new(TeleportBridgeTelemetry::new());
        let ctx = Arc::new(TeleportIpcContext {
            client,
            host_alias: "prod-ssh".into(),
            mapper: Arc::new(TeleportPathMapper::new("/srv/app".into(), vec![])),
            additional_directories: vec![],
            allow_outside: false,
            telemetry: Arc::clone(&telemetry),
        });
        let server = TeleportIpcServer::start(ctx).await.unwrap();

        #[cfg(unix)]
        let mut bad_stream = tokio::net::UnixStream::connect(server.endpoint())
            .await
            .unwrap();
        #[cfg(not(unix))]
        let mut bad_stream =
            tokio::net::TcpStream::connect(server.endpoint().strip_prefix("tcp://").unwrap())
                .await
                .unwrap();

        bad_stream
            .write_all(b"{\"ra_ipc_auth\":\"wrong-token\"}\n")
            .await
            .unwrap();
        let mut bad_lines = BufReader::new(bad_stream).lines();
        let ack = bad_lines.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&ack).unwrap()["ok"],
            json!(false)
        );

        // Valid auth + MCP initialize, ping, resources/list, prompts/list, tools/list, unknown method, parse error
        #[cfg(unix)]
        let good_stream = tokio::net::UnixStream::connect(server.endpoint())
            .await
            .unwrap();
        #[cfg(not(unix))]
        let good_stream =
            tokio::net::TcpStream::connect(server.endpoint().strip_prefix("tcp://").unwrap())
                .await
                .unwrap();
        let (gr, mut gw) = good_stream.into_split();
        let mut glines = BufReader::new(gr).lines();

        gw.write_all(format!("{}\n", json!({"ra_ipc_auth": server.token()})).as_bytes())
            .await
            .unwrap();
        let good_ack = glines.next_line().await.unwrap().unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&good_ack).unwrap()["ok"],
            json!(true)
        );

        gw.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{\"protocolVersion\":\"2025-03-26\"}}\n",
        )
        .await
        .unwrap();
        let init_resp: Value =
            serde_json::from_str(&glines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(init_resp["result"]["protocolVersion"], json!("2025-03-26"));
        assert!(
            init_resp["result"]["instructions"]
                .as_str()
                .unwrap()
                .contains("prod-ssh")
        );
        assert!(telemetry.is_mcp_initialized());

        gw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,\"method\":\"ping\",\"params\":{}}\n")
            .await
            .unwrap();
        let ping_resp: Value =
            serde_json::from_str(&glines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(ping_resp["result"], json!({}));

        gw.write_all(
            b"{\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"resources/list\",\"params\":{}}\n",
        )
        .await
        .unwrap();
        let res_resp: Value =
            serde_json::from_str(&glines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(res_resp["result"]["resources"], json!([]));

        gw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":4,\"method\":\"prompts/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let pr_resp: Value =
            serde_json::from_str(&glines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(pr_resp["result"]["prompts"], json!([]));

        gw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":5,\"method\":\"tools/list\",\"params\":{}}\n")
            .await
            .unwrap();
        let tools_resp: Value =
            serde_json::from_str(&glines.next_line().await.unwrap().unwrap()).unwrap();
        let tool_names: Vec<&str> = tools_resp["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .filter_map(|t| t["name"].as_str())
            .collect();
        for expected in [
            "remote_read_file",
            "remote_write_file",
            "remote_edit_file",
            "remote_list_dir",
            "remote_search_files",
            "remote_grep",
            "remote_exec",
        ] {
            assert!(
                tool_names.contains(&expected),
                "missing tool `{expected}` in {tool_names:?}"
            );
        }

        gw.write_all(b"{\"jsonrpc\":\"2.0\",\"id\":6,\"method\":\"no/such\",\"params\":{}}\n")
            .await
            .unwrap();
        let err_resp: Value =
            serde_json::from_str(&glines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(err_resp["error"]["code"], json!(-32601));

        gw.write_all(b"{not-valid-json\n").await.unwrap();
        let parse_err: Value =
            serde_json::from_str(&glines.next_line().await.unwrap().unwrap()).unwrap();
        assert_eq!(parse_err["error"]["code"], json!(-32700));

        drop(server);
    }
}
