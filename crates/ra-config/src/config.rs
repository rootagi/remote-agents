use crate::agents::{AgentCatalogEntry, canonical_agent_id, resolve_agent};
use crate::paths::{AppPaths, ensure_private_dir};
use ra_proto::{AcpProtocolPreference, AuthMode, PermissionMode, SshBackendKind};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum ConfigError {
    #[error("failed reading config file {path}: {source}")]
    Read {
        path: String,
        source: std::io::Error,
    },
    #[error("failed parsing TOML in {path}: {source}")]
    Parse {
        path: String,
        source: toml::de::Error,
    },
    #[error("failed writing config file {path}: {source}")]
    Write {
        path: String,
        source: std::io::Error,
    },
    #[error("failed serializing TOML: {0}")]
    Serialize(#[from] toml::ser::Error),
    #[error("unknown agent '{0}' (run `remote-agents agents` to list supported agents)")]
    UnknownAgent(String),
    #[error("missing {axis}; pass it explicitly or set one with `remote-agents {cmd}`")]
    MissingAxis {
        axis: &'static str,
        cmd: &'static str,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum StrictHostKeyChecking {
    #[default]
    Yes,
    AcceptNew,
}

impl StrictHostKeyChecking {
    #[must_use]
    pub fn as_ssh_arg(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::AcceptNew => "accept-new",
        }
    }
}

/// Default execution topology for `run` and `start`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ExecutionMode {
    /// Persistent agent inside `remote-agentsd` on the SSH host (survives laptop sleep/disconnect).
    #[default]
    Remote,
    /// Teleported agent running locally on the main computer against remote FS/PTY over Mux v3.
    Teleport,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DefaultsConfig {
    pub agent: String,
    pub permission_mode: PermissionMode,
    pub protocol_preference: AcpProtocolPreference,
    pub auth_mode: AuthMode,
    pub attach_replay_limit: u64,
    pub execution_mode: ExecutionMode,
    pub auto_forward_ports: bool,
    pub tui: bool,
    /// Automatically persist local `--teleport` and `mesh` transcripts on the main host.
    pub teleport_save_history: bool,
    /// Optional override directory for saved `--teleport` and `mesh` transcripts (supports `~/`).
    pub teleport_history_dir: Option<String>,
}

impl Default for DefaultsConfig {
    fn default() -> Self {
        Self {
            agent: "antigravity".into(),
            permission_mode: PermissionMode::Ask,
            protocol_preference: AcpProtocolPreference::Auto,
            auth_mode: AuthMode::RemoteStorage,
            attach_replay_limit: 500,
            execution_mode: ExecutionMode::Remote,
            auto_forward_ports: false,
            tui: false,
            teleport_save_history: true,
            teleport_history_dir: None,
        }
    }
}

/// Optional per-workspace configuration loaded from `<workspace>/.remote-agents.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectConfig {
    pub version: u32,
    pub preferred_agent: Option<String>,
    pub additional_directories: Vec<String>,
    pub allow_read_outside_workspace: bool,
}

impl Default for ProjectConfig {
    fn default() -> Self {
        Self {
            version: 1,
            preferred_agent: None,
            additional_directories: Vec::new(),
            allow_read_outside_workspace: false,
        }
    }
}

impl ProjectConfig {
    /// Load `.remote-agents.toml` inside `dir`, returning `Ok(None)` if not present.
    pub fn load_in_dir(dir: &Path) -> Result<Option<Self>, ConfigError> {
        let path = dir.join(".remote-agents.toml");
        if !path.exists() {
            return Ok(None);
        }
        let raw = std::fs::read_to_string(&path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        let parsed = toml::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })?;
        Ok(Some(parsed))
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct SshConfig {
    pub backend: SshBackendKind,
    pub binary: String,
    pub connect_timeout_secs: u64,
    pub server_alive_interval_secs: u64,
    pub server_alive_count_max: u64,
    pub strict_host_key_checking: StrictHostKeyChecking,
}

impl Default for SshConfig {
    fn default() -> Self {
        Self {
            backend: SshBackendKind::OpenSsh,
            binary: "ssh".into(),
            connect_timeout_secs: 15,
            server_alive_interval_secs: 15,
            server_alive_count_max: 3,
            strict_host_key_checking: StrictHostKeyChecking::Yes,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct DaemonConfig {
    pub idle_timeout_secs: u64,
    pub prefer_systemd_user: bool,
    pub env_probe_timeout_secs: u64,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            idle_timeout_secs: 0,
            prefer_systemd_user: true,
            env_probe_timeout_secs: 5,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HostConfig {
    pub destination: String,
    pub port: Option<u16>,
    pub identity_file: Option<String>,
    pub default_workspace: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentOverrideConfig {
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub env_allowlist: Option<Vec<String>>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub version: u32,
    pub defaults: DefaultsConfig,
    pub ssh: SshConfig,
    pub daemon: DaemonConfig,
    pub hosts: BTreeMap<String, HostConfig>,
    pub agents: BTreeMap<String, AgentOverrideConfig>,
    /// Hosts approved by the user for RAM-only `LocalIdentity` credential projection.
    pub trusted_identity_hosts: BTreeSet<String>,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            version: 1,
            defaults: DefaultsConfig::default(),
            ssh: SshConfig::default(),
            daemon: DaemonConfig::default(),
            hosts: BTreeMap::new(),
            agents: BTreeMap::new(),
            trusted_identity_hosts: BTreeSet::new(),
        }
    }
}

impl AppConfig {
    /// Load `config.toml`, returning `AppConfig::default()` when the file does not exist yet.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        if !path.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(path).map_err(|source| ConfigError::Read {
            path: path.display().to_string(),
            source,
        })?;
        toml::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: path.display().to_string(),
            source,
        })
    }

    /// Persist `config.toml` into a `0700` parent directory.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        if let Some(parent) = path.parent() {
            ensure_private_dir(parent).map_err(|source| ConfigError::Write {
                path: parent.display().to_string(),
                source,
            })?;
        }
        let body = toml::to_string_pretty(self)?;
        write_private_file(path, body.as_bytes()).map_err(|source| ConfigError::Write {
            path: path.display().to_string(),
            source,
        })
    }
}

/// Active stateful context persisted between `agent`, `connect`, `workspace`, and `start`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct LocalContext {
    pub agent: Option<String>,
    pub host: Option<String>,
    pub workspace: Option<String>,
}

impl LocalContext {
    /// Load context state from disk (empty defaults if absent).
    pub fn load(paths: &AppPaths) -> Result<Self, ConfigError> {
        let file = paths.context_file(None);
        if !file.exists() {
            return Ok(Self::default());
        }
        let raw = std::fs::read_to_string(&file).map_err(|source| ConfigError::Read {
            path: file.display().to_string(),
            source,
        })?;
        toml::from_str(&raw).map_err(|source| ConfigError::Parse {
            path: file.display().to_string(),
            source,
        })
    }

    /// Save context state to disk with private `0600` permissions.
    pub fn save(&self, paths: &AppPaths) -> Result<(), ConfigError> {
        ensure_private_dir(&paths.state_dir).map_err(|source| ConfigError::Write {
            path: paths.state_dir.display().to_string(),
            source,
        })?;
        let file = paths.context_file(None);
        let body = toml::to_string_pretty(self)?;
        write_private_file(&file, body.as_bytes()).map_err(|source| ConfigError::Write {
            path: file.display().to_string(),
            source,
        })
    }
}

/// Fully resolved `(agent, host, workspace)` triple ready for remote execution.
#[derive(Debug, Clone)]
pub struct ResolvedRunTarget {
    pub agent: AgentCatalogEntry,
    pub host_alias: String,
    pub ssh_destination: String,
    pub ssh_port: Option<u16>,
    pub identity_file: Option<String>,
    pub workspace: String,
    pub permission_mode: PermissionMode,
}

/// Resolve `(agent, host, workspace)` from explicit CLI arguments, context state, and config defaults.
pub fn resolve_run_target(
    config: &AppConfig,
    ctx: &LocalContext,
    agent_arg: Option<&str>,
    host_arg: Option<&str>,
    workspace_arg: Option<&str>,
    permission_override: Option<PermissionMode>,
) -> Result<ResolvedRunTarget, ConfigError> {
    let agent_name = agent_arg
        .map(str::to_owned)
        .or_else(|| ctx.agent.clone())
        .unwrap_or_else(|| config.defaults.agent.clone());

    let agent = resolve_agent(&agent_name, &config.agents)
        .ok_or_else(|| ConfigError::UnknownAgent(agent_name.clone()))?;

    let host_alias = host_arg
        .map(str::to_owned)
        .or_else(|| ctx.host.clone())
        .ok_or(ConfigError::MissingAxis {
            axis: "SSH host",
            cmd: "connect <host>",
        })?;

    let host_cfg = config.hosts.get(&host_alias);
    let ssh_destination = host_cfg
        .map(|h| h.destination.clone())
        .unwrap_or_else(|| host_alias.clone());

    let workspace = workspace_arg
        .map(str::to_owned)
        .or_else(|| ctx.workspace.clone())
        .or_else(|| host_cfg.and_then(|h| h.default_workspace.clone()))
        .ok_or(ConfigError::MissingAxis {
            axis: "workspace path",
            cmd: "workspace <path>",
        })?;

    Ok(ResolvedRunTarget {
        agent: AgentCatalogEntry {
            id: canonical_agent_id(&agent.id).to_string(),
            ..agent
        },
        host_alias,
        ssh_destination,
        ssh_port: host_cfg.and_then(|h| h.port),
        identity_file: host_cfg.and_then(|h| h.identity_file.clone()),
        workspace,
        permission_mode: permission_override.unwrap_or(config.defaults.permission_mode),
    })
}

fn write_private_file(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
        f.flush()
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_three_independent_axes() {
        let mut cfg = AppConfig::default();
        cfg.hosts.insert(
            "devbox".into(),
            HostConfig {
                destination: "alice@10.0.0.5".into(),
                port: Some(2222),
                identity_file: None,
                default_workspace: Some("~/proj".into()),
            },
        );
        let ctx = LocalContext {
            agent: Some("claude".into()),
            host: Some("devbox".into()),
            workspace: None,
        };
        let resolved = resolve_run_target(&cfg, &ctx, None, None, None, None).unwrap();
        assert_eq!(resolved.agent.id, "claude");
        assert_eq!(resolved.ssh_destination, "alice@10.0.0.5");
        assert_eq!(resolved.ssh_port, Some(2222));
        assert_eq!(resolved.workspace, "~/proj");
    }

    #[test]
    fn defaults_tui_is_false_by_default_and_parses_from_toml() {
        let def = AppConfig::default();
        assert!(!def.defaults.tui);

        let parsed: AppConfig = toml::from_str(
            r#"
            [defaults]
            tui = true
            "#,
        )
        .expect("parse config with defaults.tui");
        assert!(parsed.defaults.tui);
        assert!(parsed.defaults.teleport_save_history);
        assert_eq!(parsed.defaults.teleport_history_dir, None);

        let custom: AppConfig = toml::from_str(
            r#"
            [defaults]
            teleport_save_history = false
            teleport_history_dir = "~/custom-teleport-logs"
            "#,
        )
        .expect("parse config with teleport history overrides");
        assert!(!custom.defaults.teleport_save_history);
        assert_eq!(
            custom.defaults.teleport_history_dir.as_deref(),
            Some("~/custom-teleport-logs")
        );
    }
}
