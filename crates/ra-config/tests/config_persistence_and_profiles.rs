use proptest::prelude::*;
use ra_config::{
    AgentOverrideConfig, AppConfig, AppPaths, ConfigError, HostConfig, IntegrationKind,
    LocalContext, ProjectConfig, StrictHostKeyChecking, builtin_agents, canonical_agent_id,
    known_providers, resolve_agent, resolve_provider_spec, resolve_run_target,
};
use ra_proto::{AcpProtocolPreference, AuthMode, BrokerLlmApi, PermissionMode, SshBackendKind};
use std::collections::{BTreeMap, HashSet};
use tempfile::TempDir;

#[test]
fn app_config_defaults_and_full_stage3_toml_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("nested").join("config.toml");

    // Nonexistent path returns sane default AppConfig
    let def = AppConfig::load(&cfg_path).expect("missing config uses defaults");
    assert_eq!(def.version, 1);
    assert_eq!(def.defaults.permission_mode, PermissionMode::Ask);
    assert_eq!(
        def.defaults.protocol_preference,
        AcpProtocolPreference::Auto
    );
    assert_eq!(def.defaults.auth_mode, AuthMode::RemoteStorage);
    assert_eq!(def.ssh.backend, SshBackendKind::OpenSsh);
    assert_eq!(def.ssh.strict_host_key_checking, StrictHostKeyChecking::Yes);

    let mut cfg = def;
    cfg.defaults.agent = "codex".into();
    cfg.defaults.permission_mode = PermissionMode::AcceptEdits;
    cfg.defaults.protocol_preference = AcpProtocolPreference::V2;
    cfg.defaults.auth_mode = AuthMode::LocalBroker;
    cfg.defaults.attach_replay_limit = 1000;
    cfg.ssh.backend = SshBackendKind::Russh;
    cfg.ssh.strict_host_key_checking = StrictHostKeyChecking::AcceptNew;
    cfg.ssh.connect_timeout_secs = 15;
    cfg.daemon.idle_timeout_secs = 14400;
    cfg.hosts.insert(
        "prod".into(),
        HostConfig {
            destination: "deploy@10.20.30.40".into(),
            port: Some(2222),
            identity_file: Some("~/.ssh/id_ed25519".into()),
            default_workspace: Some("/srv/app".into()),
        },
    );
    cfg.agents.insert(
        "codex".into(),
        AgentOverrideConfig {
            command: Some("/opt/codex-acp".into()),
            args: Some(vec!["--stdio".into()]),
            env_allowlist: Some(vec!["OPENAI_API_KEY".into()]),
        },
    );

    cfg.save(&cfg_path).expect("save config.toml");
    let loaded = AppConfig::load(&cfg_path).expect("reload config.toml");
    assert_eq!(loaded.defaults.agent, "codex");
    assert_eq!(loaded.defaults.permission_mode, PermissionMode::AcceptEdits);
    assert_eq!(
        loaded.defaults.protocol_preference,
        AcpProtocolPreference::V2
    );
    assert_eq!(loaded.defaults.auth_mode, AuthMode::LocalBroker);
    assert_eq!(loaded.defaults.attach_replay_limit, 1000);
    assert_eq!(loaded.ssh.backend, SshBackendKind::Russh);
    assert_eq!(
        loaded.ssh.strict_host_key_checking,
        StrictHostKeyChecking::AcceptNew
    );
    assert_eq!(loaded.hosts["prod"].port, Some(2222));
    assert_eq!(
        loaded.agents["codex"].command.as_deref(),
        Some("/opt/codex-acp")
    );
}

#[test]
fn invalid_toml_files_produce_structured_parse_error_with_path() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("broken.toml");
    std::fs::write(&cfg_path, "version = [unclosed").unwrap();
    let err = AppConfig::load(&cfg_path).unwrap_err();
    match err {
        ConfigError::Parse { path, .. } => {
            assert!(path.contains("broken.toml"));
        }
        other => panic!("expected Parse error, got {other:?}"),
    }

    let proj_dir = tmp.path().join("repo");
    std::fs::create_dir(&proj_dir).unwrap();
    std::fs::write(
        proj_dir.join(".remote-agents.toml"),
        "preferred_agent = 12345",
    )
    .unwrap();
    let err = ProjectConfig::load_in_dir(&proj_dir).unwrap_err();
    assert!(matches!(err, ConfigError::Parse { .. }));
}

#[test]
fn project_config_and_local_context_and_paths_roundtrip() {
    let tmp = TempDir::new().unwrap();
    let ws = tmp.path().join("workspace");
    std::fs::create_dir(&ws).unwrap();

    // Missing .remote-agents.toml yields Ok(None)
    assert!(ProjectConfig::load_in_dir(&ws).unwrap().is_none());

    std::fs::write(
        ws.join(".remote-agents.toml"),
        r#"
version = 1
preferred_agent = "claude"
additional_directories = ["../shared", "/opt/data"]
allow_read_outside_workspace = true
"#,
    )
    .unwrap();

    let proj = ProjectConfig::load_in_dir(&ws).unwrap().unwrap();
    assert_eq!(proj.preferred_agent.as_deref(), Some("claude"));
    assert_eq!(proj.additional_directories, vec!["../shared", "/opt/data"]);
    assert!(proj.allow_read_outside_workspace);

    let cfg_file = tmp.path().join("cfg/config.toml");
    let mut paths = AppPaths::resolve(Some(&cfg_file));
    paths.state_dir = tmp.path().join("state");
    paths.data_dir = tmp.path().join("data");

    assert!(
        paths
            .audit_log_file("host-1")
            .ends_with("host-1/audit.jsonl")
    );
    assert!(paths.worktrees_dir().ends_with("worktrees"));
    assert!(
        paths
            .attachments_dir("h1", "s1")
            .ends_with("h1/attachments/s1")
    );
    assert!(
        paths
            .context_file(Some("work"))
            .ends_with("context-work.toml")
    );
    assert!(paths.context_file(None).ends_with("context.toml"));

    let ctx = LocalContext {
        agent: Some("gemini".into()),
        host: Some("dev".into()),
        workspace: Some("/srv/work".into()),
    };
    ctx.save(&paths).unwrap();
    let loaded_ctx = LocalContext::load(&paths).unwrap();
    assert_eq!(loaded_ctx.agent.as_deref(), Some("gemini"));
    assert_eq!(loaded_ctx.host.as_deref(), Some("dev"));
    assert_eq!(loaded_ctx.workspace.as_deref(), Some("/srv/work"));
}

#[test]
fn builtin_agent_catalog_overrides_and_resolve_run_target_precedence() {
    let agents = builtin_agents();
    assert!(agents.len() >= 5);
    let ids: HashSet<&str> = agents.iter().map(|a| a.id.as_str()).collect();
    for expected in ["antigravity", "claude", "codex", "gemini", "opencode"] {
        assert!(ids.contains(expected), "missing agent {expected}");
    }

    assert_eq!(canonical_agent_id("claude-code"), "claude");
    assert_eq!(canonical_agent_id("codex-acp"), "codex");

    let mut cfg = AppConfig::default();
    cfg.hosts.insert(
        "dev".into(),
        HostConfig {
            destination: "alice@dev.example.com".into(),
            port: Some(2200),
            identity_file: Some("/id/ed25519".into()),
            default_workspace: Some("/home/alice/default".into()),
        },
    );
    cfg.agents.insert(
        "claude".into(),
        AgentOverrideConfig {
            command: Some("/custom/claude-acp".into()),
            args: Some(vec!["--fast".into()]),
            env_allowlist: Some(vec!["ANTHROPIC_API_KEY".into()]),
        },
    );

    let resolved_agent = resolve_agent("claude-code", &cfg.agents).unwrap();
    assert_eq!(resolved_agent.id, "claude");
    assert_eq!(resolved_agent.command, "/custom/claude-acp");
    assert_eq!(resolved_agent.args, vec!["--fast"]);
    assert_eq!(resolved_agent.integration, IntegrationKind::OfficialAdapter);

    // Unknown unconfigured agent resolves to None cleanly
    assert!(resolve_agent("unknown-agent-xyz", &cfg.agents).is_none());

    let ctx = LocalContext {
        agent: Some("gemini".into()),
        host: Some("dev".into()),
        workspace: Some("/from-ctx".into()),
    };
    let target = resolve_run_target(
        &cfg,
        &ctx,
        Some("claude"),
        None,
        Some("/explicit-ws"),
        Some(PermissionMode::Plan),
    )
    .unwrap();
    assert_eq!(target.agent.id, "claude");
    assert_eq!(target.host_alias, "dev");
    assert_eq!(target.ssh_destination, "alice@dev.example.com");
    assert_eq!(target.ssh_port, Some(2200));
    assert_eq!(target.workspace, "/explicit-ws");
    assert_eq!(target.permission_mode, PermissionMode::Plan);

    // Fallback to host default_workspace when context has none
    let empty_ctx = LocalContext::default();
    let target2 = resolve_run_target(&cfg, &empty_ctx, None, Some("dev"), None, None).unwrap();
    assert_eq!(target2.workspace, "/home/alice/default");

    // Missing host returns ConfigError::MissingAxis
    let missing_host = resolve_run_target(&cfg, &empty_ctx, None, None, Some("/x"), None);
    assert!(matches!(
        missing_host,
        Err(ConfigError::MissingAxis {
            axis: "SSH host",
            ..
        })
    ));
}

#[test]
fn provider_specs_cover_openai_anthropic_and_gemini_deterministically() {
    let specs = known_providers();
    assert_eq!(specs.len(), 3);
    let mut seen = BTreeMap::new();
    for s in specs {
        seen.insert(s.id, s.api_type);
        assert!(s.default_upstream_url.starts_with("https://"));
    }
    assert_eq!(seen.get("openai"), Some(&BrokerLlmApi::OpenAi));
    assert_eq!(seen.get("anthropic"), Some(&BrokerLlmApi::Anthropic));
    assert_eq!(seen.get("gemini"), Some(&BrokerLlmApi::Gemini));

    assert_eq!(resolve_provider_spec("claude").unwrap().id, "anthropic");
    assert_eq!(resolve_provider_spec("codex").unwrap().id, "openai");
    assert_eq!(resolve_provider_spec("gemini").unwrap().id, "gemini");
    assert_eq!(resolve_provider_spec("openai").unwrap().id, "openai");
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_host_and_agent_overrides_survive_toml_serialization_unchanged(
        alias in "[a-z][a-z0-9_-]{1,12}",
        user in "[a-z]{2,8}",
        host in "[a-z0-9-]{2,12}\\.example\\.org",
        port in proptest::option::of(1024u16..=65535),
        ws in "/[a-z0-9/_-]{1,24}",
    ) {
        let tmp = TempDir::new().unwrap();
        let path = tmp.path().join("prop.toml");
        let mut cfg = AppConfig::default();
        cfg.hosts.insert(
            alias.clone(),
            HostConfig {
                destination: format!("{user}@{host}"),
                port,
                identity_file: None,
                default_workspace: Some(ws.clone()),
            },
        );
        cfg.save(&path).unwrap();
        let reloaded = AppConfig::load(&path).unwrap();
        let h = &reloaded.hosts[&alias];
        prop_assert_eq!(&h.destination, &format!("{user}@{host}"));
        prop_assert_eq!(h.port, port);
        prop_assert_eq!(h.default_workspace.as_deref(), Some(ws.as_str()));
    }
}
