mod common;

use common::render_tui_to_string;
use ra_cli::cli::SecretAction;
use ra_cli::doctor::{AgentDoctorEntry, DoctorReport};
use ra_cli::secrets::{
    InMemorySecretVault, OsKeyringVault, SecretStatusEntry, SecretVault, SecretVaultError,
    known_providers, resolve_provider_spec, run_secret_command,
};
use ra_cli::tui::{TranscriptKind, TuiApp};
use ra_proto::{AttachmentRole, AuthMode, NormalizedSessionEvent, SequencedEvent, SessionStatus};
use secrecy::ExposeSecret;
use uuid::Uuid;

#[test]
fn doctor_report_and_secret_status_json_contracts_serialize_without_secrets() {
    let report = DoctorReport {
        ssh_binary: "/usr/bin/ssh".into(),
        ssh_version: Some("OpenSSH_9.6p1 Ubuntu-3ubuntu13".into()),
        ssh_agent_socket: Some("/tmp/ssh-agent.sock".into()),
        discovered_hosts: 4,
        remote_host: Some("prod-gpu".into()),
        remote_daemon_version: Some("0.1.0".into()),
        remote_linger: Some(true),
        remote_kill_user_processes: Some(false),
        remote_node_version: Some("v22.12.0".into()),
        remote_node_warning: None,
        agent_checks: vec![
            AgentDoctorEntry {
                id: "codex".into(),
                command_found: true,
                resolved_command: Some("/usr/local/bin/codex-acp".into()),
                protocol_version: Some(2),
                authenticated: Some(true),
                auth_summary: Some("Model B local broker ready".into()),
                error: None,
            },
            AgentDoctorEntry {
                id: "claude".into(),
                command_found: false,
                resolved_command: None,
                protocol_version: None,
                authenticated: None,
                auth_summary: None,
                error: Some("not installed on PATH".into()),
            },
        ],
    };

    let json = serde_json::to_string_pretty(&report).unwrap();
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["ssh_binary"], "/usr/bin/ssh");
    assert_eq!(v["discovered_hosts"], 4);
    assert_eq!(v["remote_linger"], true);
    assert_eq!(v["remote_kill_user_processes"], false);
    assert_eq!(v["agent_checks"].as_array().unwrap().len(), 2);

    let entry = SecretStatusEntry {
        provider: "openai".into(),
        env_var: "OPENAI_API_KEY".into(),
        stored_in_keyring: true,
    };
    let s_json = serde_json::to_string(&entry).unwrap();
    assert!(s_json.contains("OPENAI_API_KEY"));
    assert!(s_json.contains("stored_in_keyring"));
}

#[test]
fn secret_command_handles_all_builtin_providers_and_rejects_unknown_provider() {
    let vault = InMemorySecretVault::default();

    for spec in known_providers() {
        let test_val = format!("test-key-for-{}", spec.id);
        vault.set_secret(spec.id, test_val.clone().into()).unwrap();
        assert_eq!(
            vault.get_secret(spec.id).unwrap().unwrap().expose_secret(),
            test_val
        );
        run_secret_command(
            &vault,
            SecretAction::Status {
                provider: Some(spec.id.to_string()),
            },
            true,
        )
        .unwrap();
    }

    // Aliases resolve consistently to canonical provider specs
    assert_eq!(
        resolve_provider_spec("claude-code").unwrap().id,
        "anthropic"
    );
    assert_eq!(resolve_provider_spec("codex-cli").unwrap().id, "openai");

    let err = run_secret_command(
        &vault,
        SecretAction::Status {
            provider: Some("../bad-provider".into()),
        },
        false,
    )
    .unwrap_err();
    assert!(err.downcast_ref::<SecretVaultError>().is_some());

    // Delete all keys via SecretAction::Delete
    for spec in known_providers() {
        run_secret_command(
            &vault,
            SecretAction::Delete {
                provider: spec.id.to_string(),
            },
            false,
        )
        .unwrap();
        assert!(!vault.has_secret(spec.id).unwrap());
    }

    // Construct OsKeyringVault with explicit test service name cleanly
    let _keyring_vault = OsKeyringVault::new();
}

#[test]
fn tui_handles_agent_exited_auth_required_and_zero_exit_signal_states() {
    let sid = Uuid::new_v4();
    let mut app = TuiApp::new(sid, "codex".into(), "host".into(), "/srv/ws".into());
    app.set_role(AttachmentRole::Controller);
    app.set_auth_mode(AuthMode::RemoteStorage);

    app.apply_session_event(&SequencedEvent {
        session_id: sid,
        seq: 1,
        timestamp_ms: 100,
        event: NormalizedSessionEvent::SessionCreated {
            agent_id: "codex".into(),
            upstream_session_id: "up-1".into(),
            cwd: "/srv/ws".into(),
        },
    });
    app.apply_session_event(&SequencedEvent {
        session_id: sid,
        seq: 2,
        timestamp_ms: 200,
        event: NormalizedSessionEvent::AuthRequired {
            message: "Please authenticate via Model A login".into(),
        },
    });
    app.apply_session_event(&SequencedEvent {
        session_id: sid,
        seq: 3,
        timestamp_ms: 300,
        event: NormalizedSessionEvent::AgentExited {
            exit_code: None,
            stderr_tail: "terminated by SIGKILL".into(),
        },
    });
    assert_eq!(app.session_status, SessionStatus::Failed);

    app.push_line(TranscriptKind::Error, "Fatal exit detected");
    let frame = render_tui_to_string(&app, 90, 22);
    assert!(frame.contains("Please authenticate via Model A login"));
    assert!(frame.contains("terminated by SIGKILL"));
    assert!(frame.contains("Fatal exit detected"));
}
