use proptest::prelude::*;
use ra_config::{
    AppConfig, AppPaths, HostConfig, InMemorySecretVault, LocalContext, ProjectConfig, SecretVault,
    canonical_agent_id, parse_registry_manifest, resolve_run_target,
};
use ra_proto::{AcpProtocolPreference, AuthMode, PermissionMode, SshBackendKind};
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;
use std::path::PathBuf;
use tempfile::tempdir;

fn arb_perm() -> impl Strategy<Value = PermissionMode> {
    prop_oneof![
        Just(PermissionMode::Ask),
        Just(PermissionMode::AcceptEdits),
        Just(PermissionMode::Plan),
        Just(PermissionMode::Bypass),
    ]
}

fn arb_proto_pref() -> impl Strategy<Value = AcpProtocolPreference> {
    prop_oneof![
        Just(AcpProtocolPreference::Auto),
        Just(AcpProtocolPreference::V1),
        Just(AcpProtocolPreference::V2),
    ]
}

fn arb_auth_mode() -> impl Strategy<Value = AuthMode> {
    prop_oneof![Just(AuthMode::RemoteStorage), Just(AuthMode::LocalBroker)]
}

fn arb_backend() -> impl Strategy<Value = SshBackendKind> {
    prop_oneof![Just(SshBackendKind::OpenSsh), Just(SshBackendKind::Russh)]
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_app_config_toml_round_trip(
        agent in prop_oneof![Just("antigravity"), Just("claude"), Just("codex"), Just("gemini")],
        perm in arb_perm(),
        proto in arb_proto_pref(),
        auth in arb_auth_mode(),
        backend in arb_backend(),
        replay in 1u64..10_000,
        port in proptest::option::of(1u16..65535),
    ) {
        let dir = tempdir().unwrap();
        let path = dir.path().join("config.toml");

        let mut cfg = AppConfig::default();
        cfg.defaults.agent = agent.into();
        cfg.defaults.permission_mode = perm;
        cfg.defaults.protocol_preference = proto;
        cfg.defaults.auth_mode = auth;
        cfg.defaults.attach_replay_limit = replay;
        cfg.ssh.backend = backend;
        cfg.hosts.insert("dev".into(), HostConfig {
            destination: "u@example.test".into(),
            port,
            identity_file: Some("~/.ssh/id_ed25519".into()),
            default_workspace: Some("~/repo".into()),
        });

        cfg.save(&path).unwrap();
        let back = AppConfig::load(&path).unwrap();
        prop_assert_eq!(back.defaults.agent, agent);
        prop_assert_eq!(back.defaults.permission_mode, perm);
        prop_assert_eq!(back.defaults.protocol_preference, proto);
        prop_assert_eq!(back.defaults.auth_mode, auth);
        prop_assert_eq!(back.defaults.attach_replay_limit, replay);
        prop_assert_eq!(back.ssh.backend, backend);
        prop_assert_eq!(back.hosts["dev"].port, port);
    }

    #[test]
    fn prop_project_config_toml_round_trip(
        preferred in proptest::option::of("[a-z0-9_-]{1,16}"),
        dirs in proptest::collection::vec("[a-zA-Z0-9_./-]{1,20}", 0..5),
        allow_outside in any::<bool>(),
    ) {
        let dir = tempdir().unwrap();
        let cfg = ProjectConfig {
            version: 1,
            preferred_agent: preferred.clone(),
            additional_directories: dirs.clone(),
            allow_read_outside_workspace: allow_outside,
        };
        let encoded = toml::to_string(&cfg).unwrap();
        std::fs::write(dir.path().join(".remote-agents.toml"), encoded).unwrap();

        let loaded = ProjectConfig::load_in_dir(dir.path()).unwrap().unwrap();
        prop_assert_eq!(loaded, cfg);
    }

    #[test]
    fn prop_profile_context_path_never_escapes_state_dir(profile in ".*") {
        let paths = AppPaths {
            config_file: PathBuf::from("/tmp/cfg/config.toml"),
            state_dir: PathBuf::from("/tmp/state"),
            data_dir: PathBuf::from("/tmp/data"),
        };
        let file = paths.context_file(Some(&profile));
        prop_assert_eq!(file.parent().unwrap(), paths.state_dir.as_path());
        let name = file.file_name().unwrap().to_string_lossy();
        prop_assert!(name.starts_with("context"));
        prop_assert!(name.ends_with(".toml"));
        prop_assert!(!name.contains('/'));
        prop_assert!(!name.contains('\\'));
        prop_assert!(!name.contains(".."));
    }

    #[test]
    fn prop_resolve_run_target_precedence_holds_for_arbitrary_axes(
        cli_agent in proptest::option::of(prop_oneof![Just("codex"), Just("claude"), Just("agy")]),
        ctx_agent in proptest::option::of(prop_oneof![Just("gemini"), Just("goose")]),
        cli_ws in proptest::option::of("/[a-z]{1,8}/[a-z]{1,8}"),
        ctx_ws in proptest::option::of("/[a-z]{1,8}/[a-z]{1,8}"),
        perm in proptest::option::of(arb_perm()),
    ) {
        let mut cfg = AppConfig::default();
        cfg.hosts.insert("h1".into(), HostConfig {
            destination: "alice@10.0.0.1".into(),
            port: Some(2222),
            identity_file: None,
            default_workspace: Some("/host/default".into()),
        });
        let ctx = LocalContext {
            agent: ctx_agent.map(str::to_string),
            host: Some("h1".into()),
            workspace: ctx_ws.clone(),
        };

        let resolved = resolve_run_target(
            &cfg,
            &ctx,
            cli_agent,
            None,
            cli_ws.as_deref(),
            perm,
        ).unwrap();

        let expected_agent = cli_agent
            .map(canonical_agent_id)
            .or(ctx_agent)
            .unwrap_or("antigravity");
        prop_assert_eq!(resolved.agent.id, expected_agent);

        let expected_ws = cli_ws
            .or(ctx_ws)
            .unwrap_or_else(|| "/host/default".into());
        prop_assert_eq!(resolved.workspace, expected_ws);
        prop_assert_eq!(resolved.permission_mode, perm.unwrap_or(PermissionMode::Ask));
    }

    #[test]
    fn prop_in_memory_vault_matches_btreemap_model(
        ops in proptest::collection::vec(
            (
                prop_oneof![Just("openai"), Just("anthropic"), Just("gemini")],
                0u8..3,
                "[a-zA-Z0-9_-]{1,24}",
            ),
            1..64,
        )
    ) {
        let vault = InMemorySecretVault::new();
        let mut model: BTreeMap<&str, String> = BTreeMap::new();

        for (provider, op, secret_val) in ops {
            match op {
                0 => {
                    vault.set_secret(provider, SecretString::from(secret_val.clone())).unwrap();
                    model.insert(provider, secret_val);
                }
                1 => {
                    let got = vault.get_secret(provider).unwrap().map(|s| s.expose_secret().to_string());
                    prop_assert_eq!(got.as_ref(), model.get(provider));
                }
                _ => {
                    let removed = vault.delete_secret(provider).unwrap();
                    let model_removed = model.remove(provider).is_some();
                    prop_assert_eq!(removed, model_removed);
                }
            }
            prop_assert_eq!(vault.has_secret(provider).unwrap(), model.contains_key(provider));
        }
    }

    #[test]
    fn prop_registry_manifest_round_trip_preserves_agents(
        ids in proptest::collection::vec("[a-z0-9_-]{1,12}", 0..6),
        pkgs in proptest::collection::vec("@[a-z]+/[a-z0-9-]+", 0..6),
    ) {
        let n = ids.len().min(pkgs.len());
        let agents_json: Vec<serde_json::Value> = (0..n).map(|i| serde_json::json!({
            "id": ids[i],
            "name": format!("Agent {}", ids[i]),
            "distribution": {
                "npx": { "package": pkgs[i], "args": ["--acp"] }
            }
        })).collect();
        let payload = serde_json::json!({ "version": "1.0.0", "agents": agents_json }).to_string();
        let parsed = parse_registry_manifest(&payload).unwrap();
        prop_assert_eq!(parsed.len(), n);
        for i in 0..n {
            prop_assert_eq!(&parsed[i].id, &ids[i]);
            prop_assert_eq!(&parsed[i].distribution.npx.as_ref().unwrap().package, &pkgs[i]);
        }
    }

    #[test]
    fn prop_random_toml_strings_never_panic_parsers(raw in ".*") {
        let _ = toml::from_str::<AppConfig>(&raw);
        let _ = toml::from_str::<ProjectConfig>(&raw);
        let _ = toml::from_str::<LocalContext>(&raw);
        let _ = parse_registry_manifest(&raw);
    }
}
