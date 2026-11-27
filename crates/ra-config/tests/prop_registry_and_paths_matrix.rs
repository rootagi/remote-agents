use proptest::prelude::*;
use ra_config::{
    AppConfig, AppPaths, ConfigError, ProjectConfig, SecretVault, SecretVaultError,
    canonical_agent_id, known_providers, parse_registry_manifest, resolve_provider_spec,
};
use ra_proto::BrokerLlmApi;
use secrecy::ExposeSecret;
use std::path::Path;
use tempfile::TempDir;

#[test]
fn parse_registry_manifest_decodes_npx_and_platform_binary_distributions() {
    let sample_manifest = r#"{
        "version": "1.0.0",
        "agents": [
            {
                "id": "codex-acp",
                "name": "Codex ACP Adapter",
                "version": "0.10.2",
                "description": "OpenAI Codex adapter",
                "distribution": {
                    "npx": {
                        "package": "@zed-industries/codex-acp",
                        "args": ["--acp"]
                    },
                    "binary": {
                        "linux-x86_64": {
                            "archive": "https://github.com/zed-industries/codex-acp/releases/download/v0.10.2/codex-linux-x86_64.tar.gz",
                            "cmd": "codex-acp",
                            "sha256": "deadbeef"
                        },
                        "linux-aarch64": {
                            "archive": "https://github.com/zed-industries/codex-acp/releases/download/v0.10.2/codex-linux-aarch64.tar.gz",
                            "cmd": "codex-acp"
                        }
                    }
                }
            },
            {
                "id": "gemini",
                "name": "Gemini CLI",
                "distribution": {}
            }
        ]
    }"#;

    let agents = parse_registry_manifest(sample_manifest).expect("valid ACP registry JSON");
    assert_eq!(agents.len(), 2);

    let codex = &agents[0];
    assert_eq!(codex.id, "codex-acp");
    assert_eq!(codex.name, "Codex ACP Adapter");
    assert_eq!(codex.version.as_deref(), Some("0.10.2"));
    let npx = codex.distribution.npx.as_ref().expect("npx dist");
    assert_eq!(npx.package, "@zed-industries/codex-acp");
    assert_eq!(npx.args, vec!["--acp"]);
    let x86 = &codex.distribution.binary["linux-x86_64"];
    assert_eq!(x86.cmd.as_deref(), Some("codex-acp"));
    assert_eq!(x86.sha256.as_deref(), Some("deadbeef"));

    let gemini = &agents[1];
    assert!(gemini.distribution.npx.is_none());
    assert!(gemini.distribution.binary.is_empty());
}

#[test]
fn parse_registry_manifest_rejects_malformed_json() {
    assert!(parse_registry_manifest("not json").is_err());
    assert!(parse_registry_manifest(r#"{"agents": "wrong"}"#).is_err());
}

#[test]
fn canonical_agent_id_and_resolve_provider_spec_alias_matrix() {
    let agent_aliases = [
        ("antigravity", "antigravity"),
        ("agy", "antigravity"),
        ("claude", "claude"),
        ("claude-code", "claude"),
        ("codex", "codex"),
        ("codex-acp", "codex"),
        ("gemini", "gemini"),
        ("gemini-cli", "gemini"),
        ("opencode", "opencode"),
    ];
    for (alias, canonical) in agent_aliases {
        assert_eq!(canonical_agent_id(alias), canonical, "alias={alias}");
    }

    let provider_aliases = [
        ("openai", BrokerLlmApi::OpenAi),
        ("codex", BrokerLlmApi::OpenAi),
        ("anthropic", BrokerLlmApi::Anthropic),
        ("claude", BrokerLlmApi::Anthropic),
        ("claude-code", BrokerLlmApi::Anthropic),
        ("gemini", BrokerLlmApi::Gemini),
        ("gemini-cli", BrokerLlmApi::Gemini),
    ];
    for (alias, expected_api) in provider_aliases {
        let spec = resolve_provider_spec(alias).expect("resolved provider");
        assert_eq!(spec.api_type, expected_api, "alias={alias}");
    }
    assert!(resolve_provider_spec("unknown-provider-xyz").is_none());

    for spec in known_providers() {
        assert!(!spec.id.is_empty());
        assert!(!spec.default_upstream_url.is_empty());
        assert!(!spec.api_key_env.is_empty());
        assert!(!spec.base_url_env.is_empty());
    }
}

#[test]
fn partial_toml_configurations_inherit_safe_defaults_cleanly() {
    let tmp = TempDir::new().unwrap();
    let minimal = tmp.path().join("minimal.toml");
    std::fs::write(&minimal, "[defaults]\nagent = \"gemini\"\n").unwrap();

    let cfg = AppConfig::load(&minimal).expect("partial TOML loads defaults");
    assert_eq!(cfg.version, 1);
    assert_eq!(cfg.defaults.agent, "gemini");
    assert_eq!(cfg.defaults.attach_replay_limit, 500);
    assert_eq!(cfg.ssh.connect_timeout_secs, 15);
    assert_eq!(cfg.ssh.server_alive_interval_secs, 15);
    assert_eq!(cfg.ssh.server_alive_count_max, 3);
    assert_eq!(cfg.daemon.idle_timeout_secs, 0);

    let proj_dir = tmp.path().join("proj");
    std::fs::create_dir(&proj_dir).unwrap();
    std::fs::write(
        proj_dir.join(".remote-agents.toml"),
        "preferred_agent = \"codex\"\n",
    )
    .unwrap();
    let proj = ProjectConfig::load_in_dir(&proj_dir).unwrap().unwrap();
    assert_eq!(proj.version, 1);
    assert_eq!(proj.preferred_agent.as_deref(), Some("codex"));
    assert!(!proj.allow_read_outside_workspace);
    assert!(proj.additional_directories.is_empty());
}

#[test]
fn secret_vault_trait_in_memory_validation_rejects_empty_and_unknown_providers() {
    let vault = ra_config::InMemorySecretVault::default();

    assert!(matches!(
        vault.set_secret("openai", "".into()),
        Err(SecretVaultError::EmptySecret)
    ));
    assert!(matches!(
        vault.set_secret("   \t\n ", "abc".into()),
        Err(SecretVaultError::UnknownProvider(_)) | Err(SecretVaultError::EmptySecret)
    ));

    // Overwriting existing secret replaces cleanly
    vault.set_secret("openai", "sk-first".into()).unwrap();
    vault.set_secret("openai", "sk-second".into()).unwrap();
    let sec = vault.get_secret("openai").unwrap().unwrap();
    assert_eq!(sec.expose_secret(), "sk-second");
    assert!(vault.has_secret("openai").unwrap());
}

#[test]
fn app_paths_explicit_config_override_anchors_state_and_data_subpaths() {
    let override_cfg = Path::new("/tmp/custom-ra-dir/config.toml");
    let paths = AppPaths::resolve(Some(override_cfg));
    assert_eq!(paths.config_file, override_cfg);
    assert!(paths.context_file(None).ends_with("context.toml"));
    assert!(
        paths
            .context_file(Some("team-a"))
            .ends_with("context-team-a.toml")
    );

    let display = ConfigError::MissingAxis {
        axis: "workspace",
        cmd: "workspace <path>",
    }
    .to_string();
    assert!(display.contains("workspace"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_project_config_additional_dirs_and_agent_roundtrip(
        dirs in proptest::collection::vec("[a-z0-9_./-]{1,20}", 0..6),
        allow_outside in any::<bool>(),
        agent in prop_oneof![Just("claude"), Just("codex"), Just("gemini"), Just("opencode")],
    ) {
        let tmp = TempDir::new().unwrap();
        let proj = ProjectConfig {
            version: 1,
            preferred_agent: Some(agent.into()),
            additional_directories: dirs.clone(),
            allow_read_outside_workspace: allow_outside,
        };
        let toml_text = toml::to_string_pretty(&proj).unwrap();
        std::fs::write(tmp.path().join(".remote-agents.toml"), toml_text).unwrap();
        let loaded = ProjectConfig::load_in_dir(tmp.path()).unwrap().unwrap();
        prop_assert_eq!(loaded, proj);
    }
}
