mod common;

use common::render_tui_to_string;
use proptest::prelude::*;
use ra_cli::tui::{PermissionModalState, TranscriptKind, TuiApp};
use ra_proto::{
    AttachmentRole, AuthMode, NormalizedSessionEvent, PermissionDecision, PermissionOptionKindLite,
    PermissionOptionSummary, SequencedEvent, SessionStatus, ToolCallKindLite, ToolCallStatusLite,
    WorkspaceInfo,
};
use uuid::Uuid;

fn sample_app(role: AttachmentRole, auth_mode: AuthMode) -> TuiApp {
    let mut app = TuiApp::new(
        Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap(),
        "codex".into(),
        "prod-gpu-01".into(),
        "/srv/repo".into(),
    );
    app.set_role(role);
    app.set_auth_mode(auth_mode);
    app.worktree_name = Some("feat-stage3".into());
    app.apply_workspace_info(&WorkspaceInfo {
        requested_path: "/srv/repo".into(),
        canonical_path: "/srv/repo".into(),
        exists: true,
        is_dir: true,
        readable: true,
        writable: true,
        git_root: Some("/srv/repo".into()),
        git_branch: Some("main".into()),
        git_dirty: Some(true),
        git_ahead: Some(2),
        git_behind: Some(1),
        git_changed_files: Some(4),
        preferred_agent: Some("codex".into()),
        additional_directories: vec![],
        allow_read_outside_workspace: false,
    });
    app
}

fn push_seq(app: &mut TuiApp, seq: u64, event: NormalizedSessionEvent) {
    app.apply_session_event(&SequencedEvent {
        session_id: app.session_id,
        seq,
        timestamp_ms: (seq as i64) * 100,
        event,
    });
}

#[test]
fn tui_renders_controller_vs_readonly_and_auth_badges_and_git_sidebar() {
    let mut ctrl_app = sample_app(AttachmentRole::Controller, AuthMode::LocalBroker);
    ctrl_app.set_connection_state(true, None);
    push_seq(
        &mut ctrl_app,
        1,
        NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: None,
        },
    );
    push_seq(
        &mut ctrl_app,
        2,
        NormalizedSessionEvent::UserMessage {
            text: "implement stage 3".into(),
        },
    );
    push_seq(
        &mut ctrl_app,
        3,
        NormalizedSessionEvent::MessageChunk {
            text: "Working on workspace crates.".into(),
        },
    );
    push_seq(
        &mut ctrl_app,
        4,
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["Audit mux v3".into(), "Run tests".into()],
        },
    );
    push_seq(
        &mut ctrl_app,
        5,
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-1".into(),
            title: Some("Edit src/lib.rs".into()),
            kind: Some(ToolCallKindLite::Edit),
            status: Some(ToolCallStatusLite::Completed),
            detail: None,
            locations: vec!["src/lib.rs".into()],
        },
    );

    let out = render_tui_to_string(&ctrl_app, 100, 28);
    assert!(out.contains("codex"), "missing agent badge:\n{out}");
    assert!(out.contains("prod-gpu-01"), "missing host:\n{out}");
    assert!(
        out.contains("git:main*"),
        "missing dirty git branch:\n{out}"
    );
    assert!(
        out.contains("wt:feat-stage3"),
        "missing worktree badge:\n{out}"
    );
    assert!(
        out.contains("Controller"),
        "missing Controller badge:\n{out}"
    );
    assert!(
        out.contains("[Model B Broker]"),
        "missing Broker badge:\n{out}"
    );
    assert!(
        out.contains("[SSH OK]"),
        "missing connected indicator:\n{out}"
    );
    assert!(
        out.contains("Audit mux v3"),
        "missing plan item in sidebar:\n{out}"
    );
    assert!(
        out.contains("Edit src/lib.rs"),
        "missing tool call in sidebar:\n{out}"
    );
    assert!(
        out.contains("you> implement stage 3"),
        "missing prompt:\n{out}"
    );
    assert!(
        out.contains("Working on workspace crates."),
        "missing agent chunk:\n{out}"
    );

    // ReadOnly observer + reconnecting banner + Model A
    let mut obs_app = sample_app(AttachmentRole::Observer, AuthMode::RemoteStorage);
    obs_app.set_connection_state(false, Some(4.2));
    let obs_out = render_tui_to_string(&obs_app, 100, 28);
    assert!(
        obs_out.contains("ReadOnly"),
        "missing ReadOnly badge:\n{obs_out}"
    );
    assert!(
        obs_out.contains("Model A"),
        "missing Model A badge:\n{obs_out}"
    );
    assert!(
        obs_out.contains("[Reconnecting 4.2s]"),
        "missing reconnect timer:\n{obs_out}"
    );
    assert!(
        obs_out.contains("observer mode: input disabled"),
        "missing observer disabled box:\n{obs_out}"
    );
}

#[test]
fn tui_renders_permission_modal_overlay_with_options_and_locations() {
    let mut app = sample_app(AttachmentRole::Controller, AuthMode::LocalBroker);
    app.pending_permission = Some(PermissionModalState {
        approval_id: "apr-42".into(),
        title: "Run cargo test --workspace".into(),
        kind: ToolCallKindLite::Execute,
        locations: vec!["crates/ra-daemon/src/server.rs".into()],
        options: vec![
            PermissionOptionSummary {
                option_id: "allow_once".into(),
                name: "Allow Once".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            },
            PermissionOptionSummary {
                option_id: "allow_always".into(),
                name: "Always Allow".into(),
                kind: PermissionOptionKindLite::AllowAlways,
            },
            PermissionOptionSummary {
                option_id: "reject_once".into(),
                name: "Deny".into(),
                kind: PermissionOptionKindLite::RejectOnce,
            },
        ],
        selected_idx: 1,
    });

    let out = render_tui_to_string(&app, 100, 28);
    assert!(out.contains("Permission Request"));
    assert!(out.contains("Run cargo test --workspace"));
    assert!(out.contains("crates/ra-daemon/src/server.rs"));
    assert!(out.contains("[1] Allow Once"));
    assert!(out.contains("> [2] Always Allow"));
    assert!(out.contains("[3] Deny"));
    assert!(out.contains("[Enter] confirm"));
}

#[test]
fn tui_handles_narrow_and_degenerate_terminal_sizes_without_panic_and_hides_sidebar_under_72_cols()
{
    let mut app = sample_app(AttachmentRole::Controller, AuthMode::RemoteStorage);
    push_seq(
        &mut app,
        1,
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["SIDEBAR_ONLY_SENTINEL".into()],
        },
    );

    // Narrow 60x18 hides sidebar (`area.width < 72`)
    let narrow = render_tui_to_string(&app, 60, 18);
    assert!(!narrow.contains("SIDEBAR_ONLY_SENTINEL"));

    // Wide 80x24 shows sidebar when show_sidebar=true
    let wide = render_tui_to_string(&app, 80, 24);
    assert!(wide.contains("SIDEBAR_ONLY_SENTINEL"));

    // Toggle sidebar off even on wide 120x30 terminal
    app.show_sidebar = false;
    let toggled_off = render_tui_to_string(&app, 120, 30);
    assert!(!toggled_off.contains("SIDEBAR_ONLY_SENTINEL"));

    // Extreme small terminals (`0x0`, `1x1`, `3x3`, `10x5`, `200x60`) never panic
    for (w, h) in [(0, 0), (1, 1), (3, 3), (10, 5), (40, 12), (200, 60)] {
        let _ = render_tui_to_string(&app, w, h);
    }
}

#[test]
fn tui_sanitizes_ansi_osc_and_bidi_escape_payloads_before_terminal_draw() {
    let mut app = sample_app(AttachmentRole::Controller, AuthMode::RemoteStorage);
    app.push_line(
        TranscriptKind::Agent,
        "prefix \x1b[31mRED\x1b[0m \x1b]52;c;ZXZpbA==\x07 middle \u{202E}evil\u{202C} suffix",
    );
    push_seq(
        &mut app,
        1,
        NormalizedSessionEvent::Notice {
            level: "warn".into(),
            message: "\x1b[2Jclear-screen-attack".into(),
        },
    );
    push_seq(
        &mut app,
        2,
        NormalizedSessionEvent::AgentExited {
            exit_code: Some(137),
            stderr_tail: "\x1b[31mkilled by oom\x1b[0m".into(),
        },
    );
    push_seq(
        &mut app,
        3,
        NormalizedSessionEvent::DetachedByTakeover {
            by_client: "\x1b[5mattacker\x1b[0m".into(),
        },
    );

    let out = render_tui_to_string(&app, 120, 30);
    assert!(!out.contains('\x1b'), "ESC leaked to TUI buffer:\n{out}");
    assert!(!out.contains('\u{202E}'), "BiDi RLO leaked:\n{out}");
    assert!(!out.contains("52;c;"), "OSC52 body leaked:\n{out}");
    assert!(out.contains("clear-screen-attack"));
    assert!(out.contains("killed by oom"));
    assert!(out.contains("Controller lease revoked by takeover"));
}

#[test]
fn tui_streams_and_coalesces_chunks_and_scrolls_transcript() {
    let mut app = sample_app(AttachmentRole::Controller, AuthMode::RemoteStorage);
    for word in ["alpha ", "beta ", "gamma"] {
        push_seq(
            &mut app,
            1,
            NormalizedSessionEvent::MessageChunk { text: word.into() },
        );
    }
    // Same-kind chunks coalesce into a single TranscriptLine
    assert_eq!(app.transcript.len(), 1);
    assert_eq!(app.transcript[0].text, "alpha beta gamma");

    // Push 40 lines to exercise scroll clamping & auto-scroll override
    for i in 0..40 {
        app.push_line(TranscriptKind::System, &format!("line-{i:02}"));
    }
    let bottom = render_tui_to_string(&app, 90, 20);
    assert!(bottom.contains("line-39"));
    assert!(!bottom.contains("line-00"));

    app.scroll_up(100);
    assert!(!app.auto_scroll);
    let scrolled = render_tui_to_string(&app, 90, 20);
    assert!(!scrolled.is_empty());

    // Permission resolved clears modal
    push_seq(
        &mut app,
        10,
        NormalizedSessionEvent::PermissionRequested {
            approval_id: "apr-1".into(),
            tool_call_id: "tc-1".into(),
            title: "Write file".into(),
            kind: ToolCallKindLite::Edit,
            locations: vec![],
            options: vec![PermissionOptionSummary {
                option_id: "yes".into(),
                name: "Yes".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            }],
        },
    );
    assert!(app.pending_permission.is_some());
    push_seq(
        &mut app,
        11,
        NormalizedSessionEvent::PermissionResolved {
            approval_id: "apr-1".into(),
            decision: PermissionDecision::Selected("yes".into()),
        },
    );
    assert!(app.pending_permission.is_none());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_tui_render_handles_arbitrary_sizes_and_dirty_text(
        width in 1u16..=180,
        height in 1u16..=60,
        chunks in proptest::collection::vec(".*", 0..12),
    ) {
        let mut app = sample_app(AttachmentRole::Controller, AuthMode::LocalBroker);
        for c in chunks {
            app.push_line(TranscriptKind::Agent, &c);
        }
        let rendered = render_tui_to_string(&app, width, height);
        for line in &app.transcript {
            let has_esc = line.text.contains('\x1b');
            let has_rlo = line.text.contains('\u{202E}');
            prop_assert!(!has_esc);
            prop_assert!(!has_rlo);
        }
        prop_assert_eq!(rendered.split('\n').count(), usize::from(height));
    }
}
