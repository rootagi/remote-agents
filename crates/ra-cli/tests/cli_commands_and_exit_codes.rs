mod common;

use assert_cmd::Command;
use clap::Parser;
use predicates::prelude::*;
use proptest::prelude::*;
use ra_cli::cli::{
    AuthAction, AuthModeArg, Cli, Commands, DaemonAction, HostAction, PermissionArg, ProtocolArg,
    SecretAction, SessionAction, SessionsAction, SshBackendArg, WorktreeAction,
};
use ra_cli::exit_code_for_error;
use ra_cli::secrets::{InMemorySecretVault, SecretVault, run_secret_command};
use ra_config::{ConfigError, SecretVaultError};
use ra_proto::{WireError, WireErrorCode};
use ra_ssh::bootstrap::BootstrapError;
use ra_ssh::{SshError, config::SshConfigError};
use std::path::PathBuf;
use tempfile::TempDir;

fn parse_cli(args: &[&str]) -> Result<Cli, clap::Error> {
    Cli::try_parse_from(args)
}

#[test]
fn cli_parses_all_stage3_start_and_run_flags() {
    let cli = parse_cli(&[
        "remote-agents",
        "--json",
        "--batch",
        "--verbose",
        "--tui",
        "--ssh-backend",
        "russh",
        "start",
        "--agent",
        "codex",
        "--host",
        "prod-box",
        "--workspace",
        "/srv/repo",
        "--add-dir",
        "/srv/shared",
        "--permission",
        "accept-edits",
        "--protocol",
        "v2",
        "--auth-mode",
        "local-broker",
        "--worktree",
        "feat-stage3",
        "--branch",
        "stage3/release",
        "--attach-file",
        "/tmp/diagram.png",
        "--attach-file",
        "/tmp/spec.md",
        "--native-codex",
        "--prompt",
        "audit workspace",
    ])
    .expect("start flags must parse");

    assert!(cli.json);
    assert!(cli.batch);
    assert!(cli.verbose);
    assert!(cli.tui);
    assert!(!cli.no_tui);
    assert_eq!(cli.ssh_backend, Some(SshBackendArg::Russh));

    match cli.command {
        Commands::Start(args) => {
            assert_eq!(args.agent.as_deref(), Some("codex"));
            assert_eq!(args.host.as_deref(), Some("prod-box"));
            assert_eq!(args.workspace.as_deref(), Some("/srv/repo"));
            assert_eq!(args.additional_dirs, vec!["/srv/shared"]);
            assert!(matches!(args.permission, Some(PermissionArg::AcceptEdits)));
            assert!(matches!(args.protocol, Some(ProtocolArg::V2)));
            assert_eq!(args.auth_mode, Some(AuthModeArg::LocalBroker));
            assert_eq!(args.worktree.as_deref(), Some("feat-stage3"));
            assert_eq!(args.branch.as_deref(), Some("stage3/release"));
            assert_eq!(
                args.attach_files,
                vec![
                    PathBuf::from("/tmp/diagram.png"),
                    PathBuf::from("/tmp/spec.md")
                ]
            );
            assert!(args.native_codex);
            assert_eq!(args.prompt.as_deref(), Some("audit workspace"));
        }
        other => panic!("unexpected command: {other:?}"),
    }

    let run_cli = parse_cli(&[
        "remote-agents",
        "--no-tui",
        "--ssh-backend=openssh",
        "run",
        "claude",
        "staging",
        "/app",
        "--auth-mode",
        "remote-storage",
        "--worktree",
        "hotfix",
        "--branch",
        "main",
        "--prompt",
        "check tests",
    ])
    .expect("run flags must parse");

    assert!(run_cli.no_tui);
    assert!(!run_cli.tui);
    assert_eq!(run_cli.ssh_backend, Some(SshBackendArg::OpenSsh));
    match run_cli.command {
        Commands::Run(r) => {
            assert_eq!(r.agent, "claude");
            assert_eq!(r.host, "staging");
            assert_eq!(r.workspace.as_deref(), Some("/app"));
            assert_eq!(r.auth_mode, Some(AuthModeArg::RemoteStorage));
            assert_eq!(r.worktree.as_deref(), Some("hotfix"));
            assert_eq!(r.branch.as_deref(), Some("main"));
            assert_eq!(r.prompt.as_deref(), Some("check tests"));
        }
        other => panic!("unexpected command: {other:?}"),
    }
}

#[test]
fn cli_enforces_conflicting_tui_and_lock_flags() {
    assert!(parse_cli(&["remote-agents", "--tui", "--no-tui", "hosts"]).is_err());
    assert!(
        parse_cli(&[
            "remote-agents",
            "attach",
            "00000000-0000-0000-0000-000000000001",
            "--takeover",
            "--readonly"
        ])
        .is_err()
    );
    assert!(
        parse_cli(&[
            "remote-agents",
            "resume",
            "00000000-0000-0000-0000-000000000001",
            "--takeover",
            "--readonly"
        ])
        .is_err()
    );
}

#[test]
fn cli_parses_secret_worktree_session_daemon_and_host_subcommands() {
    let cli = parse_cli(&["remote-agents", "secret", "set", "openai"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Secret {
            action: SecretAction::Set { ref provider }
        } if provider == "openai"
    ));

    let cli = parse_cli(&["remote-agents", "secret", "status", "anthropic"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Secret {
            action: SecretAction::Status { ref provider }
        } if provider.as_deref() == Some("anthropic")
    ));

    let cli = parse_cli(&["remote-agents", "secret", "delete", "gemini"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Secret {
            action: SecretAction::Delete { ref provider }
        } if provider == "gemini"
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "worktree",
        "create",
        "/srv/repo",
        "--name",
        "iso-1",
        "--branch",
        "feat/iso",
        "--create-branch",
        "--host",
        "h1",
    ])
    .unwrap();
    match cli.command {
        Commands::Worktree {
            action:
                WorktreeAction::Create {
                    repo_path,
                    name,
                    branch,
                    create_branch,
                    host,
                },
        } => {
            assert_eq!(repo_path, "/srv/repo");
            assert_eq!(name.as_deref(), Some("iso-1"));
            assert_eq!(branch.as_deref(), Some("feat/iso"));
            assert!(create_branch);
            assert_eq!(host.as_deref(), Some("h1"));
        }
        other => panic!("unexpected worktree create: {other:?}"),
    }

    let cli = parse_cli(&[
        "remote-agents",
        "worktree",
        "list",
        "/srv/repo",
        "--host",
        "h1",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Worktree {
            action: WorktreeAction::List { .. }
        }
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "worktree",
        "remove",
        "/tmp/wt",
        "--force",
        "--host",
        "h1",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Worktree {
            action: WorktreeAction::Remove { force: true, .. }
        }
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "session",
        "takeover",
        "sess-123",
        "--host",
        "prod",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Session {
            action: SessionAction::Takeover { ref session_id, .. }
        } if session_id == "sess-123"
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "daemon",
        "restart",
        "--force",
        "--host",
        "prod",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Daemon {
            action: DaemonAction::Restart { force: true, .. }
        }
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "host",
        "add",
        "dev",
        "alice@10.0.0.5",
        "--port",
        "2222",
        "--identity",
        "~/.ssh/id_ed25519",
        "--workspace",
        "/home/alice/code",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Host {
            action: HostAction::Add {
                port: Some(2222),
                ..
            }
        }
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "auth",
        "login",
        "--agent",
        "claude",
        "--host",
        "dev",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Auth {
            action: AuthAction::Login { .. }
        }
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "run",
        "claude",
        "dev",
        "--teleport",
        "--no-save-history",
        "--save-history-dir",
        "/tmp/custom-history",
    ])
    .unwrap();
    match cli.command {
        Commands::Run(r) => {
            assert!(r.teleport);
            assert!(r.no_save_history);
            assert_eq!(
                r.save_history_dir,
                Some(PathBuf::from("/tmp/custom-history"))
            );
        }
        other => panic!("unexpected run command: {other:?}"),
    }

    let cli = parse_cli(&["remote-agents", "sessions", "--local", "--host", "quest"]).unwrap();
    assert!(matches!(
        cli.command,
        Commands::Sessions {
            local: true,
            host: Some(ref h),
            action: None,
            ..
        } if h == "quest"
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "sessions",
        "prune",
        "--local",
        "--older-than-days",
        "7",
        "--keep",
        "5",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Sessions {
            action: Some(SessionsAction::Prune {
                local: true,
                older_than_days: Some(7),
                keep: Some(5),
                ..
            }),
            ..
        }
    ));

    let cli = parse_cli(&[
        "remote-agents",
        "session",
        "export",
        "01a272a1",
        "--output",
        "/tmp/out.md",
    ])
    .unwrap();
    assert!(matches!(
        cli.command,
        Commands::Session {
            action: SessionAction::Export {
                ref session_id,
                output: Some(ref p),
            }
        } if session_id == "01a272a1" && p == &PathBuf::from("/tmp/out.md")
    ));
}

#[test]
fn exit_code_for_error_maps_all_typed_categories_cleanly() {
    let generic = anyhow::anyhow!("unexpected boom");
    assert_eq!(exit_code_for_error(&generic), 1);

    let cfg = anyhow::Error::new(ConfigError::UnknownAgent("bad-agent".into()));
    assert_eq!(exit_code_for_error(&cfg), 2);

    let ssh = anyhow::Error::new(SshError::Spawn {
        bin: "ssh".into(),
        source: std::io::Error::new(std::io::ErrorKind::NotFound, "missing ssh"),
    });
    assert_eq!(exit_code_for_error(&ssh), 10);

    let ssh_cfg = anyhow::Error::new(SshConfigError::ResolveFailed {
        target: "bad".into(),
        code: Some(255),
        stderr: "fail".into(),
    });
    assert_eq!(exit_code_for_error(&ssh_cfg), 10);

    let boot = anyhow::Error::new(BootstrapError::RemoteInstall("daemon failed".into()));
    assert_eq!(exit_code_for_error(&boot), 11);

    let vault = anyhow::Error::new(SecretVaultError::EmptySecret);
    assert_eq!(exit_code_for_error(&vault), 12);

    let cases = [
        (WireErrorCode::InvalidRequest, 2_u8),
        (WireErrorCode::Unauthorized, 10_u8),
        (WireErrorCode::AuthRequired, 12_u8),
        (WireErrorCode::WorkspaceMissing, 13_u8),
        (WireErrorCode::WorkspaceBoundaryViolation, 13_u8),
        (WireErrorCode::AgentUnavailable, 14_u8),
        (WireErrorCode::ProtocolMismatch, 14_u8),
        (WireErrorCode::NotFound, 15_u8),
        (WireErrorCode::AgentExited, 15_u8),
        (WireErrorCode::Conflict, 15_u8),
        (WireErrorCode::Internal, 1_u8),
    ];
    for (code, expected) in cases {
        let err = anyhow::Error::new(WireError::new(code, "synthetic"));
        assert_eq!(
            exit_code_for_error(&err),
            expected,
            "unexpected exit code for {code:?}"
        );
    }
}

#[test]
fn secret_command_roundtrip_with_in_memory_vault() {
    let vault = InMemorySecretVault::default();
    vault
        .set_secret("openai", "sk-test-openai-secret".into())
        .unwrap();
    vault
        .set_secret("anthropic", "sk-ant-secret-key".into())
        .unwrap();

    run_secret_command(
        &vault,
        SecretAction::Status {
            provider: Some("openai".into()),
        },
        true,
    )
    .expect("status openai");

    run_secret_command(&vault, SecretAction::Status { provider: None }, false)
        .expect("status all plain");

    run_secret_command(
        &vault,
        SecretAction::Delete {
            provider: "openai".into(),
        },
        true,
    )
    .expect("delete existing openai");
    assert!(vault.get_secret("openai").unwrap().is_none());

    run_secret_command(
        &vault,
        SecretAction::Delete {
            provider: "openai".into(),
        },
        false,
    )
    .expect("delete absent openai should succeed idempotently");
}

#[test]
fn binary_smoke_help_agents_doctor_and_invalid_cli_flags() {
    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");

    Command::cargo_bin("remote-agents")
        .unwrap()
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Universal SSH-based"))
        .stdout(predicate::str::contains("--tui"))
        .stdout(predicate::str::contains("--ssh-backend"));

    Command::cargo_bin("remote-agents")
        .unwrap()
        .args(["--config", cfg_path.to_str().unwrap(), "--json", "agents"])
        .assert()
        .success()
        .stdout(predicate::str::contains("claude"))
        .stdout(predicate::str::contains("codex"))
        .stdout(predicate::str::contains("gemini"));

    Command::cargo_bin("remote-agents")
        .unwrap()
        .env("XDG_STATE_HOME", tmp.path())
        .args(["--config", cfg_path.to_str().unwrap(), "--json", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ssh_binary"))
        .stdout(predicate::str::contains("discovered_hosts"));

    Command::cargo_bin("remote-agents")
        .unwrap()
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--tui",
            "--no-tui",
            "agents",
        ])
        .assert()
        .failure();
}

#[test]
fn local_sessions_list_export_and_prune_cli_roundtrip() {
    use ra_cli::teleport_history::{
        LocalSessionMode, TeleportHistoryParams, TeleportHistoryRecorder,
    };
    use ra_proto::{NormalizedSessionEvent, SequencedEvent};

    let tmp = TempDir::new().unwrap();
    let cfg_path = tmp.path().join("config.toml");
    let state_dir = tmp.path().join("state");
    let history_dir = state_dir.join("remote-agents").join("teleport-sessions");

    let sid = uuid::Uuid::now_v7();
    let rec = TeleportHistoryRecorder::open(TeleportHistoryParams {
        dir: history_dir,
        mode: LocalSessionMode::Teleport,
        session_id: sid,
        upstream_session_id: Some("up-cli-1".into()),
        agent_id: "opencode".into(),
        host_alias: "quest".into(),
        remote_hostname: Some("blackarch".into()),
        workspace: "/home/quest".into(),
        git_branch: Some("main".into()),
        worktree: None,
    })
    .unwrap();
    rec.record_event(&SequencedEvent {
        session_id: sid,
        seq: 1,
        timestamp_ms: 1_700_000_000_000,
        event: NormalizedSessionEvent::UserMessage {
            text: "List remote files".into(),
        },
    });
    rec.record_event(&SequencedEvent {
        session_id: sid,
        seq: 2,
        timestamp_ms: 1_700_000_001_000,
        event: NormalizedSessionEvent::MessageChunk {
            text: "Found Cargo.toml.".into(),
        },
    });
    rec.finalize("user_exit").unwrap();

    Command::cargo_bin("remote-agents")
        .unwrap()
        .env("XDG_STATE_HOME", &state_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
            "sessions",
            "--local",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains(sid.to_string()))
        .stdout(predicate::str::contains("List remote files"));

    let export_out = tmp.path().join("exported.md");
    let prefix = &sid.to_string()[..12];
    Command::cargo_bin("remote-agents")
        .unwrap()
        .env("XDG_STATE_HOME", &state_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "session",
            "export",
            prefix,
            "--output",
            export_out.to_str().unwrap(),
        ])
        .assert()
        .success();
    let exported_md = std::fs::read_to_string(&export_out).unwrap();
    assert!(exported_md.contains("List remote files"));
    assert!(exported_md.contains("Found Cargo.toml."));

    Command::cargo_bin("remote-agents")
        .unwrap()
        .env("XDG_STATE_HOME", &state_dir)
        .args([
            "--config",
            cfg_path.to_str().unwrap(),
            "--json",
            "sessions",
            "prune",
            "--local",
            "--keep",
            "0",
        ])
        .assert()
        .success()
        .stdout(predicate::str::contains("\"sessions_deleted\": 1"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_cli_accepts_arbitrary_worktree_and_branch_tokens(
        wt in "[a-zA-Z0-9][a-zA-Z0-9._/-]{0,24}",
        br in "[a-zA-Z0-9][a-zA-Z0-9._/-]{0,24}",
        prompt in "[a-zA-Z0-9 _.,:/][a-zA-Z0-9 _.,:/-]{0,47}",
    ) {
        let parsed = parse_cli(&[
            "remote-agents",
            "run",
            "codex",
            "dev-host",
            "--worktree",
            &wt,
            "--branch",
            &br,
            "--prompt",
            &prompt,
        ]);
        prop_assert!(parsed.is_ok(), "valid worktree/branch/prompt failed to parse: {parsed:?}");
        let cli = parsed.unwrap();
        match cli.command {
            Commands::Run(run) => {
                prop_assert_eq!(run.worktree.as_deref(), Some(wt.as_str()));
                prop_assert_eq!(run.branch.as_deref(), Some(br.as_str()));
                prop_assert_eq!(run.prompt.as_deref(), Some(prompt.as_str()));
            }
            _ => prop_assert!(false, "expected Run command"),
        }
    }
}
