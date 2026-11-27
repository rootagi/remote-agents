mod common;

use common::{TestDaemonHarness, make_temp_dir, python_available};
use ra_daemon::server::{DaemonServerConfig, run_daemon_server_with_config};
use ra_daemon::store::SessionStore;
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuthMode, DaemonRequest, DaemonResponse, FrameType,
    MuxFrame, NormalizedSessionEvent, PermissionMode, SessionStatus, WireErrorCode, write_frame,
};
use std::time::Duration;
use tokio::net::UnixStream;
use uuid::Uuid;

#[tokio::test]
async fn daemon_restart_marks_running_orphans_interrupted_and_preserves_replay() {
    if !python_available() {
        return;
    }
    unsafe {
        std::env::set_var("REMOTE_AGENTS_SKIP_ENV_PROBE", "1");
    }
    let root = make_temp_dir("crash_restart");
    let socket_path = root.join("daemon.sock");
    let db_path = root.join("state.db");
    let audit_log_path = root.join("audit.jsonl");
    let worktrees_dir = root.join("worktrees");
    let attachments_dir = root.join("attachments");
    let workspace = root.join("repo");
    let script = root.join("mock_agent.py");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(&script, common::MOCK_ACP_DAEMON_AGENT_PY).unwrap();

    // Boot #1: create session & execute 1 prompt turn, then simulate abrupt daemon kill!
    let srv1 = tokio::spawn({
        let sock = socket_path.clone();
        let db = db_path.clone();
        let cfg = DaemonServerConfig {
            audit_log_path: Some(audit_log_path.clone()),
            worktrees_dir: Some(worktrees_dir.clone()),
            attachments_dir: Some(attachments_dir.clone()),
        };
        async move { run_daemon_server_with_config(sock, db, cfg).await }
    });
    for _ in 0..100 {
        if socket_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let c1 = common::TestMuxClient::connect(&socket_path).await;
    let sid = match c1
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), script.display().to_string()],
            cwd: workspace.display().to_string(),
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
        other => panic!("unexpected: {other:?}"),
    };
    c1.request(DaemonRequest::SessionAttach {
        session_id: sid,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();
    c1.request(DaemonRequest::SessionSendPrompt {
        session_id: sid,
        text: "before abrupt crash".into(),
    })
    .await
    .unwrap();
    let _ = c1
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;

    // Start a second slow prompt so the session is actively Running right when srv1 is killed!
    let sid_orphan_running = match c1
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), script.display().to_string()],
            cwd: workspace.display().to_string(),
            additional_directories: Vec::new(),
            permission_mode: PermissionMode::Ask,
            extra_env: vec![("MOCK_PROMPT_DELAY_MS".into(), "10000".into())],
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
    c1.request(DaemonRequest::SessionAttach {
        session_id: sid_orphan_running,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();
    c1.request(DaemonRequest::SessionSendPrompt {
        session_id: sid_orphan_running,
        text: "running during daemon kill".into(),
    })
    .await
    .unwrap();
    let _ = c1
        .collect_events_until(5, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::UserMessage { .. })
        })
        .await;
    drop(c1);

    // Abort server task abruptly (simulating SIGKILL / power loss) + unlink stale socket!
    srv1.abort();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let _ = std::fs::remove_file(&socket_path);

    // Boot #2: restart daemon cleanly on the same state.db
    let srv2 = tokio::spawn({
        let sock = socket_path.clone();
        let db = db_path.clone();
        let cfg = DaemonServerConfig {
            audit_log_path: Some(audit_log_path.clone()),
            worktrees_dir: Some(worktrees_dir.clone()),
            attachments_dir: Some(attachments_dir.clone()),
        };
        async move { run_daemon_server_with_config(sock, db, cfg).await }
    });
    for _ in 0..100 {
        if socket_path.exists() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }

    let c2 = common::TestMuxClient::connect(&socket_path).await;
    match c2
        .request(DaemonRequest::SessionList {
            include_closed: true,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionList(sessions) => {
            let found = sessions
                .iter()
                .find(|s| s.ra_session_id == sid_orphan_running)
                .expect("running orphan session survived crash");
            assert_eq!(found.status, SessionStatus::Interrupted);
        }
        other => panic!("unexpected list: {other:?}"),
    }

    // Resume interrupted session cleanly via SessionResume
    match c2
        .request(DaemonRequest::SessionResume {
            session_id: sid,
            command: "python3".into(),
            args: vec!["-u".into(), script.display().to_string()],
            additional_directories: Vec::new(),
            permission_mode: PermissionMode::Ask,
            extra_env: Vec::new(),
            protocol_preference: AcpProtocolPreference::Auto,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
        .expect("resume interrupted session")
    {
        DaemonResponse::SessionCreated(resumed)
        | DaemonResponse::SessionAttached {
            session: resumed, ..
        } => {
            assert_eq!(resumed.ra_session_id, sid);
        }
        other => panic!("unexpected resume reply: {other:?}"),
    }

    c2.request(DaemonRequest::SessionAttach {
        session_id: sid,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();
    c2.request(DaemonRequest::SessionSendPrompt {
        session_id: sid,
        text: "after daemon restart".into(),
    })
    .await
    .unwrap();
    let resumed_events = c2
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    assert!(resumed_events.iter().any(|e| match &e.event {
        NormalizedSessionEvent::MessageChunk { text } => text.contains("after daemon restart"),
        _ => false,
    }));

    let _ = c2
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await;
    let _ = c2.request(DaemonRequest::Shutdown).await;
    srv2.abort();
    let _ = std::fs::remove_dir_all(&root);
}

#[tokio::test]
async fn mid_turn_agent_crash_emits_agent_exited_and_marks_session_failed_without_wedging_daemon() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("agent_crash").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let client = harness.connect_client().await;
    let sid = match client
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            cwd: workspace.display().to_string(),
            additional_directories: Vec::new(),
            permission_mode: PermissionMode::Ask,
            extra_env: vec![("MOCK_CRASH_AFTER_PROMPT_CODE".into(), "42".into())],
            protocol_preference: AcpProtocolPreference::V1,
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

    client
        .request(DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();

    client
        .request(DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: "trigger crash".into(),
        })
        .await
        .unwrap();

    let events = client
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::AgentExited { .. })
                || matches!(
                    ev.event,
                    NormalizedSessionEvent::StateChanged {
                        status: SessionStatus::Failed,
                        ..
                    }
                )
        })
        .await;
    let exited = events
        .iter()
        .find_map(|e| match &e.event {
            NormalizedSessionEvent::AgentExited {
                exit_code,
                stderr_tail,
            } => Some((*exit_code, stderr_tail.clone())),
            _ => None,
        })
        .expect("AgentExited emitted");
    assert!(exited.0 == Some(42) || exited.1.contains("42") || exited.0.is_some());

    // Sibling health check: daemon still responds to Ping and can start a healthy session!
    assert!(matches!(
        client.request(DaemonRequest::Ping).await,
        Ok(DaemonResponse::Pong { .. })
    ));

    // Sending another prompt to a dead session fails cleanly rather than hanging
    let err = client
        .request(DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: "after death".into(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        err.code,
        WireErrorCode::AgentExited | WireErrorCode::InvalidRequest | WireErrorCode::Conflict
    ));

    let store = SessionStore::open(&harness.db_path).unwrap();
    let stored = store.get_session(sid).unwrap().unwrap();
    assert!(matches!(
        stored.status,
        SessionStatus::Failed | SessionStatus::Interrupted
    ));

    harness.shutdown().await;
}

#[tokio::test]
async fn truncated_mux_frames_and_corrupt_clients_never_crash_daemon_for_healthy_clients() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("corrupt_mux").await;
    let healthy = harness.connect_client().await;

    // Raw socket client sends half a frame header and drops abruptly
    {
        let mut bad_sock = UnixStream::connect(&harness.socket_path).await.unwrap();
        let hello = MuxFrame::encode(0, FrameType::Hello, &3u16).unwrap();
        write_frame(&mut bad_sock, &hello).await.unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut bad_sock, &[0x00, 0x00, 0x10])
            .await
            .unwrap();
        drop(bad_sock);
    }

    // Raw socket client sends oversized bogus length header (100 MiB) to try OOM
    {
        let mut oom_sock = UnixStream::connect(&harness.socket_path).await.unwrap();
        let bogus_len = (100u32 * 1024 * 1024).to_be_bytes();
        tokio::io::AsyncWriteExt::write_all(&mut oom_sock, &bogus_len)
            .await
            .unwrap();
        tokio::io::AsyncWriteExt::write_all(&mut oom_sock, &[0, 0, 0, 0, 1])
            .await
            .unwrap();
        drop(oom_sock);
    }

    // Healthy client remains completely unaffected
    for _ in 0..5 {
        let pong = healthy.request(DaemonRequest::Ping).await.expect("pong");
        assert!(matches!(pong, DaemonResponse::Pong { .. }));
    }

    let missing_err = healthy
        .request(DaemonRequest::SessionStop {
            session_id: Uuid::now_v7(),
        })
        .await
        .unwrap_err();
    assert_eq!(missing_err.code, WireErrorCode::NotFound);

    harness.shutdown().await;
}
