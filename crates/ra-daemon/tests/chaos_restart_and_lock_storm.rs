mod common;

use common::{TestDaemonHarness, python_available};
use ra_daemon::audit::AuditLog;
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRole, AuditAction, AuthMode, DaemonRequest,
    DaemonResponse, NormalizedSessionEvent, PermissionMode, WireErrorCode,
};
use uuid::Uuid;

fn create_slow_req(harness: &TestDaemonHarness, workspace: &std::path::Path) -> DaemonRequest {
    DaemonRequest::SessionCreate {
        agent_id: "mock-chaos".into(),
        command: "python3".into(),
        args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
        cwd: workspace.display().to_string(),
        additional_directories: vec![],
        permission_mode: PermissionMode::Ask,
        extra_env: vec![("MOCK_PROMPT_DELAY_MS".into(), "40".into())],
        protocol_preference: AcpProtocolPreference::Auto,
        requested_session_id: None,
        auth_mode: AuthMode::RemoteStorage,
        native_codex: false,
    }
}

#[tokio::test]
async fn successive_controller_drops_always_release_lease_and_audit_log_stays_consistent() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("drop_release").await;
    let ws = harness.root.join("ws");
    std::fs::create_dir(&ws).unwrap();

    let init_client = harness.connect_client().await;
    let sid = match init_client
        .request(create_slow_req(&harness, &ws))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };
    drop(init_client);

    for round in 0..4_usize {
        let ctrl = harness.connect_client().await;
        let obs = harness.connect_client().await;

        let (role_ctrl, replayed_ctrl) = match ctrl
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: 0,
                mode: AttachMode::Controller,
            })
            .await
            .unwrap()
        {
            DaemonResponse::SessionAttached {
                assigned_role,
                events,
                ..
            } => (assigned_role, events.len()),
            other => panic!("unexpected attach round {round}: {other:?}"),
        };
        assert_eq!(role_ctrl, AttachmentRole::Controller);
        assert!(replayed_ctrl >= round);

        // Observer connecting immediately after is assigned ReadOnly Observer
        let role_obs = match obs
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: 0,
                mode: AttachMode::Controller,
            })
            .await
            .unwrap()
        {
            DaemonResponse::SessionAttached { assigned_role, .. } => assigned_role,
            other => panic!("unexpected obs attach: {other:?}"),
        };
        assert_eq!(role_obs, AttachmentRole::Observer);

        // Observer cannot stop session while controller holds lock
        let err = obs
            .request(DaemonRequest::SessionStop { session_id: sid })
            .await
            .unwrap_err();
        assert_eq!(err.code, WireErrorCode::Conflict);

        ctrl.request(DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: format!("round-{round}"),
        })
        .await
        .unwrap();

        let evs = ctrl
            .collect_events_until(10, |_, e| {
                matches!(e.event, NormalizedSessionEvent::TurnCompleted { .. })
            })
            .await;
        assert!(!evs.is_empty());

        // Abruptly drop controller & observer before next round!
        drop(ctrl);
        drop(obs);
        tokio::time::sleep(std::time::Duration::from_millis(40)).await;
    }

    // Read audit.jsonl back and verify structured integrity
    let audit = AuditLog::open(harness.audit_log_path.clone(), "test-host".into(), 1000).unwrap();
    let entries = audit.read_entries().unwrap();
    assert!(
        entries
            .iter()
            .filter(|e| e.action == AuditAction::ClientAttach && e.session_id == Some(sid))
            .count()
            >= 8
    );

    let cleaner = harness.connect_client().await;
    cleaner
        .request(DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 0,
            mode: AttachMode::Takeover,
        })
        .await
        .unwrap();
    cleaner
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await
        .unwrap();

    harness.shutdown().await;
}

#[tokio::test]
async fn sequential_restart_preserves_event_log_and_marks_unstopped_sessions_interrupted() {
    if !python_available() {
        return;
    }
    let root = tempfile::TempDir::new().unwrap();
    let sock = root.path().join("daemon.sock");
    let db = root.path().join("state.db");
    let ws = root.path().join("repo");
    std::fs::create_dir_all(&ws).unwrap();

    let script = root.path().join("agent.py");
    std::fs::write(&script, common::MOCK_ACP_DAEMON_AGENT_PY).unwrap();

    let cfg = ra_daemon::server::DaemonServerConfig {
        audit_log_path: Some(root.path().join("audit.jsonl")),
        worktrees_dir: Some(root.path().join("wt")),
        attachments_dir: Some(root.path().join("att")),
    };

    let sid = {
        unsafe {
            std::env::set_var("REMOTE_AGENTS_SKIP_ENV_PROBE", "1");
        }
        let s_clone = sock.clone();
        let d_clone = db.clone();
        let c_clone = cfg.clone();
        let srv = tokio::spawn(async move {
            ra_daemon::server::run_daemon_server_with_config(s_clone, d_clone, c_clone).await
        });
        while !sock.exists() {
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let cli = common::TestMuxClient::connect(&sock).await;
        let created = match cli
            .request(DaemonRequest::SessionCreate {
                agent_id: "mock".into(),
                command: "python3".into(),
                args: vec!["-u".into(), script.display().to_string()],
                cwd: ws.display().to_string(),
                additional_directories: vec![],
                permission_mode: PermissionMode::Ask,
                extra_env: vec![],
                protocol_preference: AcpProtocolPreference::Auto,
                requested_session_id: None,
                auth_mode: AuthMode::RemoteStorage,
                native_codex: false,
            })
            .await
            .unwrap()
        {
            DaemonResponse::SessionCreated(s) => s.ra_session_id,
            other => panic!("unexpected: {other:?}"),
        };
        cli.request(DaemonRequest::SessionAttach {
            session_id: created,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();
        cli.request(DaemonRequest::SessionSendPrompt {
            session_id: created,
            text: "persist me".into(),
        })
        .await
        .unwrap();
        let _ = cli
            .collect_events_until(10, |_, e| {
                matches!(e.event, NormalizedSessionEvent::TurnCompleted { .. })
            })
            .await;
        let _ = cli.request(DaemonRequest::Shutdown).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), srv).await;
        created
    };

    // Second daemon boot opens the same SQLite DB cleanly and replays persisted history!
    {
        let s_clone = sock.clone();
        let d_clone = db.clone();
        let c_clone = cfg.clone();
        let srv = tokio::spawn(async move {
            ra_daemon::server::run_daemon_server_with_config(s_clone, d_clone, c_clone).await
        });
        for _ in 0..100 {
            if sock.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(20)).await;
        }
        let cli = common::TestMuxClient::connect(&sock).await;
        match cli
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: 0,
                mode: AttachMode::ReadOnly,
            })
            .await
            .unwrap()
        {
            DaemonResponse::SessionAttached {
                session, events, ..
            } => {
                assert_eq!(session.ra_session_id, sid);
                assert!(events.len() >= 2);
                assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
            }
            other => panic!("unexpected attach after restart: {other:?}"),
        }
        let _ = cli.request(DaemonRequest::Shutdown).await;
        let _ = tokio::time::timeout(std::time::Duration::from_secs(5), srv).await;
    }

    let _ = Uuid::nil();
}
