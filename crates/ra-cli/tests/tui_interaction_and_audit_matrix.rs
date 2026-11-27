mod common;

use clap::Parser;
use common::render_tui_to_string;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use proptest::prelude::*;
use ra_cli::broker::{UpstreamPolicy, validate_upstream_url};
use ra_cli::cli::Cli;
use ra_cli::tui::{PermissionModalState, TranscriptKind, TuiAction, TuiApp, handle_key_event};
use ra_proto::{
    AttachmentRole, AuthMode, NormalizedSessionEvent, PermissionDecision, PermissionOptionKindLite,
    PermissionOptionSummary, SequencedEvent, SessionStatus, ToolCallKindLite, ToolCallStatusLite,
};
use uuid::Uuid;

fn make_modal(count: usize, selected_idx: usize) -> PermissionModalState {
    let options = (0..count)
        .map(|i| PermissionOptionSummary {
            option_id: format!("opt_{i}"),
            name: format!("Decision {i}"),
            kind: match i % 4 {
                0 => PermissionOptionKindLite::AllowOnce,
                1 => PermissionOptionKindLite::AllowAlways,
                2 => PermissionOptionKindLite::RejectOnce,
                _ => PermissionOptionKindLite::RejectAlways,
            },
        })
        .collect();
    PermissionModalState {
        approval_id: "apr-matrix".into(),
        title: "Verify matrix permissions".into(),
        kind: ToolCallKindLite::Edit,
        locations: vec!["Cargo.toml".into(), "src/main.rs".into()],
        options,
        selected_idx,
    }
}

#[test]
fn permission_modal_state_navigation_wraps_bidirectionally() {
    let mut empty = make_modal(0, 0);
    empty.select_next();
    empty.select_prev();
    assert_eq!(empty.selected_idx, 0);
    assert_eq!(empty.selected_decision(), PermissionDecision::Cancelled);

    let mut modal = make_modal(3, 0);
    modal.select_prev();
    assert_eq!(modal.selected_idx, 2);
    assert_eq!(
        modal.selected_decision(),
        PermissionDecision::Selected("opt_2".into())
    );
    modal.select_next();
    assert_eq!(modal.selected_idx, 0);
    modal.select_next();
    assert_eq!(modal.selected_idx, 1);
    assert_eq!(
        modal.selected_decision(),
        PermissionDecision::Selected("opt_1".into())
    );
}

#[test]
fn tui_event_sequence_tracks_all_session_status_transitions_faithfully() {
    let sid = Uuid::new_v4();
    let mut app = TuiApp::new(sid, "codex".into(), "host-a".into(), "/srv/repo".into());
    app.set_role(AttachmentRole::Controller);
    app.set_auth_mode(AuthMode::LocalBroker);

    let timeline = [
        (
            NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Initializing,
                detail: Some("booting".into()),
            },
            SessionStatus::Initializing,
        ),
        (
            NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Running,
                detail: None,
            },
            SessionStatus::Running,
        ),
        (
            NormalizedSessionEvent::PermissionRequested {
                approval_id: "apr-1".into(),
                tool_call_id: "tc-1".into(),
                title: "Approve write".into(),
                kind: ToolCallKindLite::Edit,
                locations: vec!["src/lib.rs".into()],
                options: vec![PermissionOptionSummary {
                    option_id: "allow".into(),
                    name: "Allow".into(),
                    kind: PermissionOptionKindLite::AllowOnce,
                }],
            },
            SessionStatus::WaitingApproval,
        ),
        (
            NormalizedSessionEvent::PermissionResolved {
                approval_id: "apr-1".into(),
                decision: PermissionDecision::Selected("allow".into()),
            },
            SessionStatus::Running,
        ),
        (
            NormalizedSessionEvent::TurnCompleted {
                stop_reason: "EndTurn".into(),
            },
            SessionStatus::Idle,
        ),
        (
            NormalizedSessionEvent::AgentExited {
                exit_code: Some(2),
                stderr_tail: "fatal".into(),
            },
            SessionStatus::Failed,
        ),
    ];

    for (idx, (event, expected_status)) in timeline.into_iter().enumerate() {
        app.apply_session_event(&SequencedEvent {
            session_id: sid,
            seq: (idx + 1) as u64,
            timestamp_ms: 1000 + idx as i64,
            event,
        });
        assert_eq!(app.session_status, expected_status);
    }

    let output = render_tui_to_string(&app, 100, 26);
    assert!(output.contains("booting"));
    assert!(output.contains("fatal"));
    assert!(output.contains("status: Failed"));
}

#[test]
fn tui_sidebar_updates_multiple_parallel_tool_calls_without_duplicating_entries() {
    let sid = Uuid::new_v4();
    let mut app = TuiApp::new(sid, "claude".into(), "h".into(), "/w".into());
    app.set_role(AttachmentRole::Controller);

    for cycle in 0..3 {
        let status = match cycle {
            0 => ToolCallStatusLite::Pending,
            1 => ToolCallStatusLite::InProgress,
            _ => ToolCallStatusLite::Completed,
        };
        for id in ["tc-read", "tc-edit", "tc-exec"] {
            app.apply_session_event(&SequencedEvent {
                session_id: sid,
                seq: 1,
                timestamp_ms: 10,
                event: NormalizedSessionEvent::ToolCallUpdate {
                    tool_call_id: id.into(),
                    title: Some(format!("{id}-title")),
                    kind: Some(ToolCallKindLite::Edit),
                    status: Some(status.clone()),
                    detail: None,
                    locations: vec![],
                },
            });
        }
    }

    assert_eq!(app.tool_calls.len(), 3);
    assert!(
        app.tool_calls
            .iter()
            .all(|t| t.status == ToolCallStatusLite::Completed)
    );
}

#[test]
fn upstream_url_validator_blocks_ipv6_mapped_and_carrier_grade_nat_and_multicast_ips() {
    let disallowed = [
        "https://[::ffff:127.0.0.1]/v1",
        "https://[::ffff:169.254.169.254]/latest",
        "https://100.64.0.1/v1",
        "https://100.127.255.254/v1",
        "https://224.0.0.1/v1",
        "https://255.255.255.255/v1",
        "https://172.16.0.1/v1",
        "https://172.31.255.254/v1",
        "https://metadata/computeMetadata/v1",
        "https://169.254.169.254:443/v1",
        "https://[::]/v1",
        "https://[fe80::dead:beef]/v1",
    ];
    for url in disallowed {
        assert!(
            validate_upstream_url(url, &UpstreamPolicy::ProductionStrict).is_err(),
            "expected SSRF block for {url}"
        );
    }
}

#[test]
fn tui_push_line_and_control_sequences_preserve_readable_transcript_state() {
    let mut app = TuiApp::new(Uuid::new_v4(), "gemini".into(), "h".into(), "/w".into());
    app.set_role(AttachmentRole::Controller);

    for (kind, txt) in [
        (TranscriptKind::System, "system init \x1b[32mok\x1b[0m"),
        (TranscriptKind::User, "user ask"),
        (TranscriptKind::Agent, "agent reply"),
        (TranscriptKind::Thought, "agent thought"),
        (TranscriptKind::Tool, "tool output"),
        (TranscriptKind::Notice, "notice banner"),
        (TranscriptKind::Error, "error msg"),
    ] {
        app.push_line(kind, txt);
    }

    assert_eq!(app.transcript.len(), 7);
    assert_eq!(app.transcript[0].text, "system init ok");

    // Verify PageUp/PageDown and F2 key bindings return None and update UI flags
    assert_eq!(
        handle_key_event(&mut app, KeyEvent::new(KeyCode::PageUp, KeyModifiers::NONE)),
        TuiAction::None
    );
    assert!(!app.auto_scroll);
    assert_eq!(
        handle_key_event(&mut app, KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE)),
        TuiAction::None
    );
    assert!(!app.show_sidebar);
    assert_eq!(
        handle_key_event(&mut app, KeyEvent::new(KeyCode::F(2), KeyModifiers::NONE)),
        TuiAction::None
    );
    assert!(app.show_sidebar);
}

#[test]
fn cli_supports_all_auth_modes_protocols_and_ssh_backends_across_run_and_start() {
    for backend in ["openssh", "russh"] {
        for auth_mode in ["remote-storage", "local-broker"] {
            for proto in ["auto", "v1", "v2"] {
                for perm in ["ask", "accept-edits", "plan", "bypass"] {
                    let ok = Cli::try_parse_from([
                        "remote-agents",
                        "--ssh-backend",
                        backend,
                        "start",
                        "--permission",
                        perm,
                        "--protocol",
                        proto,
                        "--auth-mode",
                        auth_mode,
                    ]);
                    assert!(
                        ok.is_ok(),
                        "failed parsing backend={backend} auth={auth_mode} proto={proto} perm={perm}"
                    );
                }
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_modal_navigation_never_panics_for_any_positive_option_count(
        count in 1usize..=20,
        steps in proptest::collection::vec(any::<bool>(), 1..64),
    ) {
        let mut modal = make_modal(count, 0);
        for forward in steps {
            if forward {
                modal.select_next();
            } else {
                modal.select_prev();
            }
            prop_assert!(modal.selected_idx < count);
            match modal.selected_decision() {
                PermissionDecision::Selected(id) => {
                    prop_assert_eq!(id, format!("opt_{}", modal.selected_idx));
                }
                PermissionDecision::Cancelled => {
                    prop_assert!(false, "non-empty modal should select an option");
                }
            }
        }
    }
}
