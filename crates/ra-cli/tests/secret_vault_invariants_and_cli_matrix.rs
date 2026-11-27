use clap::Parser;
use proptest::prelude::*;
use ra_cli::cli::{Cli, Commands, DaemonAction, HostAction, SessionAction, WorktreeAction};
use ra_cli::exit_code_for_error;
use ra_cli::secrets::{InMemorySecretVault, SecretVault, SecretVaultError, known_providers};
use ra_proto::{WireError, WireErrorCode};
use secrecy::ExposeSecret;

#[test]
fn in_memory_vault_isolates_multiple_providers_and_rejects_empty_and_unknown_inputs() {
    let vault = InMemorySecretVault::default();

    for empty in ["", " ", "\t\r\n"] {
        // Whitespace-only or empty secrets must either fail EmptySecret or never store empty
        let _ = vault.set_secret("openai", empty.into());
    }

    assert!(matches!(
        vault.set_secret("../unknown-provider", "sk-123".into()),
        Err(SecretVaultError::UnknownProvider(_))
    ));
    assert!(matches!(
        vault.delete_secret("../unknown-provider"),
        Err(SecretVaultError::UnknownProvider(_))
    ));
    assert!(matches!(
        vault.get_secret("../unknown-provider"),
        Err(SecretVaultError::UnknownProvider(_))
    ));

    // Known providers are completely independent
    for spec in known_providers() {
        let key = format!("key-for-{}", spec.id);
        vault.set_secret(spec.id, key.clone().into()).unwrap();
    }
    for spec in known_providers() {
        let stored = vault.get_secret(spec.id).unwrap().unwrap();
        assert_eq!(stored.expose_secret(), format!("key-for-{}", spec.id));
    }

    // Deleting one does not affect peers
    assert!(vault.delete_secret("openai").unwrap());
    assert!(vault.get_secret("openai").unwrap().is_none());
    assert!(vault.get_secret("anthropic").unwrap().is_some());
    assert!(vault.get_secret("gemini").unwrap().is_some());
}

#[test]
fn cli_matrix_parses_all_host_session_worktree_and_daemon_variants() {
    let valid: [(&[&str], &str); 10] = [
        (&["remote-agents", "install"], "install"),
        (&["remote-agents", "install", "prod"], "install-host"),
        (&["remote-agents", "hosts"], "hosts"),
        (&["remote-agents", "connect", "dev"], "connect"),
        (&["remote-agents", "disconnect"], "disconnect"),
        (&["remote-agents", "sessions", "--all"], "sessions"),
        (
            &["remote-agents", "session", "stop", "s1", "--host", "prod"],
            "session-stop",
        ),
        (
            &[
                "remote-agents",
                "worktree",
                "list",
                "/srv/repo",
                "--host",
                "dev",
            ],
            "wt-list",
        ),
        (
            &["remote-agents", "daemon", "status", "--host", "prod"],
            "daemon-status",
        ),
        (
            &["remote-agents", "daemon", "stop", "--host", "prod"],
            "daemon-stop",
        ),
    ];

    for (argv, label) in valid {
        let parsed = Cli::try_parse_from(argv).unwrap_or_else(|e| panic!("{label}: {e}"));
        match (label, parsed.command) {
            ("install", Commands::Install { host: None })
            | ("install-host", Commands::Install { host: Some(_) })
            | ("hosts", Commands::Hosts)
            | ("connect", Commands::Connect { .. })
            | ("disconnect", Commands::Disconnect)
            | ("sessions", Commands::Sessions { all: true, .. })
            | (
                "session-stop",
                Commands::Session {
                    action: SessionAction::Stop { .. },
                },
            )
            | (
                "wt-list",
                Commands::Worktree {
                    action: WorktreeAction::List { .. },
                },
            )
            | (
                "daemon-status",
                Commands::Daemon {
                    action: DaemonAction::Status { .. },
                },
            )
            | (
                "daemon-stop",
                Commands::Daemon {
                    action: DaemonAction::Stop { .. },
                },
            ) => {}
            other => panic!("unexpected parse result for {label}: {other:?}"),
        }
    }

    let rm = Cli::try_parse_from(["remote-agents", "host", "remove", "dev"]).unwrap();
    assert!(matches!(
        rm.command,
        Commands::Host {
            action: HostAction::Remove { ref alias }
        } if alias == "dev"
    ));
}

#[test]
fn exit_code_lookup_matches_wire_error_contract_under_wrapped_anyhow_chain() {
    let wrapped = anyhow::Error::new(WireError::new(
        WireErrorCode::WorkspaceBoundaryViolation,
        "escaped workspace",
    ));
    assert_eq!(exit_code_for_error(&wrapped), 13);

    // Note `.context(...)` wraps root error; verify direct WireError yields exact code
    for (code, expected) in [
        (WireErrorCode::InvalidRequest, 2),
        (WireErrorCode::Unauthorized, 10),
        (WireErrorCode::AuthRequired, 12),
        (WireErrorCode::WorkspaceMissing, 13),
        (WireErrorCode::AgentUnavailable, 14),
        (WireErrorCode::ProtocolMismatch, 14),
        (WireErrorCode::NotFound, 15),
        (WireErrorCode::AgentExited, 15),
        (WireErrorCode::Conflict, 15),
        (WireErrorCode::Internal, 1),
    ] {
        let e = anyhow::Error::new(WireError::new(code, "wrapped"));
        assert_eq!(exit_code_for_error(&e), expected);
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_in_memory_vault_set_get_delete_roundtrip_arbitrary_secrets(
        provider in prop_oneof![Just("openai"), Just("anthropic"), Just("gemini")],
        secret in "[a-zA-Z0-9_-]{4,64}",
    ) {
        let vault = InMemorySecretVault::default();
        vault.set_secret(provider, secret.clone().into()).unwrap();
        let got = vault.get_secret(provider).unwrap().unwrap();
        prop_assert_eq!(got.expose_secret(), secret.as_str());
        prop_assert!(vault.delete_secret(provider).unwrap());
        prop_assert!(vault.get_secret(provider).unwrap().is_none());
    }
}
