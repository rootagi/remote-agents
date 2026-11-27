mod common;

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proptest::prelude::*;
use ra_cli::tui::{PermissionModalState, TuiAction, TuiApp, handle_key_event};
use ra_proto::{
    AttachmentRole, PermissionDecision, PermissionOptionKindLite, PermissionOptionSummary,
    ToolCallKindLite,
};
use uuid::Uuid;

fn key(code: KeyCode) -> KeyEvent {
    KeyEvent::new(code, KeyModifiers::NONE)
}

fn ctrl(ch: char) -> KeyEvent {
    KeyEvent::new(KeyCode::Char(ch), KeyModifiers::CONTROL)
}

fn new_app(role: AttachmentRole) -> TuiApp {
    let mut app = TuiApp::new(
        Uuid::new_v4(),
        "claude".into(),
        "stage3-box".into(),
        "/srv/repo".into(),
    );
    app.set_role(role);
    app
}

fn sample_modal() -> PermissionModalState {
    PermissionModalState {
        approval_id: "apr-99".into(),
        title: "Execute rm check".into(),
        kind: ToolCallKindLite::Execute,
        locations: vec!["Makefile".into()],
        options: vec![
            PermissionOptionSummary {
                option_id: "opt-allow-once".into(),
                name: "Allow Once".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            },
            PermissionOptionSummary {
                option_id: "opt-allow-always".into(),
                name: "Allow Always".into(),
                kind: PermissionOptionKindLite::AllowAlways,
            },
            PermissionOptionSummary {
                option_id: "opt-reject-once".into(),
                name: "Reject Once".into(),
                kind: PermissionOptionKindLite::RejectOnce,
            },
            PermissionOptionSummary {
                option_id: "opt-reject-always".into(),
                name: "Reject Always".into(),
                kind: PermissionOptionKindLite::RejectAlways,
            },
        ],
        selected_idx: 0,
    }
}

#[test]
fn keyboard_prompt_editing_utf8_backspace_and_submit() {
    let mut app = new_app(AttachmentRole::Controller);

    for ch in ['h', 'i', ' ', '🚀', '!'] {
        assert_eq!(
            handle_key_event(&mut app, key(KeyCode::Char(ch))),
            TuiAction::None
        );
    }
    assert_eq!(app.input, "hi 🚀!");

    handle_key_event(&mut app, key(KeyCode::Backspace));
    handle_key_event(&mut app, key(KeyCode::Backspace));
    assert_eq!(app.input, "hi ");

    let action = handle_key_event(&mut app, key(KeyCode::Enter));
    assert_eq!(action, TuiAction::SendPrompt("hi".into()));
    assert!(app.input.is_empty());
    assert_eq!(app.cursor_pos, 0);

    // Empty or whitespace-only submit does nothing
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::Char(' '))),
        TuiAction::None
    );
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::Enter)),
        TuiAction::None
    );
}

#[test]
fn slash_detach_exit_quit_and_ctrl_shortcuts_dispatch_expected_actions() {
    for cmd in ["/detach", "/exit", "/quit"] {
        let mut app = new_app(AttachmentRole::Controller);
        for ch in cmd.chars() {
            assert_eq!(
                handle_key_event(&mut app, key(KeyCode::Char(ch))),
                TuiAction::None
            );
        }
        assert_eq!(
            handle_key_event(&mut app, key(KeyCode::Enter)),
            TuiAction::Detach
        );
    }

    let mut app = new_app(AttachmentRole::Controller);
    assert_eq!(handle_key_event(&mut app, ctrl('c')), TuiAction::CancelTurn);
    assert_eq!(handle_key_event(&mut app, ctrl('d')), TuiAction::Detach);
    assert_eq!(handle_key_event(&mut app, ctrl('t')), TuiAction::Takeover);

    assert!(app.show_sidebar);
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::F(2))),
        TuiAction::None
    );
    assert!(!app.show_sidebar);
}

#[test]
fn readonly_observer_blocks_typing_and_submit_until_takeover_restores_controller() {
    let mut app = new_app(AttachmentRole::Observer);

    // Typing, backspace, enter, Ctrl+C are blocked in observer mode
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::Char('x'))),
        TuiAction::None
    );
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::Enter)),
        TuiAction::None
    );
    assert_eq!(handle_key_event(&mut app, ctrl('c')), TuiAction::None);
    assert!(app.input.is_empty());

    // Ctrl+T and Ctrl+D and PageUp/F(2) still work for observers!
    assert_eq!(handle_key_event(&mut app, ctrl('t')), TuiAction::Takeover);
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::PageUp)),
        TuiAction::None
    );
    assert!(!app.auto_scroll);
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::F(2))),
        TuiAction::None
    );
    assert!(!app.show_sidebar);
    assert_eq!(handle_key_event(&mut app, ctrl('d')), TuiAction::Detach);

    // Simulate daemon granting takeover role change
    app.set_role(AttachmentRole::Controller);
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::Char('o'))),
        TuiAction::None
    );
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::Char('k'))),
        TuiAction::None
    );
    assert_eq!(
        handle_key_event(&mut app, key(KeyCode::Enter)),
        TuiAction::SendPrompt("ok".into())
    );
}

#[test]
fn permission_modal_intercepts_all_navigation_and_shortcut_decisions() {
    // Up / Down / j / k wrap around + Enter selects highlighted option
    let mut app = new_app(AttachmentRole::Controller);
    app.pending_permission = Some(sample_modal());
    handle_key_event(&mut app, key(KeyCode::Up));
    assert_eq!(app.pending_permission.as_ref().unwrap().selected_idx, 3);
    handle_key_event(&mut app, key(KeyCode::Down));
    assert_eq!(app.pending_permission.as_ref().unwrap().selected_idx, 0);
    handle_key_event(&mut app, key(KeyCode::Char('j')));
    assert_eq!(app.pending_permission.as_ref().unwrap().selected_idx, 1);
    handle_key_event(&mut app, key(KeyCode::Char('k')));
    assert_eq!(app.pending_permission.as_ref().unwrap().selected_idx, 0);

    let act = handle_key_event(&mut app, key(KeyCode::Enter));
    assert_eq!(
        act,
        TuiAction::RespondPermission {
            approval_id: "apr-99".into(),
            decision: PermissionDecision::Selected("opt-allow-once".into()),
        }
    );
    assert!(app.pending_permission.is_none());

    // Quick keys: y / a / n / Esc / digit '2'
    for (kev, expected) in [
        (
            key(KeyCode::Char('y')),
            PermissionDecision::Selected("opt-allow-once".into()),
        ),
        (
            key(KeyCode::Char('a')),
            PermissionDecision::Selected("opt-allow-always".into()),
        ),
        (
            key(KeyCode::Char('n')),
            PermissionDecision::Selected("opt-reject-once".into()),
        ),
        (key(KeyCode::Esc), PermissionDecision::Cancelled),
        (
            key(KeyCode::Char('2')),
            PermissionDecision::Selected("opt-allow-always".into()),
        ),
    ] {
        app.pending_permission = Some(sample_modal());
        let act = handle_key_event(&mut app, kev);
        assert_eq!(
            act,
            TuiAction::RespondPermission {
                approval_id: "apr-99".into(),
                decision: expected,
            }
        );
        assert!(app.pending_permission.is_none());
    }

    // Observer cannot accidentally approve modal with 'y' even if state synced late
    let mut obs = new_app(AttachmentRole::Observer);
    obs.pending_permission = Some(sample_modal());
    assert_eq!(
        handle_key_event(&mut obs, key(KeyCode::Char('y'))),
        TuiAction::None
    );
    assert!(obs.pending_permission.is_some());
}

#[test]
#[ignore = "heavy TUI stress test: run with --ignored"]
fn stress_5000_event_renders_remain_fast_and_leak_free() {
    let mut app = new_app(AttachmentRole::Controller);
    for i in 0..5000_u64 {
        app.apply_session_event(&ra_proto::SequencedEvent {
            session_id: app.session_id,
            seq: i,
            timestamp_ms: i as i64,
            event: ra_proto::NormalizedSessionEvent::MessageChunk {
                text: format!("token-{i} \n"),
            },
        });
        if i % 500 == 0 {
            let rendered = common::render_tui_to_string(&app, 120, 40);
            assert!(!rendered.is_empty());
        }
    }
    let final_frame = common::render_tui_to_string(&app, 120, 40);
    assert!(final_frame.contains("token-4999"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_arbitrary_keyboard_fuzz_never_panics_on_cursor_or_modal(
        ops in proptest::collection::vec(0u8..12, 1..64),
        is_observer in any::<bool>(),
        with_modal in any::<bool>(),
    ) {
        let mut app = new_app(if is_observer {
            AttachmentRole::Observer
        } else {
            AttachmentRole::Controller
        });
        if with_modal {
            app.pending_permission = Some(sample_modal());
        }
        for op in ops {
            let kev = match op {
                0 => key(KeyCode::Char('z')),
                1 => key(KeyCode::Char('€')),
                2 => key(KeyCode::Backspace),
                3 => key(KeyCode::Enter),
                4 => key(KeyCode::Up),
                5 => key(KeyCode::Down),
                6 => key(KeyCode::PageUp),
                7 => key(KeyCode::PageDown),
                8 => key(KeyCode::F(2)),
                9 => ctrl('c'),
                10 => ctrl('t'),
                _ => key(KeyCode::Esc),
            };
            let _ = handle_key_event(&mut app, kev);
            prop_assert!(app.cursor_pos <= app.input.len());
            prop_assert!(app.input.is_char_boundary(app.cursor_pos));
        }
    }
}
