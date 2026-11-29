use ra_config::{
    AgentOverrideConfig, AppConfig, AppPaths, HostConfig, InMemorySecretVault, LocalContext,
    ProjectConfig, SecretVault, SecretVaultError, builtin_agents, canonical_agent_id,
    ensure_private_dir, known_providers, parse_registry_manifest, remote_daemon_bin_path,
    resolve_agent, resolve_provider_spec, resolve_run_target,
};
use ra_proto::{AcpProtocolPreference, AuthMode, BrokerLlmApi, PermissionMode, SshBackendKind};
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use tempfile::tempdir;

#[test]
fn builtin_catalog_has_all_six_core_agents_with_valid_specs() {
    let agents = builtin_agents();
    let ids: Vec<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    for expected in [
        "antigravity",
        "claude",
        "codex",
        "gemini",
        "opencode",
        "goose",
    ] {
        assert!(
            ids.contains(&expected),
            "missing builtin agent `{expected}`"
        );
    }
    for agent in &agents {
        assert!(!agent.command.is_empty());
        assert!(!agent.display_name.is_empty());
        assert!(!agent.auth_hint.is_empty());
    }
}

#[test]
fn canonical_agent_id_maps_all_known_aliases_and_preserves_unknowns() {
    assert_eq!(canonical_agent_id("agy"), "antigravity");
    assert_eq!(canonical_agent_id("antigravity-acp"), "antigravity");
    assert_eq!(canonical_agent_id("claude-acp"), "claude");
    assert_eq!(canonical_agent_id("claude-code"), "claude");
    assert_eq!(canonical_agent_id("claude-agent-acp"), "claude");
    assert_eq!(canonical_agent_id("codex-acp"), "codex");
    assert_eq!(canonical_agent_id("gemini-cli"), "gemini");
    assert_eq!(canonical_agent_id("custom-bot"), "custom-bot");
}

#[test]
fn resolve_agent_applies_partial_overrides_and_creates_custom_entries() {
    let mut overrides = BTreeMap::new();
    overrides.insert(
        "codex".into(),
        AgentOverrideConfig {
            command: Some("/opt/codex-acp".into()),
            args: None,
            env_allowlist: Some(vec!["CUSTOM_KEY".into()]),
        },
    );
    overrides.insert(
        "local-llm".into(),
        AgentOverrideConfig {
            command: Some("/usr/local/bin/local-acp".into()),
            args: Some(vec!["--stdio".into(), "--fast".into()]),
            env_allowlist: None,
        },
    );
    overrides.insert(
        "incomplete-custom".into(),
        AgentOverrideConfig {
            command: None,
            args: Some(vec!["--flag".into()]),
            env_allowlist: None,
        },
    );

    let codex = resolve_agent("codex-acp", &overrides).unwrap();
    assert_eq!(codex.command, "/opt/codex-acp");
    assert_eq!(
        codex.args,
        vec!["-y", "@agentclientprotocol/codex-acp@2.12.1"]
    );
    assert_eq!(codex.env_allowlist, vec!["CUSTOM_KEY"]);

    let custom = resolve_agent("local-llm", &overrides).unwrap();
    assert_eq!(custom.command, "/usr/local/bin/local-acp");
    assert_eq!(custom.args, vec!["--stdio", "--fast"]);

    assert!(resolve_agent("incomplete-custom", &overrides).is_none());
    assert!(resolve_agent("does-not-exist", &overrides).is_none());
}

#[test]
fn app_config_save_and_load_enforces_private_unix_permissions() {
    let dir = tempdir().unwrap();
    let cfg_path = dir.path().join("nested").join("config.toml");

    let mut cfg = AppConfig::default();
    cfg.defaults.agent = "codex".into();
    cfg.defaults.permission_mode = PermissionMode::AcceptEdits;
    cfg.defaults.protocol_preference = AcpProtocolPreference::V2;
    cfg.defaults.auth_mode = AuthMode::LocalBroker;
    cfg.ssh.backend = SshBackendKind::Russh;
    cfg.hosts.insert(
        "gpu".into(),
        HostConfig {
            destination: "ubuntu@10.1.2.3".into(),
            port: Some(2222),
            identity_file: Some("~/.ssh/id_gpu".into()),
            default_workspace: Some("~/src/model".into()),
        },
    );

    cfg.save(&cfg_path).unwrap();
    assert!(cfg_path.is_file());

    #[cfg(unix)]
    {
        let dir_mode = std::fs::metadata(cfg_path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(dir_mode, 0o700);

        let file_mode = std::fs::metadata(&cfg_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(file_mode, 0o600);
    }

    let loaded = AppConfig::load(&cfg_path).unwrap();
    assert_eq!(loaded.defaults.agent, "codex");
    assert_eq!(loaded.defaults.permission_mode, PermissionMode::AcceptEdits);
    assert_eq!(
        loaded.defaults.protocol_preference,
        AcpProtocolPreference::V2
    );
    assert_eq!(loaded.defaults.auth_mode, AuthMode::LocalBroker);
    assert_eq!(loaded.ssh.backend, SshBackendKind::Russh);
    assert_eq!(loaded.hosts["gpu"].port, Some(2222));

    let missing = AppConfig::load(&dir.path().join("nonexistent.toml")).unwrap();
    assert_eq!(missing.defaults.agent, "antigravity");
    assert_eq!(missing.defaults.auth_mode, AuthMode::RemoteStorage);
}

#[test]
fn app_config_reports_parse_errors_on_corrupt_toml() {
    let dir = tempdir().unwrap();
    let bad = dir.path().join("bad.toml");
    std::fs::write(&bad, "version = \"not-a-number\"\n[broken").unwrap();
    let err = AppConfig::load(&bad).unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("failed parsing TOML"));
}

#[test]
fn project_config_parses_remote_agents_toml_and_handles_missing_and_invalid() {
    let dir = tempdir().unwrap();
    assert!(ProjectConfig::load_in_dir(dir.path()).unwrap().is_none());

    std::fs::write(
        dir.path().join(".remote-agents.toml"),
        "version = 1\npreferred_agent = \"claude\"\nadditional_directories = [\"../shared\", \"/opt/docs\"]\nallow_read_outside_workspace = true\n",
    )
    .unwrap();
    let parsed = ProjectConfig::load_in_dir(dir.path()).unwrap().unwrap();
    assert_eq!(parsed.preferred_agent.as_deref(), Some("claude"));
    assert_eq!(
        parsed.additional_directories,
        vec!["../shared", "/opt/docs"]
    );
    assert!(parsed.allow_read_outside_workspace);

    std::fs::write(dir.path().join(".remote-agents.toml"), "version = [1, 2]").unwrap();
    assert!(ProjectConfig::load_in_dir(dir.path()).is_err());
}

#[test]
fn local_context_save_load_and_profile_sanitization() {
    let dir = tempdir().unwrap();
    let paths = AppPaths {
        config_file: dir.path().join("cfg/config.toml"),
        state_dir: dir.path().join("state"),
        data_dir: dir.path().join("data"),
    };

    let ctx = LocalContext {
        agent: Some("gemini".into()),
        host: Some("devbox".into()),
        workspace: Some("/srv/proj".into()),
    };
    ctx.save(&paths).unwrap();
    let loaded = LocalContext::load(&paths).unwrap();
    assert_eq!(loaded.agent.as_deref(), Some("gemini"));
    assert_eq!(loaded.host.as_deref(), Some("devbox"));
    assert_eq!(loaded.workspace.as_deref(), Some("/srv/proj"));

    let p1 = paths.context_file(Some("work/prod/../evil"));
    assert_eq!(p1.parent().unwrap(), paths.state_dir);
    assert_eq!(
        p1.file_name().unwrap().to_string_lossy(),
        "context-work_prod____evil.toml"
    );
    let p_blank = paths.context_file(Some("   "));
    assert_eq!(
        p_blank.file_name().unwrap().to_string_lossy(),
        "context.toml"
    );
}

#[test]
fn app_paths_stage3_helpers_and_remote_daemon_path() {
    let dir = tempdir().unwrap();
    let paths = AppPaths {
        config_file: dir.path().join("config.toml"),
        state_dir: dir.path().join("state"),
        data_dir: dir.path().join("data"),
    };
    assert_eq!(
        paths.audit_log_file("host42"),
        dir.path().join("state/host42/audit.jsonl")
    );
    assert_eq!(paths.worktrees_dir(), dir.path().join("data/worktrees"));
    assert_eq!(
        paths.attachments_dir("host42", "sess1"),
        dir.path().join("state/host42/attachments/sess1")
    );
    assert!(remote_daemon_bin_path("0.1.0").ends_with("remote-agentsd-0.1.0"));

    let priv_dir = dir.path().join("priv/sub");
    ensure_private_dir(&priv_dir).unwrap();
    #[cfg(unix)]
    assert_eq!(
        std::fs::metadata(&priv_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
}

#[test]
fn resolve_run_target_precedence_and_error_cases() {
    let mut cfg = AppConfig::default();
    cfg.hosts.insert(
        "box1".into(),
        HostConfig {
            destination: "alice@box1.internal".into(),
            port: Some(2200),
            identity_file: Some("/keys/k1".into()),
            default_workspace: Some("/default/ws".into()),
        },
    );
    let ctx = LocalContext {
        agent: Some("claude".into()),
        host: Some("box1".into()),
        workspace: Some("/ctx/ws".into()),
    };

    // CLI overrides beat LocalContext which beats HostConfig/AppConfig defaults.
    let explicit = resolve_run_target(
        &cfg,
        &ctx,
        Some("agy"),
        Some("raw@host"),
        Some("/cli/ws"),
        Some(PermissionMode::Bypass),
    )
    .unwrap();
    assert_eq!(explicit.agent.id, "antigravity");
    assert_eq!(explicit.ssh_destination, "raw@host");
    assert_eq!(explicit.workspace, "/cli/ws");
    assert_eq!(explicit.permission_mode, PermissionMode::Bypass);

    // Fallback to context workspace -> then host default_workspace.
    let ctx_ws = resolve_run_target(&cfg, &ctx, None, None, None, None).unwrap();
    assert_eq!(ctx_ws.workspace, "/ctx/ws");
    assert_eq!(ctx_ws.ssh_port, Some(2200));

    let no_ctx_ws = LocalContext {
        agent: None,
        host: Some("box1".into()),
        workspace: None,
    };
    let host_ws = resolve_run_target(&cfg, &no_ctx_ws, None, None, None, None).unwrap();
    assert_eq!(host_ws.workspace, "/default/ws");
    assert_eq!(host_ws.agent.id, "antigravity");

    // Missing host / missing workspace / unknown agent errors.
    let empty_ctx = LocalContext::default();
    assert!(resolve_run_target(&cfg, &empty_ctx, None, None, None, None).is_err());
    assert!(resolve_run_target(&cfg, &empty_ctx, None, Some("h"), None, None).is_err());
    assert!(resolve_run_target(&cfg, &ctx, Some("bad-agent"), None, None, None).is_err());
}

#[test]
fn registry_manifest_parses_npx_and_binary_distributions() {
    let raw = r#"{
        "version": "1.0.0",
        "agents": [
            {
                "id": "codex-acp",
                "name": "Codex",
                "version": "2.12.1",
                "description": "OpenAI Codex adapter",
                "distribution": {
                    "npx": { "package": "@agentclientprotocol/codex-acp@2.12.1", "args": ["--stdio"] },
                    "binary": {
                        "linux-x86_64": {
                            "archive": "https://cdn.example.test/codex.tar.gz",
                            "cmd": "codex-acp",
                            "sha256": "deadbeef"
                        }
                    }
                }
            }
        ]
    }"#;
    let parsed = parse_registry_manifest(raw).unwrap();
    assert_eq!(parsed.len(), 1);
    assert_eq!(
        parsed[0].distribution.npx.as_ref().unwrap().args,
        vec!["--stdio"]
    );
    assert_eq!(
        parsed[0].distribution.binary["linux-x86_64"]
            .sha256
            .as_deref(),
        Some("deadbeef")
    );

    assert!(parse_registry_manifest("{bad json").is_err());
}

#[test]
fn secret_vault_and_provider_specs_handle_aliases_and_reject_invalid_inputs() {
    let providers = known_providers();
    assert_eq!(providers.len(), 3);
    assert_eq!(
        resolve_provider_spec("codex").unwrap().api_type,
        BrokerLlmApi::OpenAi
    );
    assert_eq!(
        resolve_provider_spec("CLAUDE-ACP").unwrap().api_type,
        BrokerLlmApi::Anthropic
    );
    assert_eq!(
        resolve_provider_spec("antigravity").unwrap().api_type,
        BrokerLlmApi::Gemini
    );

    let vault = InMemorySecretVault::new();
    assert!(matches!(
        vault.set_secret("openai", SecretString::from("   ".to_string())),
        Err(SecretVaultError::EmptySecret)
    ));
    assert!(matches!(
        vault.set_secret("../evil", SecretString::from("sk-123".to_string())),
        Err(SecretVaultError::UnknownProvider(_))
    ));

    vault
        .set_secret(
            "claude",
            SecretString::from("  sk-ant-secret  ".to_string()),
        )
        .unwrap();
    assert_eq!(
        vault
            .get_secret("anthropic")
            .unwrap()
            .unwrap()
            .expose_secret(),
        "sk-ant-secret"
    );
    assert!(!format!("{vault:?}").contains("sk-ant-secret"));
    assert!(vault.delete_secret("anthropic").unwrap());
    assert!(!vault.delete_secret("anthropic").unwrap());
}
