mod common;

use common::{TestDaemonHarness, TestMuxClient, python_available};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRole, AuthMode, DaemonRequest, DaemonResponse,
    FrameType, MuxFrame, NormalizedSessionEvent, PermissionDecision, PermissionMode, SessionStatus,
    WireErrorCode, WorktreeSpec, read_frame, write_frame,
};
use std::time::Duration;
use tokio::net::UnixStream;
use uuid::Uuid;

fn create_req(
    harness: &TestDaemonHarness,
    workspace: &std::path::Path,
    extra_env: Vec<(String, String)>,
) -> DaemonRequest {
    DaemonRequest::SessionCreate {
        agent_id: "mock-agent".into(),
        command: "python3".into(),
        args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
        cwd: workspace.display().to_string(),
        additional_directories: Vec::new(),
        permission_mode: PermissionMode::Ask,
        extra_env,
        protocol_preference: AcpProtocolPreference::Auto,
        requested_session_id: None,
        auth_mode: AuthMode::RemoteStorage,
        native_codex: false,
    }
}

#[tokio::test]
async fn daemon_hello_rejects_unsupported_mux_protocol_versions() {
    let harness = TestDaemonHarness::start("hello_ver").await;

    for bad_ver in [1_u16, 2_u16, 99_u16] {
        let stream = UnixStream::connect(&harness.socket_path).await.unwrap();
        let (mut reader, mut writer) = stream.into_split();
        let hello = MuxFrame::encode(0, FrameType::Hello, &bad_ver).unwrap();
        write_frame(&mut writer, &hello).await.unwrap();

        // Daemon must reply either with an error ControlResponse/close, never echoing Hello v3
        let next = tokio::time::timeout(Duration::from_secs(2), read_frame(&mut reader)).await;
        match next {
            Ok(Ok(Some(frame))) if frame.frame_type == FrameType::Hello => {
                let server_ver = frame.decode::<u16>().unwrap_or(0);
                assert_ne!(server_ver, bad_ver);
            }
            Ok(Ok(Some(_))) | Ok(Ok(None)) | Ok(Err(_)) | Err(_) => {}
        }
    }

    // Valid MUX_PROTOCOL_VERSION (v3) negotiates Status and Ping cleanly
    let client = harness.connect_client().await;
    match client.request(DaemonRequest::Ping).await.unwrap() {
        DaemonResponse::Pong { version } => assert!(!version.is_empty()),
        other => panic!("unexpected ping resp: {other:?}"),
    }
    match client.request(DaemonRequest::Status).await.unwrap() {
        DaemonResponse::Status(st) => {
            assert_eq!(st.active_sessions, 0);
            assert!(st.socket_path.contains("daemon.sock"));
        }
        other => panic!("unexpected status resp: {other:?}"),
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn workspace_inspect_detects_git_repo_project_toml_and_missing_dirs() {
    let harness = TestDaemonHarness::start("ws_inspect").await;
    let client = harness.connect_client().await;

    let missing = harness.root.join("missing-dir");
    match client
        .request(DaemonRequest::WorkspaceInspect {
            path: missing.display().to_string(),
        })
        .await
        .unwrap()
    {
        DaemonResponse::Workspace(ws) => {
            assert!(!ws.exists);
            assert!(!ws.is_dir);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let repo = harness.root.join("git-proj");
    std::fs::create_dir(&repo).unwrap();
    let _ = std::process::Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status();
    let _ = std::process::Command::new("git")
        .args(["config", "user.email", "t@example.com"])
        .current_dir(&repo)
        .status();
    let _ = std::process::Command::new("git")
        .args(["config", "user.name", "Tester"])
        .current_dir(&repo)
        .status();
    std::fs::write(
        repo.join(".remote-agents.toml"),
        "version = 1\npreferred_agent = \"claude\"\nadditional_directories = []\nallow_read_outside_workspace = false\n",
    )
    .unwrap();

    match client
        .request(DaemonRequest::WorkspaceInspect {
            path: repo.display().to_string(),
        })
        .await
        .unwrap()
    {
        DaemonResponse::Workspace(ws) => {
            assert!(ws.exists);
            assert!(ws.is_dir);
            assert!(ws.git_root.is_some());
            assert_eq!(ws.preferred_agent.as_deref(), Some("claude"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn session_list_replay_windowing_and_not_found_error_matrix() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("lifecycle_mat").await;
    let workspace = harness.root.join("ws");
    std::fs::create_dir(&workspace).unwrap();

    let client = harness.connect_client().await;
    let random_sid = Uuid::new_v4();

    // Operations against nonexistent session return WireErrorCode::NotFound
    for req in [
        DaemonRequest::SessionAttach {
            session_id: random_sid,
            after_seq: 0,
            mode: AttachMode::Controller,
        },
        DaemonRequest::SessionStop {
            session_id: random_sid,
        },
        DaemonRequest::SessionSendPrompt {
            session_id: random_sid,
            text: "hi".into(),
        },
        DaemonRequest::SessionRespondPermission {
            session_id: random_sid,
            approval_id: "x".into(),
            decision: PermissionDecision::Cancelled,
        },
    ] {
        let err = client.request(req).await.unwrap_err();
        assert!(
            matches!(
                err.code,
                WireErrorCode::NotFound | WireErrorCode::AgentExited
            ),
            "unexpected code for unknown session: {:?}",
            err.code
        );
    }

    // Create two sessions, run prompt on first, stop second
    let s1 = match client
        .request(create_req(&harness, &workspace, vec![]))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected: {other:?}"),
    };
    let s2 = match client
        .request(create_req(&harness, &workspace, vec![]))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected: {other:?}"),
    };

    client
        .request(DaemonRequest::SessionAttach {
            session_id: s1,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();
    client
        .request(DaemonRequest::SessionSendPrompt {
            session_id: s1,
            text: "turn one".into(),
        })
        .await
        .unwrap();
    let evs = client
        .collect_events_until(10, |_, e| {
            matches!(e.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let max_seq = evs.iter().map(|e| e.seq).max().unwrap_or(0);
    assert!(max_seq >= 2);

    // Unknown approval_id while active returns cleanly or InvalidRequest/NotFound without crashing
    let _ = client
        .request(DaemonRequest::SessionRespondPermission {
            session_id: s1,
            approval_id: "nonexistent-approval".into(),
            decision: PermissionDecision::Cancelled,
        })
        .await;

    // Re-attach with after_seq = max_seq returns empty replay window
    let c2 = harness.connect_client().await;
    match c2
        .request(DaemonRequest::SessionAttach {
            session_id: s1,
            after_seq: max_seq,
            mode: AttachMode::ReadOnly,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionAttached {
            events,
            assigned_role,
            ..
        } => {
            assert_eq!(assigned_role, AttachmentRole::Observer);
            assert!(
                events.is_empty(),
                "expected 0 events after max_seq={max_seq}"
            );
        }
        other => panic!("unexpected attach: {other:?}"),
    }

    // Stop s2 and check SessionList { include_closed: false vs true }
    c2.request(DaemonRequest::SessionAttach {
        session_id: s2,
        after_seq: 0,
        mode: AttachMode::Takeover,
    })
    .await
    .unwrap();
    c2.request(DaemonRequest::SessionStop { session_id: s2 })
        .await
        .unwrap();

    match c2
        .request(DaemonRequest::SessionList {
            include_closed: false,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionList(list) => {
            assert!(list.iter().any(|s| s.ra_session_id == s1));
            assert!(!list.iter().any(|s| s.ra_session_id == s2));
        }
        other => panic!("unexpected: {other:?}"),
    }
    match c2
        .request(DaemonRequest::SessionList {
            include_closed: true,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionList(list) => {
            assert!(list.iter().any(|s| s.ra_session_id == s1));
            let stopped = list.iter().find(|s| s.ra_session_id == s2).unwrap();
            assert_eq!(stopped.status, SessionStatus::Closed);
        }
        other => panic!("unexpected: {other:?}"),
    }

    let _ = client
        .request(DaemonRequest::SessionStop { session_id: s1 })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn preflight_auth_and_worktree_missing_repo_return_structured_errors() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("preflight_mat").await;
    let client = harness.connect_client().await;

    // AgentPreflight against missing binary cleanly sets command_found = false
    match client
        .request(DaemonRequest::AgentPreflight {
            agent_id: "missing-agent".into(),
            command: "/nonexistent/agent-bin-xyz".into(),
            args: vec![],
            env_allowlist: vec![],
            protocol_preference: AcpProtocolPreference::Auto,
        })
        .await
        .unwrap()
    {
        DaemonResponse::AgentPreflight(st) => {
            assert!(!st.command_found);
            assert!(st.resolved_command.is_none());
        }
        other => panic!("unexpected: {other:?}"),
    }

    // AgentPreflight against mock Python script detects protocol v2 & capabilities
    match client
        .request(DaemonRequest::AgentPreflight {
            agent_id: "mock-v2".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            env_allowlist: vec![],
            protocol_preference: AcpProtocolPreference::Auto,
        })
        .await
        .unwrap()
    {
        DaemonResponse::AgentPreflight(st) => {
            assert!(st.command_found);
            let caps = st.capabilities.expect("capabilities");
            assert_eq!(caps.protocol_version, 2);
            assert!(caps.llm_providers);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // WorktreeCreate in a non-git dir cleanly returns an error instead of crashing
    let non_git = harness.root.join("plain-dir");
    std::fs::create_dir(&non_git).unwrap();
    let wt_err = client
        .request(DaemonRequest::WorktreeCreate {
            repo_path: non_git.display().to_string(),
            spec: WorktreeSpec {
                name: Some("wt-bad".into()),
                branch: Some("feat".into()),
                create_branch: true,
            },
        })
        .await
        .unwrap_err();
    assert!(matches!(
        wt_err.code,
        WireErrorCode::Conflict | WireErrorCode::InvalidRequest | WireErrorCode::Internal
    ));

    let _ = TestMuxClient::connect(&harness.socket_path).await;
    harness.shutdown().await;
}
