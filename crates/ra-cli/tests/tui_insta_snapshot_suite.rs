mod common;

use common::render_tui_to_string;
use insta::assert_snapshot;
use ra_cli::tui::{PermissionModalState, TranscriptKind, TuiApp};
use ra_proto::{
    AttachmentRole, AuthMode, NormalizedSessionEvent, PermissionOptionKindLite,
    PermissionOptionSummary, SequencedEvent, SessionStatus, ToolCallKindLite, ToolCallStatusLite,
    WorkspaceInfo,
};
use uuid::Uuid;

fn fixture_app(role: AttachmentRole, auth_mode: AuthMode) -> TuiApp {
    let sid = Uuid::parse_str("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee").unwrap();
    let mut app = TuiApp::new(
        sid,
        "codex".into(),
        "prod-bastion".into(),
        "/srv/app".into(),
    );
    app.set_role(role);
    app.set_auth_mode(auth_mode);
    app.set_connection_state(true, None);
    app.worktree_name = Some("wt-stage3".into());
    app.apply_workspace_info(&WorkspaceInfo {
        requested_path: "/srv/app".into(),
        canonical_path: "/srv/app".into(),
        exists: true,
        is_dir: true,
        readable: true,
        writable: true,
        git_root: Some("/srv/app".into()),
        git_branch: Some("release/v3".into()),
        git_dirty: Some(true),
        git_ahead: Some(1),
        git_behind: Some(0),
        git_changed_files: Some(3),
        preferred_agent: Some("codex".into()),
        additional_directories: vec![],
        allow_read_outside_workspace: false,
    });
    app
}

#[test]
fn insta_snapshot_tui_controller_with_plan_tools_and_streaming_transcript() {
    let mut app = fixture_app(AttachmentRole::Controller, AuthMode::LocalBroker);
    let sid = app.session_id;
    let events = [
        NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: None,
        },
        NormalizedSessionEvent::UserMessage {
            text: "Audit broker HTTP tunnel and run unit tests".into(),
        },
        NormalizedSessionEvent::ThoughtChunk {
            text: "Inspecting ra-cli/src/broker.rs and running cargo test.".into(),
        },
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["Verify SSRF filter".into(), "Run test suite".into()],
        },
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-1".into(),
            title: Some("Edit broker.rs".into()),
            kind: Some(ToolCallKindLite::Edit),
            status: Some(ToolCallStatusLite::Completed),
            detail: None,
            locations: vec![],
        },
        NormalizedSessionEvent::MessageChunk {
            text: "All 19 broker proxy checks passed cleanly.".into(),
        },
    ];
    for (idx, ev) in events.into_iter().enumerate() {
        app.apply_session_event(&SequencedEvent {
            session_id: sid,
            seq: (idx + 1) as u64,
            timestamp_ms: 1000,
            event: ev,
        });
    }

    let rendered = render_tui_to_string(&app, 96, 22);
    assert_snapshot!(rendered, @r#"
     codex  @ prod-bastion git:release/v3* wt:wt-stage3 [Controller]  [Model B Broker]  [SSH OK]
     ws: /srv/app | status: Running | ACP v2
    ┌ Transcript (aaaaaaaa) ─────────────────────────────────────────┐┌ Plan ──────────────────────┐
    │you> Audit broker HTTP tunnel and run unit tests                ││• Verify SSRF filter        │
    │thought: Inspecting ra-cli/src/broker.rs and running cargo test.││• Run test suite            │
    │[Edit -> Completed] Edit broker.rs                              ││                            │
    │All 19 broker proxy checks passed cleanly.                      ││                            │
    │                                                                │└────────────────────────────┘
    │                                                                │┌ Tools ─────────────────────┐
    │                                                                ││[Completed] Edit broker.rs  │
    │                                                                ││                            │
    │                                                                ││                            │
    │                                                                ││                            │
    │                                                                │└────────────────────────────┘
    │                                                                │┌ Git ───────────────────────┐
    │                                                                ││branch: release/v3 (dirty)  │
    │                                                                ││changed files: 3            │
    │                                                                ││ahead +1 / behind -0        │
    └────────────────────────────────────────────────────────────────┘└────────────────────────────┘
    ┌ Prompt [Enter: send | Ctrl+C: cancel | Ctrl+D: detach | F2: sidebar] ────────────────────────┐
    │>                                                                                             │
    └──────────────────────────────────────────────────────────────────────────────────────────────┘
    "#);
}

#[test]
fn insta_snapshot_tui_readonly_observer_with_reconnect_countdown_and_modal() {
    let mut app = fixture_app(AttachmentRole::Observer, AuthMode::RemoteStorage);
    app.set_connection_state(false, Some(7.5));
    app.push_line(TranscriptKind::Notice, "Observing primary controller turn");
    app.pending_permission = Some(PermissionModalState {
        approval_id: "apr-modal".into(),
        title: "Execute git status".into(),
        kind: ToolCallKindLite::Execute,
        locations: vec!["/srv/app".into()],
        options: vec![
            PermissionOptionSummary {
                option_id: "allow".into(),
                name: "Allow Once".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            },
            PermissionOptionSummary {
                option_id: "deny".into(),
                name: "Reject".into(),
                kind: PermissionOptionKindLite::RejectOnce,
            },
        ],
        selected_idx: 0,
    });

    let rendered = render_tui_to_string(&app, 96, 22);
    assert!(rendered.contains("[ReadOnly]"));
    assert!(rendered.contains("[Reconnecting 7.5s]"));
    assert!(rendered.contains("Permission Request"));
    assert!(rendered.contains("Execute git status"));
    assert!(rendered.contains("> [1] Allow Once"));
}
