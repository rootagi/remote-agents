mod common;

use common::{TestDaemonHarness, make_temp_dir, python_available};
use ra_daemon::audit::{AuditLog, redact_secret_tokens};
use ra_daemon::workspace::{inspect_workspace, is_within_roots};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuditAction, AuthMode, DaemonRequest, DaemonResponse,
    PermissionMode, WorktreeSpec,
};
use std::os::unix::fs::{PermissionsExt, symlink};
use uuid::Uuid;

#[test]
fn audit_log_enforces_0600_permissions_redacts_secrets_and_rotates_on_max_bytes() {
    let dir = make_temp_dir("audit_unit");
    let log_path = dir.join("audit.jsonl");

    let log = AuditLog::open_with_max_bytes(log_path.clone(), "host-unit".into(), 1000, 1200)
        .expect("open audit log");
    assert_eq!(log.path(), log_path);

    let sid = Uuid::now_v7();
    log.record(
        "client-1",
        AuditAction::SessionCreate,
        Some(sid),
        "token=sk-proj-TOPSECRET1234567890abcd bearer=Bearer supersecret987654321",
    )
    .unwrap();
    log.record(
        "client-1",
        AuditAction::BrokerRegister,
        Some(sid),
        "x-api-key: sk-ant-api03-secretsecretsecret key=AIzaSyDummyGoogleKey123456789012",
    )
    .unwrap();

    let mode = std::fs::metadata(&log_path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "audit log MUST stay owner-only 0600");

    let raw = std::fs::read_to_string(&log_path).unwrap();
    assert!(!raw.contains("TOPSECRET1234567890abcd"));
    assert!(!raw.contains("supersecret987654321"));
    assert!(!raw.contains("sk-ant-api03-secretsecretsecret"));
    assert!(!raw.contains("AIzaSyDummyGoogleKey123456789012"));

    let entries = log.read_entries().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].action, AuditAction::SessionCreate);
    assert_eq!(entries[1].action, AuditAction::BrokerRegister);

    // Emit enough entries to force size-based rotation into audit.jsonl.1
    for i in 0..25 {
        log.record(
            &format!("client-{i}"),
            AuditAction::PermissionDecision,
            Some(sid),
            format!("decision=allow_once iteration={i} padding=aaaaaaaaaaaaaaaaaaaaaaaaaaaa"),
        )
        .unwrap();
    }

    let rotated = dir.join("audit.jsonl.1");
    assert!(
        rotated.exists(),
        "expected rotated audit.jsonl.1 backup file"
    );
    let rot_mode = std::fs::metadata(&rotated).unwrap().permissions().mode() & 0o777;
    assert_eq!(rot_mode, 0o600);
    assert!(!log.read_entries().unwrap().is_empty());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn redact_secret_tokens_covers_openai_anthropic_google_bearer_and_control_chars() {
    let inputs = [
        (
            "Authorization: Bearer eyJhbGciOiJIUzI1NiJ9.payload.sig",
            "payload",
        ),
        (
            "OPENAI_API_KEY=sk-1234567890abcdefghijklmnop",
            "abcdefghijklmnop",
        ),
        (
            "ANTHROPIC_API_KEY=sk-ant-api03-1234567890abcdef",
            "1234567890abcdef",
        ),
        (
            "GOOGLE_API_KEY=AIzaSyAbCdEfGhIjKlMnOpQrStUvWxYz0123",
            "AbCdEfGhIjKlMnOpQrStUvWxYz0123",
        ),
        ("evil\x1b[31mansi\x1b[0mline\ninjection", "\x1b"),
    ];
    for (src, forbidden_substr) in inputs {
        let out = redact_secret_tokens(src);
        assert!(
            !out.contains(forbidden_substr),
            "secret fragment {forbidden_substr:?} survived in {out:?}"
        );
    }
}

#[tokio::test]
async fn workspace_inspection_and_symlink_escape_confinement() {
    let dir = make_temp_dir("ws_confinement");
    let ws = dir.join("workspace");
    let outside = dir.join("outside_secret");
    std::fs::create_dir_all(ws.join("src")).unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(ws.join("src/main.rs"), "fn main() {}\n").unwrap();
    std::fs::write(outside.join("secret.txt"), "top secret").unwrap();
    std::fs::write(
        ws.join(".remote-agents.toml"),
        "preferred_agent = \"claude\"\nadditional_directories = [\"../shared\"]\nallow_read_outside_workspace = false\n",
    )
    .unwrap();

    // Symlink inside workspace pointing outside workspace!
    let escape_link = ws.join("src/escape");
    symlink(&outside, &escape_link).unwrap();

    let allowed_roots = vec![ws.canonicalize().unwrap()];
    assert!(is_within_roots(&ws.join("src/main.rs"), &allowed_roots));
    assert!(!is_within_roots(
        &outside.join("secret.txt"),
        &allowed_roots
    ));
    assert!(
        !is_within_roots(&escape_link.join("secret.txt"), &allowed_roots),
        "symlink escaping workspace MUST fail root confinement"
    );
    assert!(!is_within_roots(
        &ws.join("../outside_secret/secret.txt"),
        &allowed_roots
    ));

    let info = inspect_workspace(&ws.display().to_string()).await;
    assert!(info.exists);
    assert!(info.is_dir);
    assert_eq!(info.preferred_agent.as_deref(), Some("claude"));
    assert!(!info.allow_read_outside_workspace);

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn daemon_records_all_audit_events_across_session_takeover_and_worktree_lifecycle() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("audit_e2e").await;
    let repo = harness.root.join("repo");
    std::fs::create_dir_all(&repo).unwrap();
    std::process::Command::new("git")
        .args(["init", "-b", "main"])
        .current_dir(&repo)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["config", "user.email", "a@b.c"])
        .current_dir(&repo)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["config", "user.name", "Tester"])
        .current_dir(&repo)
        .output()
        .unwrap();
    std::fs::write(repo.join("f.txt"), "ok").unwrap();
    std::process::Command::new("git")
        .args(["add", "f.txt"])
        .current_dir(&repo)
        .output()
        .unwrap();
    std::process::Command::new("git")
        .args(["commit", "-m", "init"])
        .current_dir(&repo)
        .output()
        .unwrap();

    let client_a = harness.connect_client().await;
    let client_b = harness.connect_client().await;

    // 1. Worktree create
    let wt_path = match client_a
        .request(DaemonRequest::WorktreeCreate {
            repo_path: repo.display().to_string(),
            spec: WorktreeSpec {
                name: Some("wt-audit".into()),
                branch: Some("feat/audit".into()),
                create_branch: true,
            },
        })
        .await
        .unwrap()
    {
        DaemonResponse::WorktreeReady { worktree_path, .. } => worktree_path,
        other => panic!("unexpected: {other:?}"),
    };

    // 2. SessionCreate -> SessionAttach -> Takeover
    let session_id = match client_a
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            cwd: wt_path.clone(),
            additional_directories: Vec::new(),
            permission_mode: PermissionMode::Ask,
            extra_env: Vec::new(),
            protocol_preference: AcpProtocolPreference::Auto,
            requested_session_id: None,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    client_a
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();
    client_b
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Takeover,
        })
        .await
        .unwrap();
    client_b
        .request(DaemonRequest::SessionStop { session_id })
        .await
        .unwrap();
    client_b
        .request(DaemonRequest::WorktreeRemove {
            worktree_path: wt_path,
            force: true,
        })
        .await
        .unwrap();

    let log = AuditLog::open(harness.audit_log_path.clone(), "host-e2e".into(), 1000).unwrap();
    let entries = log.read_entries().unwrap();
    let actions: Vec<_> = entries.iter().map(|e| &e.action).collect();
    assert!(
        actions.contains(&&AuditAction::WorktreeCreate),
        "actions={actions:?}"
    );
    assert!(
        actions.contains(&&AuditAction::SessionCreate),
        "actions={actions:?}"
    );
    assert!(
        actions.contains(&&AuditAction::ClientAttach),
        "actions={actions:?}"
    );
    assert!(
        actions.contains(&&AuditAction::Takeover),
        "actions={actions:?}"
    );
    assert!(
        actions.contains(&&AuditAction::SessionStop),
        "actions={actions:?}"
    );
    assert!(
        actions.contains(&&AuditAction::WorktreeRemove),
        "actions={actions:?}"
    );

    harness.shutdown().await;
}
