use crate::config::AgentOverrideConfig;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// Distinguishes native ACP executables from official adapters or custom commands.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum IntegrationKind {
    NativeAcp,
    OfficialAdapter,
    Custom,
}

impl std::fmt::Display for IntegrationKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NativeAcp => f.write_str("native-acp"),
            Self::OfficialAdapter => f.write_str("official-adapter"),
            Self::Custom => f.write_str("custom"),
        }
    }
}

/// Honest compatibility rating for running an agent in `--teleport` mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeleportSupportLevel {
    /// Local built-in tools can be suppressed cleanly and MCP/ACP routes all workspace operations remotely.
    Full,
    /// Works via MCP + ACP + permission guardrails, though some local tools may remain visible to the agent.
    #[default]
    BestEffort,
    /// Agent's built-in local shell/patch tools cannot be cleanly disabled; emit a warning recommending `--auth-mode=local-identity`.
    WarnRecommendLocalIdentity,
}

/// Optional per-agent tool-restriction config seeded into the local teleport shadow directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TeleportShadowConfigKind {
    #[default]
    None,
    /// Seeds `.claude/settings.local.json` denying local Bash/Read/Edit/Write/Glob/Grep and allowing `mcp__remote-workspace__*`.
    ClaudeLocalSettings,
    /// Seeds `opencode.json` disabling local built-in file/shell tools.
    OpenCodeConfig,
    /// Seeds `.gemini/settings.json` excluding conflicting built-in local tools.
    GeminiSettings,
}

/// Teleport-specific launch and guardrail profile for an ACP agent.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct TeleportAgentProfile {
    #[serde(default)]
    pub support: TeleportSupportLevel,
    /// True if the agent genuinely delegates non-MCP fs/terminal permission prompts through ACP client callbacks.
    #[serde(default)]
    pub delegates_acp_fs_terminal: bool,
    /// Extra CLI arguments appended only in `--teleport` mode.
    #[serde(default)]
    pub extra_args: Vec<String>,
    /// Agent-specific local tool-restriction config file seeded inside the shadow directory.
    #[serde(default)]
    pub shadow_config: TeleportShadowConfigKind,
    /// Optional human-readable advisory shown at teleport startup.
    #[serde(default)]
    pub advisory_note: Option<String>,
}

/// Built-in or user-configured ACP agent profile.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCatalogEntry {
    pub id: String,
    pub display_name: String,
    pub integration: IntegrationKind,
    pub command: String,
    pub args: Vec<String>,
    pub env_allowlist: Vec<String>,
    pub npm_package: Option<String>,
    pub login_command: Option<Vec<String>>,
    pub auth_hint: String,
    pub notes: String,
    /// True when the agent can run without prior sign-in (e.g. OpenCode free/local models).
    #[serde(default)]
    pub login_optional: bool,
    /// Teleport-mode tool isolation and compatibility profile.
    #[serde(default)]
    pub teleport: TeleportAgentProfile,
}

/// ACP Registry manifest root (`https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryManifest {
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub agents: Vec<RegistryAgent>,
}

/// Entry describing an agent in an ACP Registry JSON manifest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryAgent {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub version: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub distribution: RegistryDistribution,
}

/// Supported distribution formats in an ACP Registry entry.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryDistribution {
    #[serde(default)]
    pub npx: Option<RegistryNpxDist>,
    #[serde(default)]
    pub binary: BTreeMap<String, RegistryBinaryTarget>,
}

/// `npx` package distribution metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryNpxDist {
    pub package: String,
    #[serde(default)]
    pub args: Vec<String>,
}

/// Platform-specific archive/binary distribution metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryBinaryTarget {
    pub archive: String,
    #[serde(default)]
    pub cmd: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

/// Parse an ACP Registry JSON manifest payload into agent entries.
pub fn parse_registry_manifest(raw_json: &str) -> Result<Vec<RegistryAgent>, serde_json::Error> {
    let parsed: RegistryManifest = serde_json::from_str(raw_json)?;
    Ok(parsed.agents)
}

/// Return the built-in catalog of ACP-compatible coding agents.
#[must_use]
pub fn builtin_agents() -> Vec<AgentCatalogEntry> {
    vec![
        AgentCatalogEntry {
            id: "antigravity".into(),
            display_name: "Google Antigravity".into(),
            integration: IntegrationKind::NativeAcp,
            command: "agy".into(),
            args: vec!["acp".into(), "--stdio".into()],
            env_allowlist: vec![
                "GEMINI_API_KEY".into(),
                "GOOGLE_GEMINI_BASE_URL".into(),
                "AGY_ADC_AUTH".into(),
            ],
            npm_package: None,
            login_command: Some(vec!["agy".into(), "acp".into(), "--login".into()]),
            auth_hint: "Run `agy acp --login` on the host, or configure GEMINI_API_KEY + modelProvider=gemini".into(),
            notes: "Native ACP v1 via `agy acp --stdio` (or `agy_acp_server.par`)".into(),
            login_optional: false,
            teleport: TeleportAgentProfile {
                support: TeleportSupportLevel::BestEffort,
                delegates_acp_fs_terminal: true,
                extra_args: Vec::new(),
                shadow_config: TeleportShadowConfigKind::None,
                advisory_note: Some(
                    "Antigravity relies on ACP delegation + `remote-workspace` MCP under --teleport; use `--auth-mode=local-identity` when remote installation is permitted.".into(),
                ),
            },
        },
        AgentCatalogEntry {
            id: "claude".into(),
            display_name: "Anthropic Claude Code".into(),
            integration: IntegrationKind::OfficialAdapter,
            command: "claude-agent-acp".into(),
            args: vec![],
            env_allowlist: vec![
                "ANTHROPIC_API_KEY".into(),
                "ANTHROPIC_AUTH_TOKEN".into(),
                "CLAUDE_CODE_OAUTH_TOKEN".into(),
            ],
            npm_package: Some("@agentclientprotocol/claude-agent-acp".into()),
            login_command: Some(vec!["claude".into(), "auth".into(), "login".into()]),
            auth_hint: "Run `claude auth login` or set CLAUDE_CODE_OAUTH_TOKEN / ANTHROPIC_API_KEY".into(),
            notes: "Official ACP v1/v2 adapter (@agentclientprotocol/claude-agent-acp)".into(),
            login_optional: false,
            teleport: TeleportAgentProfile {
                support: TeleportSupportLevel::Full,
                delegates_acp_fs_terminal: false,
                extra_args: Vec::new(),
                shadow_config: TeleportShadowConfigKind::ClaudeLocalSettings,
                advisory_note: None,
            },
        },
        AgentCatalogEntry {
            id: "codex".into(),
            display_name: "OpenAI Codex".into(),
            integration: IntegrationKind::OfficialAdapter,
            command: "npx".into(),
            args: vec!["-y".into(), "@agentclientprotocol/codex-acp@2.12.1".into()],
            env_allowlist: vec![
                "CODEX_API_KEY".into(),
                "OPENAI_API_KEY".into(),
                "CODEX_PATH".into(),
                "NO_BROWSER".into(),
            ],
            npm_package: Some("@agentclientprotocol/codex-acp@2.12.1".into()),
            login_command: Some(vec!["codex".into(), "login".into(), "--device-auth".into()]),
            auth_hint: "Run `codex login --device-auth` or set OPENAI_API_KEY / CODEX_API_KEY".into(),
            notes: "Official ACP v1/v2 adapter over `codex app-server` (requires Node.js >=22)".into(),
            login_optional: false,
            teleport: TeleportAgentProfile {
                support: TeleportSupportLevel::WarnRecommendLocalIdentity,
                delegates_acp_fs_terminal: false,
                extra_args: Vec::new(),
                shadow_config: TeleportShadowConfigKind::None,
                advisory_note: Some(
                    "Codex's built-in shell/apply_patch tools cannot be fully disabled in --teleport mode; prefer `--auth-mode=local-identity` (RAM-only credentials on the remote host) for full native remote execution.".into(),
                ),
            },
        },
        AgentCatalogEntry {
            id: "gemini".into(),
            display_name: "Google Gemini CLI".into(),
            integration: IntegrationKind::NativeAcp,
            command: "npx".into(),
            args: vec!["-y".into(), "@google/gemini-cli@0.71.1".into(), "--acp".into()],
            env_allowlist: vec![
                "GEMINI_API_KEY".into(),
                "GOOGLE_CLOUD_PROJECT".into(),
                "GOOGLE_CLOUD_LOCATION".into(),
            ],
            npm_package: Some("@google/gemini-cli@0.71.1".into()),
            login_command: Some(vec!["gemini".into()]),
            auth_hint: "Authenticate with Google Cloud Code Assist / Vertex AI or GEMINI_API_KEY".into(),
            notes: "Native ACP v1 via `gemini --acp` (enterprise/paid API; Google AI Pro/Ultra users use `antigravity`)".into(),
            login_optional: false,
            teleport: TeleportAgentProfile {
                support: TeleportSupportLevel::Full,
                delegates_acp_fs_terminal: false,
                extra_args: Vec::new(),
                shadow_config: TeleportShadowConfigKind::GeminiSettings,
                advisory_note: None,
            },
        },
        AgentCatalogEntry {
            id: "opencode".into(),
            display_name: "OpenCode".into(),
            integration: IntegrationKind::NativeAcp,
            command: "opencode".into(),
            args: vec!["acp".into()],
            env_allowlist: vec!["OPENAI_API_KEY".into(), "ANTHROPIC_API_KEY".into()],
            npm_package: Some("opencode-ai".into()),
            login_command: Some(vec!["opencode".into(), "auth".into(), "login".into()]),
            auth_hint: "Configure provider API key or run `opencode auth login` on the host".into(),
            notes: "Native ACP standalone binary (`opencode acp`)".into(),
            login_optional: true,
            teleport: TeleportAgentProfile {
                support: TeleportSupportLevel::Full,
                delegates_acp_fs_terminal: false,
                extra_args: Vec::new(),
                shadow_config: TeleportShadowConfigKind::OpenCodeConfig,
                advisory_note: None,
            },
        },
        AgentCatalogEntry {
            id: "goose".into(),
            display_name: "Block Goose".into(),
            integration: IntegrationKind::NativeAcp,
            command: "goose".into(),
            args: vec!["acp".into()],
            env_allowlist: vec![
                "OPENAI_API_KEY".into(),
                "ANTHROPIC_API_KEY".into(),
                "GOOGLE_API_KEY".into(),
            ],
            npm_package: None,
            login_command: Some(vec!["goose".into(), "configure".into()]),
            auth_hint: "Run `goose configure` or export provider API keys on the host".into(),
            notes: "Native ACP standalone binary (`goose acp`)".into(),
            login_optional: false,
            teleport: TeleportAgentProfile {
                support: TeleportSupportLevel::BestEffort,
                delegates_acp_fs_terminal: false,
                extra_args: Vec::new(),
                shadow_config: TeleportShadowConfigKind::None,
                advisory_note: Some(
                    "Goose's built-in `developer` extension runs locally unless disabled; local tool requests will be blocked by the teleport guard. Consider `--auth-mode=local-identity` if remote installation is permitted.".into(),
                ),
            },
        },
    ]
}

/// Normalize well-known aliases (`agy` -> `antigravity`, `claude-acp` -> `claude`, etc.).
#[must_use]
pub fn canonical_agent_id(name: &str) -> &str {
    match name {
        "agy" | "antigravity-acp" => "antigravity",
        "claude-acp" | "claude-code" | "claude-agent-acp" => "claude",
        "codex-acp" => "codex",
        "gemini-cli" => "gemini",
        other => other,
    }
}

/// Resolve an agent profile by combining built-ins with user configuration overrides.
pub fn resolve_agent(
    name: &str,
    overrides: &BTreeMap<String, AgentOverrideConfig>,
) -> Option<AgentCatalogEntry> {
    let canonical = canonical_agent_id(name);
    let mut entry = builtin_agents().into_iter().find(|a| a.id == canonical);

    if let Some(ov) = overrides.get(name).or_else(|| overrides.get(canonical)) {
        match &mut entry {
            Some(base) => {
                if let Some(cmd) = &ov.command {
                    base.command = cmd.clone();
                }
                if let Some(args) = &ov.args {
                    base.args = args.clone();
                }
                if let Some(allow) = &ov.env_allowlist {
                    base.env_allowlist = allow.clone();
                }
            }
            None => {
                let cmd = ov.command.clone()?;
                entry = Some(AgentCatalogEntry {
                    id: name.to_string(),
                    display_name: name.to_string(),
                    integration: IntegrationKind::Custom,
                    command: cmd,
                    args: ov.args.clone().unwrap_or_default(),
                    env_allowlist: ov.env_allowlist.clone().unwrap_or_default(),
                    npm_package: None,
                    login_command: None,
                    auth_hint: "Configured custom ACP agent".into(),
                    notes: "User-defined agent in config.toml".into(),
                    login_optional: false,
                    teleport: TeleportAgentProfile::default(),
                });
            }
        }
    }

    entry
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resolves_aliases_and_custom_overrides() {
        let mut overrides = BTreeMap::new();
        overrides.insert(
            "my-agent".to_string(),
            AgentOverrideConfig {
                command: Some("/opt/my-acp".into()),
                args: Some(vec!["--stdio".into()]),
                env_allowlist: None,
            },
        );
        assert_eq!(resolve_agent("agy", &overrides).unwrap().id, "antigravity");
        let custom = resolve_agent("my-agent", &overrides).unwrap();
        assert_eq!(custom.integration, IntegrationKind::Custom);
        assert_eq!(custom.command, "/opt/my-acp");
    }

    #[test]
    fn parses_acp_registry_manifest() {
        let json = r#"{
            "version": "1.0.0",
            "agents": [
                {
                    "id": "codex-acp",
                    "name": "Codex CLI",
                    "version": "2.12.1",
                    "distribution": {
                        "npx": {
                            "package": "@agentclientprotocol/codex-acp@2.12.1",
                            "args": []
                        }
                    }
                }
            ]
        }"#;
        let parsed = parse_registry_manifest(json).expect("valid registry JSON");
        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].id, "codex-acp");
        assert_eq!(
            parsed[0].distribution.npx.as_ref().unwrap().package,
            "@agentclientprotocol/codex-acp@2.12.1"
        );
    }

    #[test]
    fn builtin_agents_expose_teleport_profiles() {
        let overrides = BTreeMap::new();
        let claude = resolve_agent("claude", &overrides).unwrap();
        assert_eq!(claude.teleport.support, TeleportSupportLevel::Full);
        assert_eq!(
            claude.teleport.shadow_config,
            TeleportShadowConfigKind::ClaudeLocalSettings
        );
        let opencode = resolve_agent("opencode", &overrides).unwrap();
        assert_eq!(
            opencode.teleport.shadow_config,
            TeleportShadowConfigKind::OpenCodeConfig
        );
        let gemini = resolve_agent("gemini", &overrides).unwrap();
        assert_eq!(
            gemini.teleport.shadow_config,
            TeleportShadowConfigKind::GeminiSettings
        );
        let codex = resolve_agent("codex", &overrides).unwrap();
        assert_eq!(
            codex.teleport.support,
            TeleportSupportLevel::WarnRecommendLocalIdentity
        );
        assert!(codex.teleport.advisory_note.is_some());
    }
}
