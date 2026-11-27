mod common;

use common::{TestDaemonHarness, python_available};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRole, AuthMode, DaemonRequest, DaemonResponse,
    NormalizedSessionEvent, PermissionDecision, PermissionMode, SequencedEvent, SessionStatus,
    WireErrorCode,
};
use std::time::Duration;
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
async fn multi_client_controller_vs_readonly_observer_enforces_single_writer() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("multi_ro").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let client_a = harness.connect_client().await;
    let client_b = harness.connect_client().await;

    let session_id = match client_a
        .request(create_req(&harness, &workspace, vec![]))
        .await
        .expect("create session")
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create response: {other:?}"),
    };

    match client_a
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .expect("client_a attach controller")
    {
        DaemonResponse::SessionAttached {
            assigned_role,
            controller_client_id,
            ..
        } => {
            assert_eq!(assigned_role, AttachmentRole::Controller);
            assert!(controller_client_id.is_some());
        }
        other => panic!("unexpected attach response: {other:?}"),
    }

    // Client B attaches in ReadOnly mode -> receives Observer role without displacing Client A.
    match client_b
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::ReadOnly,
        })
        .await
        .expect("client_b attach readonly")
    {
        DaemonResponse::SessionAttached {
            assigned_role,
            controller_client_id,
            ..
        } => {
            assert_eq!(assigned_role, AttachmentRole::Observer);
            assert!(controller_client_id.is_some());
        }
        other => panic!("unexpected observer attach response: {other:?}"),
    }

    // Observer mutations must all be rejected cleanly with Conflict.
    let err_prompt = client_b
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "unauthorized prompt".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err_prompt.code, WireErrorCode::Conflict);

    let err_cancel = client_b
        .request(DaemonRequest::SessionCancel { session_id })
        .await
        .unwrap_err();
    assert_eq!(err_cancel.code, WireErrorCode::Conflict);

    let err_perm = client_b
        .request(DaemonRequest::SessionRespondPermission {
            session_id,
            approval_id: "fake-apr".into(),
            decision: PermissionDecision::Cancelled,
        })
        .await
        .unwrap_err();
    assert_eq!(err_perm.code, WireErrorCode::Conflict);

    let err_stop = client_b
        .request(DaemonRequest::SessionStop { session_id })
        .await
        .unwrap_err();
    assert_eq!(err_stop.code, WireErrorCode::Conflict);

    // Controller drives a turn while observer receives identical live events.
    match client_a
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "controller prompt 1".into(),
        })
        .await
        .expect("controller send prompt")
    {
        DaemonResponse::PromptAccepted(_) => {}
        other => panic!("unexpected prompt ack: {other:?}"),
    }

    let events_a = client_a
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let events_b = client_b
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;

    let text_a: String = events_a
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let text_b: String = events_b
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(text_a.contains("controller prompt 1"), "a={text_a}");
    assert!(text_b.contains("controller prompt 1"), "b={text_b}");

    // Verify monotonic sequence numbers received by both clients.
    for pair in events_a.windows(2) {
        if pair[0].seq != 0 && pair[1].seq != 0 {
            assert!(pair[1].seq > pair[0].seq);
        }
    }

    let _ = client_a
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn explicit_takeover_revokes_prior_controller_with_oob_notification_and_transfers_write_lock()
{
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("multi_takeover").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let client_a = harness.connect_client().await;
    let client_b = harness.connect_client().await;

    let session_id = match client_a
        .request(create_req(&harness, &workspace, vec![]))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create response: {other:?}"),
    };

    client_a
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();

    // Client B attaches directly with Takeover!
    let attached_b = client_b
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Takeover,
        })
        .await
        .expect("takeover attach succeeds");
    match attached_b {
        DaemonResponse::SessionAttached { assigned_role, .. } => {
            assert_eq!(assigned_role, AttachmentRole::Controller);
        }
        other => panic!("unexpected takeover attach: {other:?}"),
    }

    // Client A MUST receive out-of-band seq=0 DetachedByTakeover!
    let ev_a = client_a
        .collect_events_until(5, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::DetachedByTakeover { .. })
        })
        .await;
    let detached = ev_a
        .iter()
        .find(|e| matches!(e.event, NormalizedSessionEvent::DetachedByTakeover { .. }))
        .expect("DetachedByTakeover event received");
    assert_eq!(detached.seq, 0);

    // Client B (or Client A) sees persisted ControllerChanged with seq >= 1.
    let ev_b = client_b
        .collect_events_until(5, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::ControllerChanged { .. })
        })
        .await;
    assert!(ev_b.iter().any(|e| {
        e.seq >= 1
            && matches!(
                &e.event,
                NormalizedSessionEvent::ControllerChanged {
                    new_controller: Some(_),
                    ..
                }
            )
    }));

    // Evicted Client A can no longer mutate the session.
    let err_a = client_a
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "stale controller prompt".into(),
        })
        .await
        .unwrap_err();
    assert_eq!(err_a.code, WireErrorCode::Conflict);

    // Client B (new Controller) drives prompts cleanly.
    client_b
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "takeover prompt succeeds".into(),
        })
        .await
        .expect("new controller prompts cleanly");
    let turn_b = client_b
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let body_b: String = turn_b
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(body_b.contains("takeover prompt succeeds"), "got {body_b}");

    client_b
        .request(DaemonRequest::SessionStop { session_id })
        .await
        .expect("new controller stops session");
    harness.shutdown().await;
}

#[tokio::test]
async fn readonly_observer_upgrades_via_session_takeover_and_handles_approval() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("takeover_perm").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let client_a = harness.connect_client().await;
    let client_b = harness.connect_client().await;

    let session_id = match client_a
        .request(create_req(
            &harness,
            &workspace,
            vec![("MOCK_PERM_ON_PROMPT".into(), "1".into())],
        ))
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
            mode: AttachMode::ReadOnly,
        })
        .await
        .unwrap();

    // Client A sends prompt that pauses on permission approval.
    client_a
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "gated edit".into(),
        })
        .await
        .unwrap();

    let events_until_perm = client_b
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::PermissionRequested { .. })
        })
        .await;
    let approval_id = events_until_perm
        .iter()
        .find_map(|e| match &e.event {
            NormalizedSessionEvent::PermissionRequested { approval_id, .. } => {
                Some(approval_id.clone())
            }
            _ => None,
        })
        .expect("PermissionRequested seen by observer");

    // Client B upgrades itself using SessionTakeover RPC, then resolves the pending approval!
    client_b
        .request(DaemonRequest::SessionTakeover { session_id })
        .await
        .expect("SessionTakeover succeeds");

    client_b
        .request(DaemonRequest::SessionRespondPermission {
            session_id,
            approval_id,
            decision: PermissionDecision::Selected("allow_once".into()),
        })
        .await
        .expect("new controller resolves permission");

    let finish = client_b
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let combined: String = finish
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(combined.contains("allow_once"), "got {combined}");

    let _ = client_b
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn controller_disconnect_releases_lease_and_after_seq_replay_skips_prior_events() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("disconnect_lease").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let client_a = harness.connect_client().await;
    let session_id = match client_a
        .request(create_req(&harness, &workspace, vec![]))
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

    client_a
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "turn-one".into(),
        })
        .await
        .unwrap();

    let first_turn = client_a
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let last_seq_turn1 = first_turn.iter().map(|e| e.seq).max().unwrap_or(1);
    assert!(last_seq_turn1 >= 2);

    // Client B trying AttachMode::Controller BEFORE Client A disconnects gets Conflict (or Observer if ReadOnly).
    let client_b = harness.connect_client().await;
    let maybe_conflict = client_b
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await;
    assert!(
        maybe_conflict.is_err()
            || matches!(
                maybe_conflict,
                Ok(DaemonResponse::SessionAttached {
                    assigned_role: AttachmentRole::Observer,
                    ..
                })
            ),
        "non-takeover second controller must not steal lock: {maybe_conflict:?}"
    );
    drop(client_b);

    // Drop Client A cleanly (or detach + drop), then Client C should acquire Controller even without Takeover!
    let _ = client_a
        .request(DaemonRequest::SessionDetach { session_id })
        .await;
    drop(client_a);
    tokio::time::sleep(Duration::from_millis(80)).await;

    let client_c = harness.connect_client().await;
    match client_c
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: last_seq_turn1,
            mode: AttachMode::Controller,
        })
        .await
        .expect("reattach as controller after lease release")
    {
        DaemonResponse::SessionAttached {
            events,
            assigned_role,
            session,
            ..
        } => {
            assert_eq!(assigned_role, AttachmentRole::Controller);
            assert!(events.iter().all(|e| e.seq > last_seq_turn1));
            assert_ne!(session.status, SessionStatus::Closed);
        }
        other => panic!("unexpected reattach response: {other:?}"),
    }

    // Verify unknown session returns NotFound cleanly.
    let err_missing = client_c
        .request(DaemonRequest::SessionAttach {
            session_id: Uuid::now_v7(),
            after_seq: 0,
            mode: AttachMode::ReadOnly,
        })
        .await
        .unwrap_err();
    assert_eq!(err_missing.code, WireErrorCode::NotFound);

    let _ = client_c
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn controller_can_cancel_in_flight_prompt_while_observers_observe_cancellation() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("multi_cancel").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let ctrl = harness.connect_client().await;
    let obs = harness.connect_client().await;

    let session_id = match ctrl
        .request(create_req(
            &harness,
            &workspace,
            vec![("MOCK_PROMPT_DELAY_MS".into(), "3000".into())],
        ))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    ctrl.request(DaemonRequest::SessionAttach {
        session_id,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();
    obs.request(DaemonRequest::SessionAttach {
        session_id,
        after_seq: 0,
        mode: AttachMode::ReadOnly,
    })
    .await
    .unwrap();

    ctrl.request(DaemonRequest::SessionSendPrompt {
        session_id,
        text: "long running prompt".into(),
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;

    ctrl.request(DaemonRequest::SessionCancel { session_id })
        .await
        .expect("controller cancels prompt");

    let ctrl_events: Vec<SequencedEvent> = ctrl
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let obs_events: Vec<SequencedEvent> = obs
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;

    assert!(ctrl_events.iter().any(|e| matches!(
        &e.event,
        NormalizedSessionEvent::TurnCompleted { stop_reason }
            if stop_reason.to_ascii_lowercase().contains("cancel")
    )));
    assert!(obs_events.iter().any(|e| matches!(
        &e.event,
        NormalizedSessionEvent::TurnCompleted { stop_reason }
            if stop_reason.to_ascii_lowercase().contains("cancel")
    )));

    let _ = ctrl
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    harness.shutdown().await;
}
