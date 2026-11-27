mod common;

use common::render_tui_to_string;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_cli::tui::{PermissionModalState, TranscriptKind, TuiAction, TuiApp, handle_key_event};
use ra_proto::{
    AttachmentRole, AuthMode, NormalizedSessionEvent, PermissionDecision, PermissionOptionKindLite,
    PermissionOptionSummary, SequencedEvent, SessionStatus, ToolCallKindLite, ToolCallStatusLite,
};
use uuid::Uuid;

fn make_controller() -> TuiApp {
    let mut app = TuiApp::new(
        Uuid::parse_str("12345678-1234-1234-1234-1234567890ab").unwrap(),
        "claude".into(),
        "stage3-node".into(),
        "/srv/project".into(),
    );
    app.set_role(AttachmentRole::Controller);
    app.set_auth_mode(AuthMode::RemoteStorage);
    app
}

#[test]
fn tui_tool_call_window_truncates_to_latest_8_in_sidebar_and_updates_in_place() {
    let mut app = make_controller();
    let sid = app.session_id;

    for i in 1..=12_u64 {
        app.apply_session_event(&SequencedEvent {
            session_id: sid,
            seq: i,
            timestamp_ms: i as i64,
            event: NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id: format!("tc-{i}"),
                title: Some(format!("ToolOp-{i:02}")),
                kind: Some(ToolCallKindLite::Read),
                status: Some(ToolCallStatusLite::Completed),
                detail: None,
                locations: vec![],
            },
        });
    }
    assert_eq!(app.tool_calls.len(), 12);

    // Scroll transcript well past ToolOp-01 so only sidebar Tools window is visible in frame
    for j in 0..50_u32 {
        app.push_line(TranscriptKind::System, &format!("pad-line-{j}"));
    }

    let frame = render_tui_to_string(&app, 100, 36);
    // Sidebar renders the most recent 8 tools (rev().take(8) -> ToolOp-05..=ToolOp-12)
    assert!(frame.contains("ToolOp-12"));
    assert!(frame.contains("ToolOp-05"));
    assert!(!frame.contains("ToolOp-01"));
    assert!(!frame.contains("ToolOp-04"));
}

#[test]
fn tui_multibyte_backspace_handles_ascii_latin_cjk_and_emoji_sequences() {
    let mut app = make_controller();
    for ch in "aé中🚀".chars() {
        app.insert_char(ch);
    }
    assert_eq!(app.input, "aé中🚀");
    assert_eq!(app.cursor_pos, "aé中🚀".len());

    app.backspace();
    assert_eq!(app.input, "aé中");
    app.backspace();
    assert_eq!(app.input, "aé");
    app.backspace();
    assert_eq!(app.input, "a");
    app.backspace();
    assert!(app.input.is_empty());
    // Extra backspace on empty input is a safe no-op
    app.backspace();
    assert_eq!(app.cursor_pos, 0);
}

#[test]
fn tui_controller_changed_event_toggles_role_status_banner_for_takeover_flows() {
    let mut app = make_controller();
    let sid = app.session_id;
    app.set_role(AttachmentRole::Observer);

    app.apply_session_event(&SequencedEvent {
        session_id: sid,
        seq: 1,
        timestamp_ms: 10,
        event: NormalizedSessionEvent::ControllerChanged {
            new_controller: Some("my-client-id".into()),
            reason: "explicit --takeover granted".into(),
        },
    });
    assert!(
        app.status_banner
            .as_deref()
            .unwrap()
            .contains("explicit --takeover granted")
    );

    // StateChanged to Interrupted updates session status badge in header
    app.apply_session_event(&SequencedEvent {
        session_id: sid,
        seq: 2,
        timestamp_ms: 20,
        event: NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Interrupted,
            detail: Some("daemon restart recovery".into()),
        },
    });
    assert_eq!(app.session_status, SessionStatus::Interrupted);
    let rendered = render_tui_to_string(&app, 96, 20);
    assert!(rendered.contains("status: Interrupted"));
    assert!(rendered.contains("daemon restart recovery"));
}

#[test]
fn tui_render_empty_transcript_lines_and_modal_fallbacks() {
    let mut app = make_controller();
    app.push_line(TranscriptKind::Agent, "");
    app.push_line(TranscriptKind::Agent, "line1\n\nline3");
    let rendered = render_tui_to_string(&app, 80, 20);
    assert!(rendered.contains("line1"));
    assert!(rendered.contains("line3"));

    // Permission modal with missing AllowOnce uses AllowAlways on 'y' fallback, and Cancelled on 'n' without RejectOnce
    app.pending_permission = Some(PermissionModalState {
        approval_id: "apr-fb".into(),
        title: "Fallback options".into(),
        kind: ToolCallKindLite::Fetch,
        locations: vec!["https://example.org".into()],
        options: vec![PermissionOptionSummary {
            option_id: "only-always".into(),
            name: "Allow Always".into(),
            kind: PermissionOptionKindLite::AllowAlways,
        }],
        selected_idx: 0,
    });
    assert_eq!(
        handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE)
        ),
        TuiAction::RespondPermission {
            approval_id: "apr-fb".into(),
            decision: PermissionDecision::Selected("only-always".into()),
        }
    );

    app.pending_permission = Some(PermissionModalState {
        approval_id: "apr-fb2".into(),
        title: "No reject option".into(),
        kind: ToolCallKindLite::Fetch,
        locations: vec![],
        options: vec![PermissionOptionSummary {
            option_id: "only-allow".into(),
            name: "Allow Once".into(),
            kind: PermissionOptionKindLite::AllowOnce,
        }],
        selected_idx: 0,
    });
    assert_eq!(
        handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char('n'), KeyModifiers::NONE)
        ),
        TuiAction::RespondPermission {
            approval_id: "apr-fb2".into(),
            decision: PermissionDecision::Cancelled,
        }
    );
}
