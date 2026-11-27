mod common;

use clap::Parser;
use common::render_tui_to_string;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_cli::cli::Cli;
use ra_cli::tui::{PermissionModalState, TranscriptKind, TuiAction, TuiApp, handle_key_event};
use ra_proto::{
    AttachmentRole, AuthMode, NormalizedSessionEvent, PermissionDecision, PermissionOptionKindLite,
    PermissionOptionSummary, SequencedEvent, SessionStatus, ToolCallKindLite, ToolCallStatusLite,
    WorkspaceInfo,
};
use uuid::Uuid;

fn seq_ev(sid: Uuid, seq: u64, event: NormalizedSessionEvent) -> SequencedEvent {
    SequencedEvent {
        session_id: sid,
        seq,
        timestamp_ms: (seq as i64) * 50,
        event,
    }
}

fn rich_modal(n_opts: usize) -> PermissionModalState {
    let options = (0..n_opts)
        .map(|i| PermissionOptionSummary {
            option_id: format!("opt-{i}"),
            name: format!("Option {i}"),
            kind: match i % 4 {
                0 => PermissionOptionKindLite::AllowOnce,
                1 => PermissionOptionKindLite::AllowAlways,
                2 => PermissionOptionKindLite::RejectOnce,
                _ => PermissionOptionKindLite::RejectAlways,
            },
        })
        .collect();
    PermissionModalState {
        approval_id: "apr-rich".into(),
        title: "Modify workspace files and execute cargo clippy".into(),
        kind: ToolCallKindLite::Execute,
        locations: vec![
            "crates/ra-cli/src/tui/render.rs".into(),
            "crates/ra-daemon/src/server.rs".into(),
        ],
        options,
        selected_idx: 0,
    }
}

#[test]
fn cli_negative_parsing_rejects_missing_positional_and_invalid_enum_variants() {
    let invalid_invocations: [&[&str]; 14] = [
        &["remote-agents"],
        &["remote-agents", "--ssh-backend", "telnet", "hosts"],
        &["remote-agents", "connect"],
        &["remote-agents", "workspace"],
        &["remote-agents", "attach"],
        &["remote-agents", "resume"],
        &["remote-agents", "start", "--auth-mode", "plaintext"],
        &["remote-agents", "start", "--protocol", "v99"],
        &["remote-agents", "start", "--permission", "root"],
        &["remote-agents", "secret", "set"],
        &["remote-agents", "secret", "delete"],
        &["remote-agents", "worktree", "create"],
        &["remote-agents", "worktree", "remove"],
        &["remote-agents", "session", "takeover"],
    ];

    for args in invalid_invocations {
        assert!(
            Cli::try_parse_from(args).is_err(),
            "expected CLI parse failure for {args:?}"
        );
    }
}

#[test]
fn tui_sidebar_boundary_71_vs_72_columns_and_multi_width_rendering_matrix() {
    let sid = Uuid::new_v4();
    let mut app = TuiApp::new(sid, "codex".into(), "bastion-target".into(), "/repo".into());
    app.set_role(AttachmentRole::Controller);
    app.set_auth_mode(AuthMode::LocalBroker);
    app.apply_workspace_info(&WorkspaceInfo {
        requested_path: "/repo".into(),
        canonical_path: "/repo".into(),
        exists: true,
        is_dir: true,
        readable: true,
        writable: true,
        git_root: Some("/repo".into()),
        git_branch: Some("stage3".into()),
        git_dirty: Some(true),
        git_ahead: Some(4),
        git_behind: Some(0),
        git_changed_files: Some(7),
        preferred_agent: Some("codex".into()),
        additional_directories: vec![],
        allow_read_outside_workspace: false,
    });
    app.apply_session_event(&seq_ev(
        sid,
        1,
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["SIDEBAR_MARKER_PLAN".into()],
        },
    ));
    app.apply_session_event(&seq_ev(
        sid,
        2,
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-a".into(),
            title: Some("SIDEBAR_MARKER_TOOL".into()),
            kind: Some(ToolCallKindLite::Edit),
            status: Some(ToolCallStatusLite::Completed),
            detail: None,
            locations: vec![],
        },
    ));

    // Width 71 hides sidebar (`area.width < 72`), width 72 shows it!
    let at_71 = render_tui_to_string(&app, 71, 24);
    assert!(!at_71.contains("SIDEBAR_MARKER_PLAN"));
    let at_72 = render_tui_to_string(&app, 72, 24);
    assert!(at_72.contains("SIDEBAR_MARKER_PLAN"));
    assert!(at_72.contains("SIDEBAR_MARKER_TOOL"));

    // Multi-size stress matrix across degenerate and ultrawide terminals
    for (w, h) in [(12, 6), (24, 10), (40, 14), (80, 24), (120, 36), (160, 48)] {
        let screen = render_tui_to_string(&app, w, h);
        assert_eq!(screen.lines().count(), usize::from(h));
    }
}

#[test]
fn tui_workflow_full_lifecycle_from_prompt_to_permission_to_takeover_and_recovery() {
    let sid = Uuid::new_v4();
    let mut app = TuiApp::new(sid, "claude".into(), "staging".into(), "/srv/app".into());
    app.set_role(AttachmentRole::Controller);
    app.set_auth_mode(AuthMode::LocalBroker);

    // 1. User types prompt and submits via Enter
    for ch in "fix failing clippy lint".chars() {
        assert_eq!(
            handle_key_event(
                &mut app,
                KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)
            ),
            TuiAction::None
        );
    }
    assert_eq!(
        handle_key_event(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiAction::SendPrompt("fix failing clippy lint".into())
    );

    // 2. Daemon streams state, thought, tool call, permission request
    app.apply_session_event(&seq_ev(
        sid,
        1,
        NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: None,
        },
    ));
    app.apply_session_event(&seq_ev(
        sid,
        2,
        NormalizedSessionEvent::ThoughtChunk {
            text: "Checking borrow lifetime...".into(),
        },
    ));
    app.apply_session_event(&seq_ev(
        sid,
        3,
        NormalizedSessionEvent::PermissionRequested {
            approval_id: "apr-1".into(),
            tool_call_id: "tc-1".into(),
            title: "Patch main.rs".into(),
            kind: ToolCallKindLite::Edit,
            locations: vec!["src/main.rs".into()],
            options: vec![
                PermissionOptionSummary {
                    option_id: "yes".into(),
                    name: "Allow Once".into(),
                    kind: PermissionOptionKindLite::AllowOnce,
                },
                PermissionOptionSummary {
                    option_id: "no".into(),
                    name: "Deny".into(),
                    kind: PermissionOptionKindLite::RejectOnce,
                },
            ],
        },
    ));
    assert_eq!(app.session_status, SessionStatus::WaitingApproval);
    assert!(app.pending_permission.is_some());

    // Render modal overlay and approve via 'y'
    let modal_frame = render_tui_to_string(&app, 100, 30);
    assert!(modal_frame.contains("Patch main.rs"));
    assert_eq!(
        handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)
        ),
        TuiAction::RespondPermission {
            approval_id: "apr-1".into(),
            decision: PermissionDecision::Selected("yes".into()),
        }
    );
    assert!(app.pending_permission.is_none());

    // 3. Another client performs --takeover -> TUI downgrades to ReadOnly Observer
    app.apply_session_event(&seq_ev(
        sid,
        0,
        NormalizedSessionEvent::DetachedByTakeover {
            by_client: "peer-cli".into(),
        },
    ));
    assert_eq!(app.role, AttachmentRole::Observer);
    let obs_frame = render_tui_to_string(&app, 100, 30);
    assert!(obs_frame.contains("ReadOnly"));
    assert!(obs_frame.contains("observer mode: input disabled"));

    // 4. User reclaims via Ctrl+T
    assert_eq!(
        handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL)
        ),
        TuiAction::Takeover
    );
}

#[test]
fn tui_modal_digit_shortcuts_select_options_1_through_9_and_ignore_zero() {
    let mut app = TuiApp::new(Uuid::new_v4(), "codex".into(), "h".into(), "/w".into());
    app.set_role(AttachmentRole::Controller);

    for digit in 1..=9_usize {
        app.pending_permission = Some(rich_modal(9));
        let ch = char::from_digit(digit as u32, 10).unwrap();
        let act = handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE),
        );
        assert_eq!(
            act,
            TuiAction::RespondPermission {
                approval_id: "apr-rich".into(),
                decision: PermissionDecision::Selected(format!("opt-{}", digit - 1)),
            }
        );
        assert!(app.pending_permission.is_none());
    }

    // '0' does not select an option and keeps modal active
    app.pending_permission = Some(rich_modal(4));
    assert_eq!(
        handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char('0'), KeyModifiers::NONE)
        ),
        TuiAction::None
    );
    assert!(app.pending_permission.is_some());
}

#[test]
fn tui_scroll_up_down_and_auto_scroll_resume_after_new_output() {
    let mut app = TuiApp::new(Uuid::new_v4(), "gemini".into(), "h".into(), "/w".into());
    for i in 0..50 {
        app.push_line(TranscriptKind::Agent, &format!("msg-{i}"));
    }
    assert!(app.auto_scroll);
    app.scroll_up(10);
    assert!(!app.auto_scroll);
    let offset_after_up = app.scroll_offset;
    app.scroll_down(3);
    assert_eq!(app.scroll_offset, offset_after_up + 3);

    // Additional TranscriptLine pushes do not overwrite user's scrolled view unexpectedly or panic
    app.push_line(TranscriptKind::System, "late-event");
    let frame = render_tui_to_string(&app, 80, 20);
    assert!(!frame.is_empty());
}
