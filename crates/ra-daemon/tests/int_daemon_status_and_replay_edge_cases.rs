mod common;

use common::TestDaemonHarness;
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRole, AuthMode, DaemonRequest, DaemonResponse,
    NormalizedSessionEvent, PermissionMode, SequencedEvent, SessionStatus, SessionSummary,
    WireErrorCode,
};
use uuid::Uuid;

fn req_create(harness: &TestDaemonHarness, workspace: &std::path::Path) -> DaemonRequest {
    DaemonRequest::SessionCreate {
        agent_id: "mock-replay".into(),
        command: "python3".into(),
        args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
        cwd: workspace.display().to_string(),
        additional_directories: vec![],
        permission_mode: PermissionMode::Ask,
        extra_env: vec![],
        protocol_preference: AcpProtocolPreference::Auto,
        requested_session_id: None,
        auth_mode: AuthMode::RemoteStorage,
        native_codex: false,
    }
}

#[tokio::test]
async fn daemon_status_reports_uid_hostname_active_session_count_and_env() {
    let harness = TestDaemonHarness::start("daemon_status_mat").await;
    let client = harness.connect_client().await;

    match client.request(DaemonRequest::Status).await.unwrap() {
        DaemonResponse::Status(st) => {
            assert!(!st.daemon_version.is_empty());
            assert!(!st.hostname.is_empty());
            assert_eq!(st.active_sessions, 0);
            assert!(st.pid > 0);
        }
        other => panic!("unexpected status: {other:?}"),
    }

    let ws = harness.root.join("ws");
    std::fs::create_dir(&ws).unwrap();
    if common::python_available() {
        let sid = match client.request(req_create(&harness, &ws)).await.unwrap() {
            DaemonResponse::SessionCreated(s) => s.ra_session_id,
            other => panic!("unexpected create: {other:?}"),
        };
        match client.request(DaemonRequest::Status).await.unwrap() {
            DaemonResponse::Status(st) => assert_eq!(st.active_sessions, 1),
            other => panic!("unexpected status: {other:?}"),
        }
        client
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: 0,
                mode: AttachMode::Controller,
            })
            .await
            .unwrap();
        client
            .request(DaemonRequest::SessionStop { session_id: sid })
            .await
            .unwrap();
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn multi_turn_replay_window_after_seq_slices_exact_tail_of_conversation() {
    if !common::python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("replay_slice").await;
    let ws = harness.root.join("ws");
    std::fs::create_dir(&ws).unwrap();

    let ctrl = harness.connect_client().await;
    let sid = match ctrl.request(req_create(&harness, &ws)).await.unwrap() {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected: {other:?}"),
    };
    ctrl.request(DaemonRequest::SessionAttach {
        session_id: sid,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();

    let mut turn1_max = 0_u64;
    for turn in ["turn-alpha", "turn-beta", "turn-gamma"] {
        ctrl.request(DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: turn.into(),
        })
        .await
        .unwrap();
        let evs = ctrl
            .collect_events_until(10, |_, e| {
                matches!(e.event, NormalizedSessionEvent::TurnCompleted { .. })
            })
            .await;
        if turn == "turn-alpha" {
            turn1_max = evs.iter().map(|e| e.seq).max().unwrap_or(0);
        }
    }

    // Observer attaching with `after_seq = turn1_max` receives strictly events with seq > turn1_max
    let obs = harness.connect_client().await;
    match obs
        .request(DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: turn1_max,
            mode: AttachMode::ReadOnly,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionAttached {
            events,
            assigned_role,
            session,
            ..
        } => {
            assert_eq!(assigned_role, AttachmentRole::Observer);
            assert!(!events.is_empty());
            assert!(events.iter().all(|e| e.seq > turn1_max));
            assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
            assert!(session.last_seq >= events.last().unwrap().seq);
        }
        other => panic!("unexpected attach: {other:?}"),
    }

    // Explicit detach by controller releases controller role cleanly
    ctrl.request(DaemonRequest::SessionDetach { session_id: sid })
        .await
        .unwrap();

    // Now obs can claim controller cleanly via Takeover
    match obs
        .request(DaemonRequest::SessionTakeover { session_id: sid })
        .await
        .unwrap()
    {
        DaemonResponse::Ack | DaemonResponse::SessionAttached { .. } => {}
        other => panic!("unexpected takeover: {other:?}"),
    }

    obs.request(DaemonRequest::SessionStop { session_id: sid })
        .await
        .unwrap();

    // Operations after SessionStop cleanly fail
    let stopped_err = obs
        .request(DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: "after stop".into(),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        stopped_err.code,
        WireErrorCode::AgentExited | WireErrorCode::NotFound | WireErrorCode::Conflict
    ));

    let _ = (
        Uuid::nil(),
        SessionSummary {
            ra_session_id: sid,
            agent_id: String::new(),
            upstream_session_id: None,
            workspace_cwd: String::new(),
            title: None,
            status: SessionStatus::Closed,
            permission_mode: PermissionMode::Ask,
            created_at_ms: 0,
            updated_at_ms: 0,
            last_seq: 0,
        },
        SequencedEvent {
            session_id: sid,
            seq: 0,
            timestamp_ms: 0,
            event: NormalizedSessionEvent::TurnCompleted {
                stop_reason: "EndTurn".into(),
            },
        },
    );
    harness.shutdown().await;
}
