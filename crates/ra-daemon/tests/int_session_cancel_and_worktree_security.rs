mod common;

use common::{TestDaemonHarness, python_available};
use ra_daemon::workspace::{inspect_workspace, is_within_roots};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRef, AuthMode, DaemonRequest, DaemonResponse,
    NormalizedSessionEvent, PermissionMode, WireErrorCode,
};
use std::path::PathBuf;
use tempfile::TempDir;
use uuid::Uuid;

#[tokio::test]
async fn workspace_symlink_escape_versus_internal_symlink_boundary_enforcement() {
    let tmp = TempDir::new().unwrap();
    let root = tmp.path().join("workspace");
    let sub = root.join("src");
    let outside = tmp.path().join("outside-secrets");
    std::fs::create_dir_all(&sub).unwrap();
    std::fs::create_dir_all(&outside).unwrap();

    let safe_target = root.join("README.md");
    std::fs::write(&safe_target, "# ok").unwrap();
    let secret_target = outside.join("id_rsa");
    std::fs::write(&secret_target, "PRIVATE KEY").unwrap();

    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&safe_target, sub.join("internal-link.md")).unwrap();
        std::os::unix::fs::symlink(&secret_target, sub.join("escape-link.txt")).unwrap();
        std::os::unix::fs::symlink(&outside, sub.join("escape-dir")).unwrap();
    }

    let roots = vec![std::fs::canonicalize(&root).unwrap()];
    assert!(is_within_roots(&sub, &roots));
    assert!(is_within_roots(&sub.join("internal-link.md"), &roots));
    assert!(!is_within_roots(&sub.join("escape-link.txt"), &roots));
    assert!(!is_within_roots(&sub.join("escape-dir/nested.txt"), &roots));
    assert!(!is_within_roots(&PathBuf::from("/etc/passwd"), &roots));

    let ws_info = inspect_workspace(&root.display().to_string()).await;
    assert!(ws_info.exists);
    assert!(ws_info.is_dir);
    assert!(ws_info.git_root.is_none());
}

#[tokio::test]
async fn prompt_attachments_reject_path_traversal_and_cross_session_staged_paths() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("att_sec").await;
    let ws = harness.root.join("ws");
    std::fs::create_dir(&ws).unwrap();

    let c = harness.connect_client().await;
    let create_req = |extra| DaemonRequest::SessionCreate {
        agent_id: "mock-sec".into(),
        command: "python3".into(),
        args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
        cwd: ws.display().to_string(),
        additional_directories: vec![],
        permission_mode: PermissionMode::Ask,
        extra_env: extra,
        protocol_preference: AcpProtocolPreference::Auto,
        requested_session_id: None,
        auth_mode: AuthMode::RemoteStorage,
        native_codex: false,
    };

    let s1 = match c.request(create_req(vec![])).await.unwrap() {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create s1: {other:?}"),
    };
    let s2 = match c.request(create_req(vec![])).await.unwrap() {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create s2: {other:?}"),
    };

    c.request(DaemonRequest::SessionAttach {
        session_id: s1,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();
    c.request(DaemonRequest::SessionAttach {
        session_id: s2,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();

    // Passing un-staged arbitrary host path must be blocked with WorkspaceBoundaryViolation / InvalidRequest
    for (idx, forbidden_path) in [
        "/etc/passwd".to_string(),
        format!("{}/daemon.sock", harness.root.display()),
        format!("{}/{}/shot.png", harness.attachments_dir.display(), s2),
    ]
    .iter()
    .enumerate()
    {
        let err = c
            .request(DaemonRequest::SessionSendPromptWithAttachments {
                session_id: s1,
                text: "exfiltrate file".into(),
                attachments: vec![AttachmentRef {
                    remote_path: forbidden_path.clone(),
                    mime_type: "text/plain".into(),
                    filename: "leak.txt".into(),
                }],
            })
            .await
            .unwrap_err();
        assert!(
            matches!(
                err.code,
                WireErrorCode::WorkspaceBoundaryViolation | WireErrorCode::InvalidRequest
            ),
            "unexpected code {:?} for forbidden_path[{idx}]",
            err.code
        );
    }

    let _ = c
        .request(DaemonRequest::SessionStop { session_id: s1 })
        .await;
    let _ = c
        .request(DaemonRequest::SessionStop { session_id: s2 })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn cancel_in_flight_turn_recovers_session_cleanly_for_subsequent_prompt() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("cancel_rec").await;
    let ws = harness.root.join("ws");
    std::fs::create_dir(&ws).unwrap();

    let c = harness.connect_client().await;
    let sid = match c
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-cancel".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            cwd: ws.display().to_string(),
            additional_directories: vec![],
            permission_mode: PermissionMode::Ask,
            extra_env: vec![("MOCK_PROMPT_DELAY_MS".into(), "400".into())],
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

    c.request(DaemonRequest::SessionAttach {
        session_id: sid,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();

    c.request(DaemonRequest::SessionSendPrompt {
        session_id: sid,
        text: "first slow turn".into(),
    })
    .await
    .unwrap();
    tokio::time::sleep(std::time::Duration::from_millis(75)).await;
    c.request(DaemonRequest::SessionCancel { session_id: sid })
        .await
        .unwrap();

    let first_evs = c
        .collect_events_until(10, |_, e| {
            matches!(e.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    assert!(!first_evs.is_empty());

    // Immediately issue a second prompt to confirm session did not wedge after cancel
    c.request(DaemonRequest::SessionSendPrompt {
        session_id: sid,
        text: "second turn after cancel".into(),
    })
    .await
    .unwrap();
    let second_evs = c
        .collect_events_until(10, |_, e| {
            matches!(e.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let combined: String = second_evs
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(combined.contains("second turn after cancel"));

    // Verify AuthStatus and AuthLogout RPCs execute cleanly through daemon server
    match c
        .request(DaemonRequest::AuthStatus {
            agent_id: "codex".into(),
            command: "nonexistent-codex-acp".into(),
            args: vec![],
            env_allowlist: vec!["OPENAI_API_KEY".into()],
        })
        .await
        .unwrap()
    {
        DaemonResponse::AuthStatus(st) => {
            assert_eq!(st.agent_id, "codex");
        }
        other => panic!("unexpected auth status: {other:?}"),
    }
    match c
        .request(DaemonRequest::AuthLogout {
            agent_id: "codex".into(),
        })
        .await
        .unwrap()
    {
        DaemonResponse::AuthLoggedOut { agent_id, .. } => assert_eq!(agent_id, "codex"),
        other => panic!("unexpected logout: {other:?}"),
    }

    let _ = Uuid::nil();
    let _ = c
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await;
    harness.shutdown().await;
}
