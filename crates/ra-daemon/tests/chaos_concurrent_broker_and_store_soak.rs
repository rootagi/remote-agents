mod common;

use common::{TestDaemonHarness, python_available};
use ra_daemon::store::SessionStore;
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuthMode, DaemonRequest, DaemonResponse,
    NormalizedSessionEvent, PermissionDecision, PermissionMode, SessionStatus, SessionSummary,
    WireErrorCode,
};
use std::sync::Arc;
use tempfile::TempDir;
use uuid::Uuid;

fn make_summary(sid: Uuid, seq: u64, status: SessionStatus) -> SessionSummary {
    SessionSummary {
        ra_session_id: sid,
        agent_id: "codex".into(),
        upstream_session_id: Some(format!("up-{sid}")),
        workspace_cwd: "/srv/repo".into(),
        title: Some("stress-session".into()),
        status,
        permission_mode: PermissionMode::Ask,
        created_at_ms: 1_700_000_000_000,
        updated_at_ms: 1_700_000_000_000,
        last_seq: seq,
    }
}

#[tokio::test]
async fn sqlite_store_survives_8_writer_8_reader_contention_and_gapless_seq() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("concurrent.db");
    let store = Arc::new(SessionStore::open(&db_path).unwrap());

    let mut sessions = Vec::new();
    for _ in 0..8 {
        let sid = Uuid::new_v4();
        store
            .insert_session(&make_summary(sid, 0, SessionStatus::Running))
            .unwrap();
        sessions.push(sid);
    }

    let mut handles = Vec::new();
    for (idx, &sid) in sessions.iter().enumerate() {
        let st = Arc::clone(&store);
        handles.push(tokio::task::spawn_blocking(move || {
            for step in 1..=25_u64 {
                st.append_event(
                    sid,
                    (step as i64) * 10 + idx as i64,
                    NormalizedSessionEvent::MessageChunk {
                        text: format!("s{idx}-chunk{step}"),
                    },
                )
                .unwrap();
            }
            st.update_status(sid, SessionStatus::Idle, 999999).unwrap();
        }));
    }

    for &sid in &sessions {
        let st = Arc::clone(&store);
        handles.push(tokio::task::spawn_blocking(move || {
            for _ in 0..20 {
                let _ = st.events_after(sid, 0).unwrap();
                let _ = st.list_sessions(true).unwrap();
            }
        }));
    }

    for h in handles {
        h.await.unwrap();
    }

    for sid in sessions {
        let evs = store.events_after(sid, 0).unwrap();
        assert_eq!(evs.len(), 25);
        for (i, e) in evs.iter().enumerate() {
            assert_eq!(e.seq, (i as u64) + 1);
        }
        let s = store.get_session(sid).unwrap().unwrap();
        assert_eq!(s.last_seq, 25);
        assert_eq!(s.status, SessionStatus::Idle);
    }
}

#[test]
fn sqlite_store_orphan_recovery_and_pending_approval_tracking() {
    let tmp = TempDir::new().unwrap();
    let db_path = tmp.path().join("orphans.db");
    let store = SessionStore::open(&db_path).unwrap();

    let s_running = Uuid::new_v4();
    let s_waiting = Uuid::new_v4();
    let s_closed = Uuid::new_v4();
    store
        .insert_session(&make_summary(s_running, 1, SessionStatus::Running))
        .unwrap();
    store
        .insert_session(&make_summary(s_waiting, 2, SessionStatus::WaitingApproval))
        .unwrap();
    store
        .insert_session(&make_summary(s_closed, 3, SessionStatus::Closed))
        .unwrap();

    store
        .insert_pending_approval("apr-a", s_waiting, "Run test", 1_700_000_000_001)
        .unwrap();
    store
        .insert_pending_approval("apr-b", s_waiting, "Edit file", 1_700_000_000_002)
        .unwrap();
    assert_eq!(store.list_unresolved_approvals(s_waiting).unwrap().len(), 2);

    store.mark_approval_resolved("apr-a").unwrap();
    assert_eq!(
        store.list_unresolved_approvals(s_waiting).unwrap(),
        vec!["apr-b".to_string()]
    );

    let recovered = store.mark_orphans_interrupted(1_700_001_000_000).unwrap();
    assert_eq!(recovered, 2);
    assert_eq!(
        store.get_session(s_running).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert_eq!(
        store.get_session(s_waiting).unwrap().unwrap().status,
        SessionStatus::Interrupted
    );
    assert_eq!(
        store.get_session(s_closed).unwrap().unwrap().status,
        SessionStatus::Closed
    );
}

#[tokio::test]
async fn double_permission_response_and_observer_takeover_race_stay_consistent() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("perm_race").await;
    let ws = harness.root.join("ws");
    std::fs::create_dir(&ws).unwrap();

    let c1 = harness.connect_client().await;
    let c2 = harness.connect_client().await;

    let sid = match c1
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            cwd: ws.display().to_string(),
            additional_directories: vec![],
            permission_mode: PermissionMode::Ask,
            extra_env: vec![("MOCK_PERM_ON_PROMPT".into(), "1".into())],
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
    c2.request(DaemonRequest::SessionAttach {
        session_id: sid,
        after_seq: 0,
        mode: AttachMode::ReadOnly,
    })
    .await
    .unwrap();

    c1.request(DaemonRequest::SessionSendPrompt {
        session_id: sid,
        text: "trigger perm".into(),
    })
    .await
    .unwrap();

    // Wait for PermissionRequested
    let evs = c1
        .collect_events_until(10, |_, e| {
            matches!(e.event, NormalizedSessionEvent::PermissionRequested { .. })
        })
        .await;
    let approval_id = evs
        .iter()
        .find_map(|e| match &e.event {
            NormalizedSessionEvent::PermissionRequested { approval_id, .. } => {
                Some(approval_id.clone())
            }
            _ => None,
        })
        .unwrap();

    // Observer c2 cannot respond to permission until taking over
    let obs_err = c2
        .request(DaemonRequest::SessionRespondPermission {
            session_id: sid,
            approval_id: approval_id.clone(),
            decision: PermissionDecision::Cancelled,
        })
        .await
        .unwrap_err();
    assert_eq!(obs_err.code, WireErrorCode::Conflict);

    // c2 executes takeover and answers the pending permission cleanly!
    match c2
        .request(DaemonRequest::SessionTakeover { session_id: sid })
        .await
        .unwrap()
    {
        DaemonResponse::Ack | DaemonResponse::SessionAttached { .. } => {}
        other => panic!("unexpected takeover resp: {other:?}"),
    }

    c2.request(DaemonRequest::SessionRespondPermission {
        session_id: sid,
        approval_id: approval_id.clone(),
        decision: PermissionDecision::Selected("allow_once".into()),
    })
    .await
    .unwrap();

    // Duplicate response after resolution fails cleanly
    let dup_err = c2
        .request(DaemonRequest::SessionRespondPermission {
            session_id: sid,
            approval_id,
            decision: PermissionDecision::Cancelled,
        })
        .await
        .unwrap_err();
    assert!(matches!(
        dup_err.code,
        WireErrorCode::NotFound | WireErrorCode::Conflict | WireErrorCode::InvalidRequest
    ));

    let done = c2
        .collect_events_until(10, |_, e| {
            matches!(e.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    assert!(!done.is_empty());

    let _ = c2
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
#[ignore = "heavy store benchmark: run with --ignored"]
async fn soak_sqlite_store_5000_sequential_events_across_20_sessions() {
    let tmp = TempDir::new().unwrap();
    let store = SessionStore::open(&tmp.path().join("soak5k.db")).unwrap();
    for s_idx in 0..20_u64 {
        let sid = Uuid::new_v4();
        store
            .insert_session(&make_summary(sid, 0, SessionStatus::Running))
            .unwrap();
        for seq in 1..=250_u64 {
            store
                .append_event(
                    sid,
                    (seq as i64) + (s_idx as i64) * 1000,
                    NormalizedSessionEvent::MessageChunk {
                        text: format!("soak-{s_idx}-{seq}"),
                    },
                )
                .unwrap();
        }
        assert_eq!(store.events_after(sid, 200).unwrap().len(), 50);
    }
}
