use crate::client::DaemonClient;
use crate::orchestrator::connect_host_daemon;
use crate::teleport::slice_lines;
use crate::ui::{prompt_permission_decision, render_event};
use anyhow::{Context, bail};
use ra_acp::{
    AcpAgentHandle, AcpLaunchSpec, McpStdioServerSpec, RemoteTerminalExit, RemoteTerminalOutput,
    RemoteWorkspaceBackend,
};
use ra_config::{AgentCatalogEntry, AppConfig};
use ra_proto::{
    AcpProtocolPreference, DaemonRequest, DaemonResponse, NormalizedSessionEvent, PermissionMode,
    SshBackendKind,
};
use ra_ssh::SshBridgeProcess;
use serde::Serialize;
use serde_json::{Value, json};
use std::collections::{BTreeMap, HashMap};
use std::future::Future;
use std::path::{Component, Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

/// Parsed `--mount` specification:
/// - `local:<path>` -> alias `"local"`, host `None`, path `<path>`
/// - `<alias>:local:<path>` -> alias `<alias>`, host `None`, path `<path>`
/// - `<alias>:<host>:<path>` -> alias `<alias>`, host `Some(<host>)`, path `<path>`
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MeshMountSpec {
    pub alias: String,
    pub host: Option<String>,
    pub path: String,
}

impl MeshMountSpec {
    pub fn parse(raw: &str) -> anyhow::Result<Self> {
        let trimmed = raw.trim();
        let Some((alias_raw, rest)) = trimmed.split_once(':') else {
            bail!(
                "invalid --mount `{raw}`: expected `<alias>:<host>:<path>` or `local:<path>` (e.g. `local:.`, `api:staging:/srv/api`)"
            );
        };
        let alias = alias_raw.trim();
        if alias.is_empty()
            || !alias
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        {
            bail!("invalid mount alias `{alias}` in `{raw}` (use ASCII letters, digits, `-`, `_`)");
        }
        if rest.is_empty() {
            bail!("missing host/path in --mount `{raw}`");
        }

        // Shorthand `local:<path>` (also handles Windows paths like `local:C:\src\app`).
        if alias.eq_ignore_ascii_case("local") {
            let path = rest.strip_prefix("local:").unwrap_or(rest).trim();
            if path.is_empty() {
                bail!("missing path in local mount `{raw}`");
            }
            return Ok(Self {
                alias: alias.to_string(),
                host: None,
                path: path.to_string(),
            });
        }

        let Some((host_raw, path_raw)) = rest.split_once(':') else {
            bail!("invalid --mount `{raw}`: expected `<alias>:<host>:<path>` (missing `:<path>`)");
        };
        let host_trimmed = host_raw.trim();
        let path_trimmed = path_raw.trim();
        if host_trimmed.is_empty() || path_trimmed.is_empty() {
            bail!("invalid --mount `{raw}`: host and path must be non-empty");
        }

        let host = if host_trimmed.eq_ignore_ascii_case("local")
            || host_trimmed.eq_ignore_ascii_case("localhost")
        {
            None
        } else {
            Some(host_trimmed.to_string())
        };

        Ok(Self {
            alias: alias.to_string(),
            host,
            path: path_trimmed.to_string(),
        })
    }

    #[must_use]
    pub fn to_cli_arg(&self) -> String {
        match &self.host {
            None => format!("{}:local:{}", self.alias, self.path),
            Some(h) => format!("{}:{h}:{}", self.alias, self.path),
        }
    }
}

pub enum MeshMountTarget {
    Local {
        root: PathBuf,
    },
    Remote {
        host_alias: String,
        workspace: String,
        client: Arc<DaemonClient>,
    },
}

pub struct MeshRouter {
    mounts: BTreeMap<String, MeshMountTarget>,
    primary_alias: String,
    _bridges: std::sync::Mutex<Vec<SshBridgeProcess>>,
}

impl MeshRouter {
    /// Construct a router containing only local mounts (useful in unit tests and local-only meshes).
    pub fn from_local_mounts(mounts: Vec<(String, PathBuf)>) -> anyhow::Result<Self> {
        if mounts.is_empty() {
            bail!("at least one mount is required");
        }
        let primary_alias = mounts[0].0.clone();
        let mut map = BTreeMap::new();
        for (alias, path) in mounts {
            let canon = std::fs::canonicalize(&path).unwrap_or(path);
            map.insert(alias, MeshMountTarget::Local { root: canon });
        }
        Ok(Self {
            mounts: map,
            primary_alias,
            _bridges: std::sync::Mutex::new(Vec::new()),
        })
    }

    /// Connect concurrently to all SSH hosts referenced by `specs` (deduplicating bridges per host)
    /// and resolve every local and remote mount workspace.
    pub async fn connect(
        cfg: &AppConfig,
        specs: &[MeshMountSpec],
        batch: bool,
        ssh_backend: SshBackendKind,
    ) -> anyhow::Result<Self> {
        if specs.is_empty() {
            bail!(
                "at least one `--mount` is required (e.g. `--mount local:. --mount api:host:/srv/api`)"
            );
        }
        let mut seen_aliases = std::collections::HashSet::new();
        let mut unique_hosts = Vec::new();
        for spec in specs {
            if !seen_aliases.insert(spec.alias.clone()) {
                bail!("duplicate mount alias `{}`", spec.alias);
            }
            if let Some(ref h) = spec.host
                && !unique_hosts.contains(h)
            {
                unique_hosts.push(h.clone());
            }
        }

        // Open all remote SSH Mux v3 bridges concurrently.
        let mut connect_futs = Vec::with_capacity(unique_hosts.len());
        for host_alias in unique_hosts {
            connect_futs.push(async move {
                let res = connect_host_daemon(cfg, &host_alias, batch, ssh_backend).await;
                (host_alias, res)
            });
        }
        let connected = futures_util::future::join_all(connect_futs).await;

        let mut clients_by_host: HashMap<String, Arc<DaemonClient>> = HashMap::new();
        let mut bridges = Vec::new();
        for (host_alias, res) in connected {
            let (client, bridge) =
                res.with_context(|| format!("failed connecting mesh host `{host_alias}`"))?;
            clients_by_host.insert(host_alias, Arc::new(client));
            bridges.push(bridge);
        }

        let mut mounts = BTreeMap::new();
        let mut first_remote_alias: Option<String> = None;

        for spec in specs {
            match &spec.host {
                None => {
                    let p = PathBuf::from(&spec.path);
                    let canon = std::fs::canonicalize(&p).with_context(|| {
                        format!(
                            "local mount `{}` path `{}` does not exist",
                            spec.alias, spec.path
                        )
                    })?;
                    if !canon.is_dir() {
                        bail!(
                            "local mount `{}` path `{}` is not a directory",
                            spec.alias,
                            canon.display()
                        );
                    }
                    mounts.insert(spec.alias.clone(), MeshMountTarget::Local { root: canon });
                }
                Some(host_alias) => {
                    let client = Arc::clone(
                        clients_by_host
                            .get(host_alias)
                            .expect("host connected above"),
                    );
                    let DaemonResponse::Workspace(ws) = client
                        .request(DaemonRequest::WorkspaceInspect {
                            path: spec.path.clone(),
                        })
                        .await
                        .with_context(|| {
                            format!(
                                "failed inspecting remote mount `{}` ({host_alias}:{})",
                                spec.alias, spec.path
                            )
                        })?
                    else {
                        bail!("unexpected WorkspaceInspect response for `{}`", spec.alias);
                    };
                    if !ws.exists || !ws.is_dir {
                        bail!(
                            "remote mount `{}` ({host_alias}:{}) does not exist or is not a directory",
                            spec.alias,
                            ws.canonical_path
                        );
                    }
                    if first_remote_alias.is_none() {
                        first_remote_alias = Some(spec.alias.clone());
                    }
                    mounts.insert(
                        spec.alias.clone(),
                        MeshMountTarget::Remote {
                            host_alias: host_alias.clone(),
                            workspace: ws.canonical_path,
                            client,
                        },
                    );
                }
            }
        }

        let primary_alias = first_remote_alias.unwrap_or_else(|| specs[0].alias.clone());
        Ok(Self {
            mounts,
            primary_alias,
            _bridges: std::sync::Mutex::new(bridges),
        })
    }

    #[must_use]
    pub fn primary_alias(&self) -> &str {
        &self.primary_alias
    }

    #[must_use]
    pub fn mount_count(&self) -> usize {
        self.mounts.len()
    }

    #[must_use]
    pub fn has_mount(&self, alias: &str) -> bool {
        self.mounts.contains_key(alias)
    }

    #[must_use]
    pub fn primary_workspace(&self) -> String {
        match self.mounts.get(&self.primary_alias) {
            Some(MeshMountTarget::Local { root }) => root.display().to_string(),
            Some(MeshMountTarget::Remote { workspace, .. }) => workspace.clone(),
            None => ".".to_string(),
        }
    }

    #[must_use]
    pub fn mount_summary_label(&self) -> String {
        self.mounts
            .iter()
            .map(|(alias, target)| match target {
                MeshMountTarget::Local { .. } => format!("{alias}@local"),
                MeshMountTarget::Remote { host_alias, .. } => format!("{alias}@{host_alias}"),
            })
            .collect::<Vec<_>>()
            .join(",")
    }

    #[must_use]
    pub fn mount_entries(&self) -> Vec<(String, String, String, bool)> {
        self.mounts
            .iter()
            .map(|(alias, target)| {
                let is_primary = alias == &self.primary_alias;
                match target {
                    MeshMountTarget::Local { root } => (
                        alias.clone(),
                        "local".to_string(),
                        root.display().to_string(),
                        is_primary,
                    ),
                    MeshMountTarget::Remote {
                        host_alias,
                        workspace,
                        ..
                    } => (
                        alias.clone(),
                        host_alias.clone(),
                        workspace.clone(),
                        is_primary,
                    ),
                }
            })
            .collect()
    }

    #[must_use]
    pub fn primary_remote_client(&self) -> Option<(String, Arc<DaemonClient>)> {
        if let Some(MeshMountTarget::Remote {
            host_alias, client, ..
        }) = self.mounts.get(&self.primary_alias)
        {
            return Some((host_alias.clone(), Arc::clone(client)));
        }
        self.mounts.values().find_map(|target| match target {
            MeshMountTarget::Remote {
                host_alias, client, ..
            } => Some((host_alias.clone(), Arc::clone(client))),
            MeshMountTarget::Local { .. } => None,
        })
    }

    #[must_use]
    pub fn list_mounts(&self) -> Vec<Value> {
        self.mounts
            .iter()
            .map(|(alias, target)| match target {
                MeshMountTarget::Local { root } => json!({
                    "alias": alias,
                    "host": "local",
                    "workspace": root.display().to_string(),
                    "kind": "local",
                }),
                MeshMountTarget::Remote {
                    host_alias,
                    workspace,
                    ..
                } => json!({
                    "alias": alias,
                    "host": host_alias,
                    "workspace": workspace,
                    "kind": "remote",
                }),
            })
            .collect()
    }

    pub async fn read_file(
        &self,
        alias: &str,
        path: &str,
        offset: Option<u64>,
        limit: Option<u64>,
    ) -> Result<String, String> {
        let target = self
            .mounts
            .get(alias)
            .ok_or_else(|| format!("unknown mount alias `{alias}`"))?;
        match target {
            MeshMountTarget::Local { root } => {
                let resolved = resolve_confined_local_path(root, path)?;
                let bytes = tokio::fs::read(&resolved)
                    .await
                    .map_err(|e| format!("failed reading {}: {e}", resolved.display()))?;
                let start = offset.unwrap_or(0) as usize;
                let slice = if start >= bytes.len() {
                    &[][..]
                } else if let Some(lim) = limit {
                    let end = start.saturating_add(lim as usize).min(bytes.len());
                    &bytes[start..end]
                } else {
                    &bytes[start..]
                };
                Ok(String::from_utf8_lossy(slice).into_owned())
            }
            MeshMountTarget::Remote {
                workspace, client, ..
            } => {
                let resp = client
                    .request(DaemonRequest::RemoteFsRead {
                        workspace: workspace.clone(),
                        path: path.to_string(),
                        offset,
                        limit,
                        additional_directories: Vec::new(),
                        allow_outside: false,
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                match resp {
                    DaemonResponse::RemoteFsContent { bytes, .. } => {
                        Ok(String::from_utf8_lossy(&bytes).into_owned())
                    }
                    other => Err(format!("unexpected RemoteFsRead response: {other:?}")),
                }
            }
        }
    }

    pub async fn write_file(
        &self,
        alias: &str,
        path: &str,
        content: &str,
        create_dirs: bool,
    ) -> Result<(), String> {
        let target = self
            .mounts
            .get(alias)
            .ok_or_else(|| format!("unknown mount alias `{alias}`"))?;
        match target {
            MeshMountTarget::Local { root } => {
                let resolved = resolve_confined_local_path(root, path)?;
                if create_dirs && let Some(parent) = resolved.parent() {
                    tokio::fs::create_dir_all(parent)
                        .await
                        .map_err(|e| format!("failed creating parent dirs: {e}"))?;
                }
                tokio::fs::write(&resolved, content.as_bytes())
                    .await
                    .map_err(|e| format!("failed writing {}: {e}", resolved.display()))?;
                Ok(())
            }
            MeshMountTarget::Remote {
                workspace, client, ..
            } => {
                let _ = client
                    .request(DaemonRequest::RemoteFsWrite {
                        workspace: workspace.clone(),
                        path: path.to_string(),
                        bytes: content.as_bytes().to_vec(),
                        create_dirs,
                        additional_directories: Vec::new(),
                    })
                    .await
                    .map_err(|e| e.to_string())?;
                Ok(())
            }
        }
    }

    /// Search files across all mounts in parallel (or a single mount), returning `@alias:path` entries.
    pub async fn search_files(
        &self,
        query: &str,
        mount_filter: Option<&str>,
        limit: usize,
    ) -> Result<Vec<String>, String> {
        let per_mount_limit = limit.clamp(1, 200);
        if let Some(alias) = mount_filter
            && !self.mounts.contains_key(alias)
        {
            return Err(format!("unknown mount alias `{alias}`"));
        }

        let mut futs = Vec::new();
        for (alias, target) in &self.mounts {
            if let Some(filter) = mount_filter
                && alias != filter
            {
                continue;
            }
            let alias_name = alias.clone();
            let q = query.to_string();
            futs.push(async move {
                let matches = match target {
                    MeshMountTarget::Local { root } => {
                        search_local_files(root, &q, per_mount_limit)
                    }
                    MeshMountTarget::Remote {
                        workspace, client, ..
                    } => match client
                        .request(DaemonRequest::RemoteFsSearch {
                            workspace: workspace.clone(),
                            query: q,
                            limit: per_mount_limit,
                        })
                        .await
                    {
                        Ok(DaemonResponse::WorkspaceFileSearchResult { matches }) => {
                            matches.into_iter().map(|m| m.path).collect()
                        }
                        _ => Vec::new(),
                    },
                };
                matches
                    .into_iter()
                    .map(|p| format!("@{alias_name}:{p}"))
                    .collect::<Vec<_>>()
            });
        }

        let results = futures_util::future::join_all(futs).await;
        let mut combined: Vec<String> = results.into_iter().flatten().collect();
        combined.truncate(limit.max(1));
        Ok(combined)
    }

    pub async fn exec_command(
        &self,
        alias: &str,
        command: &str,
        args: Vec<String>,
    ) -> Result<(Option<i32>, String), String> {
        let target = self
            .mounts
            .get(alias)
            .ok_or_else(|| format!("unknown mount alias `{alias}`"))?;
        match target {
            MeshMountTarget::Local { root } => {
                let mut cmd = if args.is_empty() {
                    let mut c = Command::new("sh");
                    c.arg("-lc").arg(command);
                    c
                } else {
                    let mut c = Command::new(command);
                    c.args(&args);
                    c
                };
                let out = cmd
                    .current_dir(root)
                    .output()
                    .await
                    .map_err(|e| format!("failed spawning local command `{command}`: {e}"))?;
                let mut combined = String::from_utf8_lossy(&out.stdout).into_owned();
                let stderr = String::from_utf8_lossy(&out.stderr);
                if !stderr.is_empty() {
                    if !combined.is_empty() && !combined.ends_with('\n') {
                        combined.push('\n');
                    }
                    combined.push_str(&stderr);
                }
                Ok((out.status.code(), combined))
            }
            MeshMountTarget::Remote {
                workspace, client, ..
            } => {
                let (exec_cmd, exec_args) = if args.is_empty() {
                    (
                        "sh".to_string(),
                        vec!["-lc".to_string(), command.to_string()],
                    )
                } else {
                    (command.to_string(), args)
                };
                let DaemonResponse::RemotePtySpawned { pty_id } = client
                    .request(DaemonRequest::RemotePtySpawn {
                        cwd: workspace.clone(),
                        command: exec_cmd,
                        args: exec_args,
                        env: Vec::new(),
                        cols: 120,
                        rows: 40,
                    })
                    .await
                    .map_err(|e| e.to_string())?
                else {
                    return Err("unexpected RemotePtySpawn response".into());
                };
                let DaemonResponse::RemotePtyExit { exit_code, .. } = client
                    .request(DaemonRequest::RemotePtyWait {
                        pty_id,
                        timeout_ms: Some(120_000),
                    })
                    .await
                    .map_err(|e| e.to_string())?
                else {
                    return Err("unexpected RemotePtyWait response".into());
                };
                let output = match client
                    .request(DaemonRequest::RemotePtyOutput { pty_id })
                    .await
                {
                    Ok(DaemonResponse::RemotePtyOutputResult { output, .. }) => output,
                    _ => String::new(),
                };
                let _ = client
                    .request(DaemonRequest::RemotePtyRelease { pty_id })
                    .await;
                Ok((exit_code, output))
            }
        }
    }

    /// Gather grouped unified Git diffs across all mounted hosts in parallel (or a single mount).
    pub async fn multi_host_git_diff(&self, mount_filter: Option<&str>) -> Result<String, String> {
        if let Some(alias) = mount_filter
            && !self.mounts.contains_key(alias)
        {
            return Err(format!("unknown mount alias `{alias}`"));
        }

        let mut futs = Vec::new();
        for (alias, target) in &self.mounts {
            if let Some(filter) = mount_filter
                && alias != filter
            {
                continue;
            }
            let alias_name = alias.clone();
            let header = match target {
                MeshMountTarget::Local { root } => {
                    format!("=== [{alias_name} @ local] {} ===", root.display())
                }
                MeshMountTarget::Remote {
                    host_alias,
                    workspace,
                    ..
                } => format!("=== [{alias_name} @ {host_alias}] {workspace} ==="),
            };
            futs.push(async move {
                let diff_res = self
                    .exec_command(
                        &alias_name,
                        "git status --short && git diff --no-color",
                        Vec::new(),
                    )
                    .await;
                let body = match diff_res {
                    Ok((_, out)) if !out.trim().is_empty() => out,
                    Ok(_) => "(clean)\n".to_string(),
                    Err(err) => format!("(git diff unavailable: {err})\n"),
                };
                format!("{header}\n{body}")
            });
        }

        let sections = futures_util::future::join_all(futs).await;
        Ok(sections.join("\n"))
    }
}

/// ACP `RemoteWorkspaceBackend` adapter routing ACP v1 `fs/*` and `terminal/*` callbacks to the
/// primary mesh mount (while `ra-mesh` MCP handles every mounted machine simultaneously).
struct MeshPrimaryBackend {
    router: Arc<MeshRouter>,
    shadow_root: PathBuf,
    terminals: Mutex<HashMap<String, (Option<i32>, String)>>,
}

impl MeshPrimaryBackend {
    fn map_path(&self, raw: &str) -> (String, String) {
        // Support `@alias:path` syntax even inside standard ACP `fs/*` calls!
        if let Some(rest) = raw.strip_prefix('@')
            && let Some((alias, rel)) = rest.split_once(':')
            && self.router.mounts.contains_key(alias)
        {
            return (alias.to_string(), rel.to_string());
        }
        let p = Path::new(raw);
        let rel = if let Ok(stripped) = p.strip_prefix(&self.shadow_root) {
            stripped.display().to_string()
        } else {
            raw.to_string()
        };
        (self.router.primary_alias().to_string(), rel)
    }
}

impl RemoteWorkspaceBackend for MeshPrimaryBackend {
    fn read_text_file(
        &self,
        path: String,
        line: Option<u32>,
        limit: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        Box::pin(async move {
            let (alias, rel) = self.map_path(&path);
            let text = self.router.read_file(&alias, &rel, None, None).await?;
            Ok(slice_lines(&text, line, limit))
        })
    }

    fn write_text_file(
        &self,
        path: String,
        content: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            let (alias, rel) = self.map_path(&path);
            self.router.write_file(&alias, &rel, &content, true).await
        })
    }

    fn create_terminal(
        &self,
        _cwd: Option<String>,
        command: String,
        args: Vec<String>,
        _env: Vec<(String, String)>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        Box::pin(async move {
            let alias = self.router.primary_alias().to_string();
            let (code, output) = self.router.exec_command(&alias, &command, args).await?;
            let tid = Uuid::new_v4().to_string();
            self.terminals
                .lock()
                .await
                .insert(tid.clone(), (code, output));
            Ok(tid)
        })
    }

    fn terminal_output(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalOutput, String>> + Send + '_>> {
        Box::pin(async move {
            let guard = self.terminals.lock().await;
            let (code, out) = guard
                .get(&terminal_id)
                .cloned()
                .ok_or_else(|| format!("unknown terminal `{terminal_id}`"))?;
            Ok(RemoteTerminalOutput {
                output: out,
                truncated: false,
                exit_code: code,
                signal: None,
            })
        })
    }

    fn wait_for_terminal_exit(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalExit, String>> + Send + '_>> {
        Box::pin(async move {
            let guard = self.terminals.lock().await;
            let (code, _) = guard
                .get(&terminal_id)
                .ok_or_else(|| format!("unknown terminal `{terminal_id}`"))?;
            Ok(RemoteTerminalExit {
                exit_code: *code,
                signal: None,
            })
        })
    }

    fn kill_terminal(
        &self,
        _terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async { Ok(()) })
    }

    fn release_terminal(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            self.terminals.lock().await.remove(&terminal_id);
            Ok(())
        })
    }
}

pub struct MeshRunParams {
    pub agent: AgentCatalogEntry,
    pub mounts: Vec<MeshMountSpec>,
    pub permission_mode: PermissionMode,
    pub protocol_preference: AcpProtocolPreference,
    pub one_shot_prompt: Option<String>,
    pub batch: bool,
    pub json_mode: bool,
    pub use_tui: bool,
    pub inline_mode: bool,
    pub ssh_backend: SshBackendKind,
    pub config_path: Option<PathBuf>,
    pub save_history: bool,
    pub history_dir: PathBuf,
}

/// Launch a Multi-Host Mesh session where one local agent operates concurrently across
/// localhost and multiple remote SSH hosts via the `ra-mesh` MCP server and `Mux v3`.
pub async fn run_mesh_session(cfg: &AppConfig, params: MeshRunParams) -> anyhow::Result<()> {
    let router =
        Arc::new(MeshRouter::connect(cfg, &params.mounts, params.batch, params.ssh_backend).await?);

    let shadow_dir = tempfile::Builder::new()
        .prefix("ra-mesh-")
        .tempdir()
        .context("failed creating local mesh shadow workspace")?;
    let shadow_path = shadow_dir.path().to_path_buf();

    let backend = Arc::new(MeshPrimaryBackend {
        router: Arc::clone(&router),
        shadow_root: shadow_path.clone(),
        terminals: Mutex::new(HashMap::new()),
    });

    let mut mcp_servers = Vec::new();
    if let Ok(exe) = std::env::current_exe() {
        let mut mcp_args = Vec::new();
        if let Some(ref cfg_path) = params.config_path {
            mcp_args.push("--config".to_string());
            mcp_args.push(cfg_path.display().to_string());
        }
        if params.batch {
            mcp_args.push("--batch".to_string());
        }
        mcp_args.push("internal-mesh-mcp-bridge".to_string());
        for spec in &params.mounts {
            mcp_args.push("--mount".to_string());
            mcp_args.push(spec.to_cli_arg());
        }
        mcp_servers.push(McpStdioServerSpec {
            name: "ra-mesh".to_string(),
            command: exe,
            args: mcp_args,
            env: Vec::new(),
        });
    }

    let proto_pref = match params.protocol_preference {
        AcpProtocolPreference::V2 => AcpProtocolPreference::V2,
        _ => AcpProtocolPreference::V1,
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

    let mount_labels: Vec<String> = params
        .mounts
        .iter()
        .map(|m| match &m.host {
            None => format!("{}@local:{}", m.alias, m.path),
            Some(h) => format!("{}@{h}:{}", m.alias, m.path),
        })
        .collect();

    if !params.json_mode && !params.use_tui {
        println!(
            "[mesh] agent `{}` connected to {} mounts: {}",
            params.agent.id,
            mount_labels.len(),
            mount_labels.join(" | ")
        );
    }

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<NormalizedSessionEvent>();
    let handle = Arc::new(
        AcpAgentHandle::spawn_and_start(spec, ev_tx)
            .await
            .with_context(|| {
                format!(
                    "failed starting local agent `{}` in mesh mode",
                    params.agent.command
                )
            })?,
    );
    let mesh_sid = Uuid::now_v7();
    let recorder = crate::teleport_history::open_optional(
        params.save_history,
        crate::teleport_history::TeleportHistoryParams {
            dir: params.history_dir,
            mode: crate::teleport_history::LocalSessionMode::Mesh,
            session_id: mesh_sid,
            upstream_session_id: Some(handle.upstream_session_id.clone()),
            agent_id: params.agent.id.clone(),
            host_alias: router.mount_summary_label(),
            remote_hostname: None,
            workspace: router.primary_workspace(),
            git_branch: None,
            worktree: None,
        },
        params.json_mode,
        "mesh",
    );

    if params.use_tui && !params.json_mode {
        let mount_count = router.mount_count();
        let mount_word = if mount_count == 1 { "mount" } else { "mounts" };
        let mut telemetry = ra_tui::remote_header::RemoteTelemetry::new(
            mesh_sid,
            params.agent.id.clone(),
            router.mount_summary_label(),
            router.primary_workspace(),
        );
        telemetry.execution_badge = Some(format!("Mesh · {mount_count} {mount_word}"));
        telemetry.execution_detail = Some(format!("Mesh ({})", mount_labels.join(", ")));

        let (transport, initial_events) =
            crate::tui::local_agent_transport::LocalAcpTuiTransport::new_mesh(
                cfg.clone(),
                mesh_sid,
                params.agent.id.clone(),
                Arc::clone(&handle),
                ev_rx,
                shadow_dir,
                router,
                recorder.clone(),
            )?;

        let config = ra_tui::bridge::RemoteTuiConfig {
            telemetry,
            initial_events,
            initial_prompt: params.one_shot_prompt,
            initial_attachments: Vec::new(),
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
            "mesh",
        );
        return tui_result;
    }

    let emitter = Arc::new(crate::teleport_history::PlainHistoryEmitter::new(
        recorder.clone(),
    ));
    let handle_ev = Arc::downgrade(&handle);
    let json_mode = params.json_mode;
    let emitter_ev = Arc::clone(&emitter);
    let ev_task = tokio::spawn(async move {
        while let Some(ev) = ev_rx.recv().await {
            let wrapped = emitter_ev
                .wrap_and_record_agent_event(mesh_sid, ev.clone())
                .await;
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
    let mut one_shot_err: Option<anyhow::Error> = None;
    let exit_reason;
    if let Some(prompt_text) = params.one_shot_prompt {
        emitter.record_user_prompt(&prompt_text).await;
        match handle.send_prompt(prompt_text).await {
            Ok(reason) => {
                emitter.record_turn_completed(&reason).await;
                one_shot_stop = Some(reason);
                exit_reason = "one_shot_completed";
            }
            Err(err) => {
                emitter.record_error_notice(&err.to_string()).await;
                exit_reason = "error";
                one_shot_err = Some(err.into());
            }
        }
    } else {
        println!("[mesh] ready (type prompts, `/mounts`, `/diff`, `/cancel`, or `/quit`)");
        let mut stdin = BufReader::new(tokio::io::stdin()).lines();
        loop {
            let line = tokio::select! {
                res = stdin.next_line() => match res {
                    Ok(Some(l)) => l,
                    Ok(None) | Err(_) => {
                        exit_reason = "eof";
                        break;
                    }
                },
                sig = tokio::signal::ctrl_c() => {
                    if sig.is_ok() {
                        exit_reason = "interrupted";
                        handle.cancel();
                        break;
                    }
                    continue;
                }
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
            if trimmed == "/mounts" {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&router.list_mounts()).unwrap_or_default()
                );
                continue;
            }
            if trimmed == "/diff" {
                match router.multi_host_git_diff(None).await {
                    Ok(diff) => println!("{diff}"),
                    Err(err) => eprintln!("[mesh] diff error: {err}"),
                }
                continue;
            }
            emitter.record_user_prompt(trimmed).await;
            match handle.send_prompt(trimmed.to_string()).await {
                Ok(reason) => {
                    tokio::time::sleep(std::time::Duration::from_millis(25)).await;
                    emitter.record_turn_completed(&reason).await;
                    if !params.json_mode {
                        println!("\n[mesh] turn completed ({reason})");
                    }
                }
                Err(err) => {
                    emitter.record_error_notice(&err.to_string()).await;
                    eprintln!("[mesh] prompt error: {err}");
                }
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
        println!("\n[mesh] turn completed ({stop_reason})");
    }
    crate::teleport_history::finalize_and_report(
        recorder.as_deref(),
        exit_reason,
        params.json_mode,
        "mesh",
    );
    if let Some(err) = one_shot_err {
        return Err(err);
    }
    Ok(())
}

/// Built-in stdio JSON-RPC 2.0 MCP server (`ra-mesh`) exposing multi-host file, search, exec, and
/// git-diff tools across every mounted host concurrently.
pub async fn run_internal_mesh_mcp_bridge(
    cfg: &AppConfig,
    mount_specs: &[MeshMountSpec],
    batch: bool,
    ssh_backend: SshBackendKind,
) -> anyhow::Result<()> {
    let router = Arc::new(MeshRouter::connect(cfg, mount_specs, batch, ssh_backend).await?);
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
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let reply = handle_mesh_mcp_request(&router, method, &params).await;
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

pub async fn handle_mesh_mcp_request(
    router: &MeshRouter,
    method: &str,
    params: &Value,
) -> Result<Value, String> {
    match method {
        "initialize" => Ok(json!({
            "protocolVersion": "2024-11-05",
            "capabilities": { "tools": {} },
            "serverInfo": {
                "name": "ra-mesh",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
        "tools/list" => Ok(json!({
            "tools": [
                {
                    "name": "mesh_list_mounts",
                    "description": "List all local and remote SSH workspaces mounted in this Multi-Host Mesh session.",
                    "inputSchema": { "type": "object", "properties": {} }
                },
                {
                    "name": "mesh_read_file",
                    "description": "Read a file from any mounted machine by mount alias.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "mount": { "type": "string" },
                            "path": { "type": "string" },
                            "offset": { "type": "integer" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["mount", "path"]
                    }
                },
                {
                    "name": "mesh_write_file",
                    "description": "Write a file on any mounted machine by mount alias.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "mount": { "type": "string" },
                            "path": { "type": "string" },
                            "content": { "type": "string" },
                            "create_dirs": { "type": "boolean" }
                        },
                        "required": ["mount", "path", "content"]
                    }
                },
                {
                    "name": "mesh_search",
                    "description": "Search file paths across all mounted machines in parallel (returns @alias:path matches).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "query": { "type": "string" },
                            "mount": { "type": "string" },
                            "limit": { "type": "integer" }
                        },
                        "required": ["query"]
                    }
                },
                {
                    "name": "mesh_exec",
                    "description": "Execute a shell command inside a specific mounted workspace.",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "mount": { "type": "string" },
                            "command": { "type": "string" },
                            "args": { "type": "array", "items": { "type": "string" } }
                        },
                        "required": ["mount", "command"]
                    }
                },
                {
                    "name": "mesh_git_diff",
                    "description": "Return a unified git diff grouped by machine across all mounted workspaces (or one mount).",
                    "inputSchema": {
                        "type": "object",
                        "properties": {
                            "mount": { "type": "string" }
                        }
                    }
                }
            ]
        })),
        "tools/call" => {
            let name = params
                .get("name")
                .and_then(Value::as_str)
                .ok_or_else(|| "missing tool name".to_string())?;
            let args = params
                .get("arguments")
                .cloned()
                .unwrap_or_else(|| json!({}));
            match name {
                "mesh_list_mounts" => {
                    let txt = serde_json::to_string_pretty(&router.list_mounts())
                        .unwrap_or_else(|_| "[]".into());
                    Ok(mcp_text(txt))
                }
                "mesh_read_file" => {
                    let mount = req_str(&args, "mount")?;
                    let path = req_str(&args, "path")?;
                    let offset = args.get("offset").and_then(Value::as_u64);
                    let limit = args.get("limit").and_then(Value::as_u64);
                    let text = router.read_file(mount, path, offset, limit).await?;
                    Ok(mcp_text(text))
                }
                "mesh_write_file" => {
                    let mount = req_str(&args, "mount")?;
                    let path = req_str(&args, "path")?;
                    let content = req_str(&args, "content")?;
                    let create_dirs = args
                        .get("create_dirs")
                        .and_then(Value::as_bool)
                        .unwrap_or(true);
                    router.write_file(mount, path, content, create_dirs).await?;
                    Ok(mcp_text(format!("wrote @{mount}:{path}")))
                }
                "mesh_search" => {
                    let query = req_str(&args, "query")?;
                    let mount = args.get("mount").and_then(Value::as_str);
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .map(|n| n as usize)
                        .unwrap_or(50);
                    let matches = router.search_files(query, mount, limit).await?;
                    Ok(mcp_text(matches.join("\n")))
                }
                "mesh_exec" => {
                    let mount = req_str(&args, "mount")?;
                    let command = req_str(&args, "command")?;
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
                    let (code, output) = router.exec_command(mount, command, cmd_args).await?;
                    Ok(mcp_text(format!(
                        "[mount={mount} exit_code={:?}]\n{output}",
                        code
                    )))
                }
                "mesh_git_diff" => {
                    let mount = args.get("mount").and_then(Value::as_str);
                    let diff = router.multi_host_git_diff(mount).await?;
                    Ok(mcp_text(diff))
                }
                other => Err(format!("unknown ra-mesh tool `{other}`")),
            }
        }
        other => Err(format!("unsupported MCP method `{other}`")),
    }
}

fn req_str<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    args.get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| format!("missing string argument `{key}`"))
}

fn mcp_text(text: String) -> Value {
    json!({
        "content": [{ "type": "text", "text": text }]
    })
}

fn resolve_confined_local_path(root: &Path, raw_path: &str) -> Result<PathBuf, String> {
    let candidate = if Path::new(raw_path).is_absolute() {
        PathBuf::from(raw_path)
    } else {
        root.join(raw_path)
    };
    let mut normalized = PathBuf::new();
    for comp in candidate.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    if !normalized.starts_with(root) {
        return Err(format!(
            "path `{raw_path}` escapes mounted workspace root `{}`",
            root.display()
        ));
    }
    Ok(normalized)
}

fn search_local_files(root: &Path, query: &str, limit: usize) -> Vec<String> {
    let q = query.to_ascii_lowercase();
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".git" || name_str == "target" || name_str == "node_modules" {
                continue;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_dir() {
                stack.push(path);
            } else if ft.is_file()
                && let Ok(rel) = path.strip_prefix(root)
            {
                let rel_str = rel.to_string_lossy().replace('\\', "/");
                if q.is_empty() || rel_str.to_ascii_lowercase().contains(&q) {
                    out.push(rel_str);
                    if out.len() >= limit {
                        return out;
                    }
                }
            }
        }
    }
    out.sort();
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn parses_local_remote_and_windows_mount_specs() {
        assert_eq!(
            MeshMountSpec::parse("local:.").unwrap(),
            MeshMountSpec {
                alias: "local".into(),
                host: None,
                path: ".".into(),
            }
        );
        assert_eq!(
            MeshMountSpec::parse("api:staging:/srv/api").unwrap(),
            MeshMountSpec {
                alias: "api".into(),
                host: Some("staging".into()),
                path: "/srv/api".into(),
            }
        );
        assert_eq!(
            MeshMountSpec::parse("web:local:/home/dev/web").unwrap(),
            MeshMountSpec {
                alias: "web".into(),
                host: None,
                path: "/home/dev/web".into(),
            }
        );
        assert_eq!(
            MeshMountSpec::parse(r"local:C:\Users\dev\app").unwrap(),
            MeshMountSpec {
                alias: "local".into(),
                host: None,
                path: r"C:\Users\dev\app".into(),
            }
        );
        assert!(MeshMountSpec::parse("badspec").is_err());
        assert!(MeshMountSpec::parse("bad alias:host:/p").is_err());
        assert!(MeshMountSpec::parse("api:onlyhost").is_err());
    }

    #[tokio::test]
    async fn mesh_router_and_mcp_server_operate_across_multiple_mounts() {
        let tmp = tempdir().unwrap();
        let ui_dir = tmp.path().join("ui");
        let api_dir = tmp.path().join("api");
        std::fs::create_dir_all(&ui_dir).unwrap();
        std::fs::create_dir_all(&api_dir).unwrap();
        std::fs::write(ui_dir.join("app.tsx"), "export const ui = 1;\n").unwrap();
        std::fs::write(api_dir.join("routes.rs"), "pub fn health() {}\n").unwrap();

        let router = MeshRouter::from_local_mounts(vec![
            ("ui".into(), ui_dir.clone()),
            ("api".into(), api_dir.clone()),
        ])
        .unwrap();

        // tools/list advertises all 6 ra-mesh tools
        let listed = handle_mesh_mcp_request(&router, "tools/list", &Value::Null)
            .await
            .unwrap();
        assert_eq!(listed["tools"].as_array().unwrap().len(), 6);

        // Cross-mount parallel search returns @alias:path results from both mounts
        let search = handle_mesh_mcp_request(
            &router,
            "tools/call",
            &json!({ "name": "mesh_search", "arguments": { "query": "" } }),
        )
        .await
        .unwrap();
        let search_txt = search["content"][0]["text"].as_str().unwrap();
        assert!(search_txt.contains("@ui:app.tsx"));
        assert!(search_txt.contains("@api:routes.rs"));

        // Write and read back via MCP tools
        let _ = handle_mesh_mcp_request(
            &router,
            "tools/call",
            &json!({
                "name": "mesh_write_file",
                "arguments": { "mount": "api", "path": "notes/sync.txt", "content": "mesh-ok" }
            }),
        )
        .await
        .unwrap();
        let read = handle_mesh_mcp_request(
            &router,
            "tools/call",
            &json!({
                "name": "mesh_read_file",
                "arguments": { "mount": "api", "path": "notes/sync.txt" }
            }),
        )
        .await
        .unwrap();
        assert_eq!(read["content"][0]["text"].as_str().unwrap(), "mesh-ok");

        // Rejects workspace traversal attempts
        assert!(
            router
                .read_file("api", "../../etc/passwd", None, None)
                .await
                .is_err()
        );
    }
}
