//! Phase 4: Multi-width (60, 80, 120, 160 cols) visual & VT100 integration tests
//! for `RemoteSessionWidget`, streaming Markdown, diffs, popups, approvals, and modals.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_proto::{
    AttachmentRole, AuditAction, AuditEntry, AuthMode, AvailableCommandSummary, BrokerLlmApi,
    NormalizedSessionEvent, PermissionOptionKindLite, PermissionOptionSummary, RemoteFileMatch,
    RemoteGitDiffSummary, RemoteGitFileDiff, SessionStatus, SessionSummary, ToolCallDiffSummary,
    ToolCallKindLite,
};
use ra_tui::bridge::session_widget::{BridgeIntent, RemoteSessionWidget};
use ra_tui::remote_header::RemoteTelemetry;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use uuid::Uuid;

fn make_widget(role: AttachmentRole) -> RemoteSessionWidget {
    let mut telemetry = RemoteTelemetry::new(
        Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap(),
        "codex".into(),
        "quest@local-quest".into(),
        "/srv/repo".into(),
    );
    telemetry.role = role;
    telemetry.auth_mode = AuthMode::LocalBroker;
    telemetry.git_branch = Some("feat/tui".into());
    telemetry.git_dirty = Some(true);
    telemetry.worktree_name = Some("wt-tui".into());
    telemetry.used_tokens = Some(12_400);
    telemetry.context_size = Some(128_000);

    RemoteSessionWidget::new(telemetry, ra_tui::test_frame_requester(), false)
}

fn render_to_string(widget: &mut RemoteSessionWidget, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|f| {
            let area = f.area();
            let _ = widget.render_into(area, f.buffer_mut());
        })
        .unwrap();
    buffer_to_string(terminal.backend().buffer())
}

fn buffer_to_string(buf: &Buffer) -> String {
    let area = buf.area;
    let mut out = String::new();
    for y in area.top()..area.bottom() {
        let mut row = String::new();
        for x in area.left()..area.right() {
            row.push_str(buf[(x, y)].symbol());
        }
        out.push_str(row.trim_end());
        out.push('\n');
    }
    out
}

#[test]
fn renders_cleanly_across_standard_widths_60_80_120_160() {
    for width in [60u16, 80, 120, 160] {
        let mut widget = make_widget(AttachmentRole::Controller);
        widget.set_viewport_width(width);
        let _ = widget.apply_session_event(
            1,
            NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Running,
                detail: Some("Analyzing remote workspace".into()),
            },
        );
        let _ = widget.apply_session_event(
            2,
            NormalizedSessionEvent::MessageChunk {
                text:
                    "# Summary\n\nHere is a fix:\n\n```rust\nfn main() { println!(\"hi\"); }\n```\n"
                        .into(),
            },
        );
        let _ = widget.apply_session_event(
            3,
            NormalizedSessionEvent::TurnCompleted {
                stop_reason: "end_turn".into(),
            },
        );

        let scrollback = widget.take_pending_scrollback();
        let joined: String = scrollback
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        assert!(
            joined.contains("Summary") && joined.contains("fn main()"),
            "expected rendered markdown in scrollback at width {width}, got:\n{joined}"
        );
        assert!(
            !joined.contains("```rust"),
            "raw markdown code fence leaked into rendered output at width {width}:\n{joined}"
        );

        let rendered = render_to_string(&mut widget, width, 16);
        assert!(
            rendered.contains("[Controller]"),
            "missing controller pill at width {width}:\n{rendered}"
        );
        assert!(
            rendered.contains("quest@local-quest"),
            "missing host alias at width {width}:\n{rendered}"
        );
    }
}

#[test]
fn approval_overlay_and_deny_with_feedback_render_and_emit_intents() {
    let mut widget = make_widget(AttachmentRole::Controller);
    let _ = widget.apply_session_event(
        1,
        NormalizedSessionEvent::PermissionRequested {
            approval_id: "appr-42".into(),
            tool_call_id: "call-1".into(),
            title: "Run cargo test --workspace".into(),
            kind: ToolCallKindLite::Execute,
            locations: vec!["/srv/repo/Cargo.toml".into()],
            options: vec![
                PermissionOptionSummary {
                    option_id: "allow-once".into(),
                    name: "Allow once".into(),
                    kind: PermissionOptionKindLite::AllowOnce,
                },
                PermissionOptionSummary {
                    option_id: "allow-session".into(),
                    name: "Allow for session".into(),
                    kind: PermissionOptionKindLite::AllowAlways,
                },
                PermissionOptionSummary {
                    option_id: "reject".into(),
                    name: "Deny".into(),
                    kind: PermissionOptionKindLite::RejectOnce,
                },
            ],
        },
    );

    let screen = render_to_string(&mut widget, 100, 18);
    assert!(screen.contains("Permission required: Run cargo test --workspace"));
    assert!(screen.contains("Allow once"));
    assert!(screen.contains("No, tell the agent what to do instead"));

    // Press 'e' -> enter feedback -> Enter
    let intents = widget.handle_key_event(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE));
    assert!(intents.is_empty());
    for ch in "run only unit tests".chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let final_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        final_intents,
        vec![BridgeIntent::DenyPermissionWithFeedback {
            approval_id: "appr-42".into(),
            feedback: "run only unit tests".into(),
        }]
    );
}

#[test]
fn slash_command_and_remote_file_popups_work_cleanly() {
    let mut widget = make_widget(AttachmentRole::Controller);
    let _ = widget.apply_session_event(
        1,
        NormalizedSessionEvent::AvailableCommandsUpdated {
            commands: vec![AvailableCommandSummary {
                name: "review-pr".into(),
                description: "Review PR from ACP agent".into(),
                input_hint: Some("<id>".into()),
            }],
        },
    );

    // Type `/rev` and verify dynamic ACP command appears in popup
    for ch in "/rev".chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let screen = render_to_string(&mut widget, 100, 18);
    assert!(
        screen.contains("/review-pr"),
        "expected ACP command /review-pr in popup:\n{screen}"
    );
    let intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        intents,
        vec![BridgeIntent::SubmitPrompt("/review-pr".into())]
    );

    // Trigger remote `@file` search popup
    let mut search_intents = Vec::new();
    for ch in "inspect @src/li".chars() {
        search_intents
            .extend(widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE)));
    }
    assert!(search_intents.contains(&BridgeIntent::RequestRemoteFileSearch("src/li".into())));

    widget.set_remote_file_matches(
        "src/li",
        vec![RemoteFileMatch {
            path: "src/lib.rs".into(),
            score: 120,
            indices: Some(vec![0, 1, 2, 3, 4, 5]),
        }],
    );
    let file_screen = render_to_string(&mut widget, 100, 18);
    assert!(file_screen.contains("src/lib.rs"));

    widget.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    let submit = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        submit,
        vec![BridgeIntent::SubmitPrompt("inspect @src/lib.rs".into())]
    );
}

#[test]
fn readonly_takeover_and_overlays_render_without_secret_leaks() {
    let mut widget = make_widget(AttachmentRole::Controller);

    // Detached by takeover switches to ReadOnly observer
    let _ = widget.apply_session_event(
        1,
        NormalizedSessionEvent::DetachedByTakeover {
            by_client: "laptop-2".into(),
        },
    );
    assert!(widget.readonly_guard.is_read_only());
    let ro_screen = render_to_string(&mut widget, 100, 16);
    assert!(ro_screen.contains("Read-Only Mode"));
    assert!(ro_screen.contains("laptop-2"));

    // Ctrl+K requests takeover
    let intents = widget.handle_key_event(KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL));
    assert_eq!(intents, vec![BridgeIntent::RequestTakeover]);

    // Git diff overlay via Ctrl+G -> open_git_diff_overlay
    widget.open_git_diff_overlay(RemoteGitDiffSummary {
        branch: Some("feat/tui".into()),
        changed_files: 1,
        added: 2,
        removed: 1,
        files: vec![RemoteGitFileDiff {
            path: "src/main.rs".into(),
            status: "M".into(),
            added: 2,
            removed: 1,
            unified_diff: "@@ -1,2 +1,3 @@\n-fn old() {}\n+fn new() {}\n+fn extra() {}\n".into(),
        }],
    });
    let diff_screen = render_to_string(&mut widget, 100, 20);
    assert!(diff_screen.contains("Remote Git Diff"));
    assert!(diff_screen.contains("src/main.rs"));

    // Close overlay with Esc
    widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!widget.is_alt_screen_overlay_open());

    // Audit overlay
    widget.open_audit_overlay(&[AuditEntry {
        timestamp_ms: 1_700_000_000_000,
        host_id: "local-quest".into(),
        actor_uid: 1000,
        client_id: "cli-abc12345".into(),
        session_id: Some(widget.telemetry.session_id),
        action: AuditAction::Takeover,
        detail: "acquired lock".into(),
    }]);
    let audit_screen = render_to_string(&mut widget, 100, 18);
    assert!(audit_screen.contains("Remote Audit Trail"));
    assert!(audit_screen.contains("acquired lock"));
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));

    // Sessions overlay
    widget.open_sessions_modal(vec![SessionSummary {
        ra_session_id: widget.telemetry.session_id,
        agent_id: "codex".into(),
        upstream_session_id: Some("up-1".into()),
        workspace_cwd: "/srv/repo".into(),
        title: Some("Refactor TUI".into()),
        status: SessionStatus::Idle,
        permission_mode: ra_proto::PermissionMode::Ask,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_seq: 1,
    }]);
    let sess_screen = render_to_string(&mut widget, 100, 20);
    assert!(sess_screen.contains("Sessions on quest@local-quest"));
    widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));

    // Secret modal: entered secret MUST be masked in rendered buffer
    widget.open_secret_modal(vec![
        (BrokerLlmApi::OpenAi, false),
        (BrokerLlmApi::Anthropic, true),
        (BrokerLlmApi::Gemini, false),
    ]);
    widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let secret_plaintext = "sk-super-secret-value-9999";
    for ch in secret_plaintext.chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let secret_screen = render_to_string(&mut widget, 100, 20);
    assert!(
        !secret_screen.contains(secret_plaintext),
        "plaintext secret leaked into rendered TUI buffer!"
    );
    assert!(secret_screen.contains("••••"));
    let save_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        save_intents,
        vec![BridgeIntent::SaveSecretToKeyring {
            api: BrokerLlmApi::OpenAi,
            secret: secret_plaintext.into(),
        }]
    );

    // Inline tool diff + transcript overlay (Ctrl+T + Ctrl+O)
    let _ = widget.apply_session_event(
        2,
        NormalizedSessionEvent::ToolCallDiff {
            tool_call_id: "edit-1".into(),
            diffs: vec![ToolCallDiffSummary {
                path: "README.md".into(),
                old_text: Some("old line\n".into()),
                new_text: Some("new line\n".into()),
                patch: None,
            }],
        },
    );
    widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE)); // close secret modal
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('t'), KeyModifiers::CONTROL));
    assert!(widget.is_alt_screen_overlay_open());
    let transcript_screen = render_to_string(&mut widget, 100, 20);
    assert!(transcript_screen.contains("Transcript (detailed)"));
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    let compact_screen = render_to_string(&mut widget, 100, 20);
    assert!(compact_screen.contains("Transcript (compact)"));

    // Verify Rect sanity for narrow terminal
    let mut narrow_buf = Buffer::empty(Rect::new(0, 0, 20, 6));
    let _ = widget.render_into(Rect::new(0, 0, 20, 6), &mut narrow_buf);
}

#[test]
fn fullscreen_owned_screen_mouse_drag_copy_and_toast() {
    use crossterm::event::{MouseButton, MouseEvent, MouseEventKind};
    use ra_tui::CopyStatus;

    let mut widget = make_widget(AttachmentRole::Controller);
    widget.set_owned_screen(true);
    let _ = widget.apply_session_event(
        1,
        NormalizedSessionEvent::SessionCreated {
            agent_id: "codex".into(),
            upstream_session_id: "up-session-1234".into(),
            cwd: "/srv/repo".into(),
        },
    );
    let _ = widget.apply_session_event(
        2,
        NormalizedSessionEvent::UserMessage {
            text: "hey there".into(),
        },
    );
    // Duplicate adjacent UserMessage (from older remote daemon) must be suppressed
    let _ = widget.apply_session_event(
        3,
        NormalizedSessionEvent::UserMessage {
            text: "hey there".into(),
        },
    );
    let _ = widget.apply_session_event(
        4,
        NormalizedSessionEvent::ThoughtChunk {
            text: "**Inspecting** `src/lib.rs` carefully".into(),
        },
    );
    let _ = widget.apply_session_event(
        5,
        NormalizedSessionEvent::MessageChunk {
            text: "Hello from Codex owned screen!\n".into(),
        },
    );
    // Case-insensitive EndTurn must be silenced (no `Turn completed (EndTurn)` pill)
    let _ = widget.apply_session_event(
        6,
        NormalizedSessionEvent::TurnCompleted {
            stop_reason: "EndTurn".into(),
        },
    );

    let screen = render_to_string(&mut widget, 100, 24);
    assert!(
        screen.contains("remote-agents"),
        "expected welcome card in owned screen:\n{screen}"
    );
    assert_eq!(
        screen.matches("hey there").count(),
        1,
        "duplicate user prompt must be suppressed:\n{screen}"
    );
    assert!(
        !screen.contains("**Inspecting**"),
        "thought markdown should render without raw ** asterisks:\n{screen}"
    );
    assert!(
        screen.contains("Inspecting") && screen.contains("src/lib.rs"),
        "expected rendered thought text:\n{screen}"
    );
    assert!(
        !screen.contains("EndTurn"),
        "EndTurn stop reason must be silenced:\n{screen}"
    );
    assert!(
        screen.contains("Hello from Codex owned screen!"),
        "expected assistant message in TranscriptView:\n{screen}"
    );

    // Find row containing "Hello from Codex" and simulate left-click drag selection -> CopySelection
    let target_row = screen
        .lines()
        .enumerate()
        .find_map(|(idx, line)| line.contains("Hello from Codex").then_some(idx as u16))
        .expect("assistant line row");
    let target_line = screen.lines().nth(target_row as usize).unwrap();
    let byte_idx = target_line.find("Hello").unwrap();
    let start_col = target_line[..byte_idx].chars().count() as u16;

    let _ = widget.handle_mouse_event(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: start_col,
        row: target_row,
        modifiers: KeyModifiers::NONE,
    });
    let _ = widget.handle_mouse_event(MouseEvent {
        kind: MouseEventKind::Drag(MouseButton::Left),
        column: start_col + 15,
        row: target_row,
        modifiers: KeyModifiers::NONE,
    });
    let release_intents = widget.handle_mouse_event(MouseEvent {
        kind: MouseEventKind::Up(MouseButton::Left),
        column: start_col + 15,
        row: target_row,
        modifiers: KeyModifiers::NONE,
    });
    let copied_text = release_intents
        .iter()
        .find_map(|intent| match intent {
            BridgeIntent::CopySelection {
                text,
                copy_clipboard: true,
                ..
            } => Some(text.clone()),
            _ => None,
        })
        .expect("mouse drag release must emit BridgeIntent::CopySelection");
    assert!(
        copied_text.contains("Hello from"),
        "unexpected copied text: {copied_text:?}"
    );

    // Show copy feedback toast in composer gap and verify it renders
    widget.show_copy_feedback(&Ok(CopyStatus::Confirmed), copied_text.chars().count());
    let toast_screen = render_to_string(&mut widget, 100, 24);
    assert!(
        toast_screen.contains("Copied"),
        "expected Copied toast in composer gap:\n{toast_screen}"
    );
}

#[test]
fn interactive_model_reasoning_mode_pickers_and_usage_card() {
    use ra_proto::{SessionConfigChoice, SessionConfigOptionSummary};

    let mut widget = make_widget(AttachmentRole::Controller);
    widget.set_owned_screen(true);
    let _ = widget.apply_session_event(
        1,
        NormalizedSessionEvent::ConfigOptionsUpdated {
            options: vec![
                SessionConfigOptionSummary {
                    config_id: "model".into(),
                    name: "Model".into(),
                    description: Some("Select active model".into()),
                    category: Some("model".into()),
                    current_value: "gpt-5.3-codex".into(),
                    choices: vec![
                        SessionConfigChoice {
                            value: "gpt-5.3-codex".into(),
                            name: "GPT-5.3 Codex".into(),
                            description: Some("Fast coding model".into()),
                            group: None,
                        },
                        SessionConfigChoice {
                            value: "gpt-5.4".into(),
                            name: "GPT-5.4".into(),
                            description: Some("Flagship reasoning".into()),
                            group: None,
                        },
                    ],
                },
                SessionConfigOptionSummary {
                    config_id: "reasoning_effort".into(),
                    name: "Reasoning Effort".into(),
                    description: None,
                    category: Some("thought_level".into()),
                    current_value: "medium".into(),
                    choices: vec![
                        SessionConfigChoice {
                            value: "medium".into(),
                            name: "Medium".into(),
                            description: None,
                            group: None,
                        },
                        SessionConfigChoice {
                            value: "high".into(),
                            name: "High".into(),
                            description: None,
                            group: None,
                        },
                    ],
                },
            ],
        },
    );
    let _ = widget.apply_session_event(
        2,
        NormalizedSessionEvent::UsageUpdated {
            used_tokens: 40_000,
            context_size: 200_000,
            cost_amount: Some("0.12".into()),
            cost_currency: Some("USD".into()),
            input_tokens: Some(30_000),
            output_tokens: Some(10_000),
            cached_input_tokens: Some(15_000),
            reasoning_tokens: Some(3_200),
            rate_limit_summary: Some("5h: 88% left".into()),
        },
    );

    // `/model` opens interactive ListSelectionView
    widget.composer.set_text("/model");
    let open_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(open_intents.is_empty());
    assert!(widget.is_picker_open());

    let picker_screen = render_to_string(&mut widget, 100, 24);
    assert!(
        picker_screen.contains("Select Model"),
        "got:\n{picker_screen}"
    );
    assert!(picker_screen.contains("GPT-5.4"), "got:\n{picker_screen}");

    // Move down to GPT-5.4 and press Enter -> emits SetConfigOption AND chains to Reasoning Effort picker
    widget.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let model_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        model_intents,
        vec![BridgeIntent::SetConfigOption {
            config_id: "model".into(),
            value: "gpt-5.4".into(),
        }]
    );
    assert!(
        widget.is_picker_open(),
        "expected /model to chain into Reasoning Effort picker"
    );
    let effort_screen = render_to_string(&mut widget, 100, 24);
    assert!(
        effort_screen.contains("Select Reasoning Effort"),
        "got:\n{effort_screen}"
    );

    // Move down to High and press Enter -> emits SetConfigOption for reasoning_effort
    widget.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let effort_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        effort_intents,
        vec![BridgeIntent::SetConfigOption {
            config_id: "reasoning_effort".into(),
            value: "high".into(),
        }]
    );
    assert!(!widget.is_picker_open());

    // Direct `/model gpt-5.4` also uses SetConfigOption RPC (never raw SubmitPrompt)
    widget.composer.set_text("/model gpt-5.4");
    let direct = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        direct,
        vec![BridgeIntent::SetConfigOption {
            config_id: "model".into(),
            value: "gpt-5.4".into(),
        }]
    );

    // `/mode` opens mode picker -> selecting emits SetMode
    widget.composer.set_text("/mode");
    widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(widget.is_picker_open());
    widget.handle_key_event(KeyEvent::new(KeyCode::Down, KeyModifiers::NONE));
    let mode_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        mode_intents,
        vec![BridgeIntent::SetMode("accept_edits".into())]
    );

    // `/usage` renders Codex-styled usage card with progress bar, token breakdown, cost & rate limits
    widget.composer.set_text("/usage");
    widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    let usage_screen = render_to_string(&mut widget, 100, 26);
    assert!(
        usage_screen.contains("Usage & Telemetry"),
        "got:\n{usage_screen}"
    );
    assert!(
        usage_screen.contains("gpt-5.3-codex"),
        "got:\n{usage_screen}"
    );
    assert!(usage_screen.contains("20%"), "got:\n{usage_screen}");
    assert!(usage_screen.contains("in 30.0k"), "got:\n{usage_screen}");
    assert!(usage_screen.contains("0.12 USD"), "got:\n{usage_screen}");
    assert!(
        usage_screen.contains("5h: 88% left"),
        "got:\n{usage_screen}"
    );
}

#[test]
fn teleport_and_mesh_welcome_card_badge_and_mounts_overlay() {
    let mut telemetry = RemoteTelemetry::new(
        Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap(),
        "codex".into(),
        "ui@local,api@gpu-box".into(),
        "/srv/api".into(),
    );
    telemetry.execution_badge = Some("Mesh · 2 mounts".into());
    telemetry.execution_detail = Some("Mesh (ui@local:., api@gpu-box:/srv/api)".into());

    let mut widget = RemoteSessionWidget::new(telemetry, ra_tui::test_frame_requester(), false);
    let _ = widget.apply_session_event(
        1,
        NormalizedSessionEvent::SessionCreated {
            agent_id: "codex".into(),
            upstream_session_id: "mesh-sess-123456".into(),
            cwd: "/srv/api".into(),
        },
    );

    let screen = render_to_string(&mut widget, 110, 20);
    assert!(
        screen.contains("mode:      Mesh (ui@local:., api@gpu-box:/srv/api)"),
        "expected mode line in welcome card, got:\n{screen}"
    );
    assert!(
        screen.contains("[Mesh · 2 mounts]"),
        "expected Mesh badge in statusline, got:\n{screen}"
    );

    // `/mounts` emits RequestMountsList and opens the mounts overlay
    widget.composer.set_text("/mounts");
    let intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(intents, vec![BridgeIntent::RequestMountsList]);

    widget.open_mounts_overlay(vec![
        ratatui::text::Line::from("  ● api   gpu-box:/srv/api (primary)"),
        ratatui::text::Line::from("  ○ ui    local:/home/dev/ui"),
    ]);
    assert!(widget.is_alt_screen_overlay_open());
    let overlay_screen = render_to_string(&mut widget, 100, 18);
    assert!(
        overlay_screen.contains("Active Workspace Mounts"),
        "got:\n{overlay_screen}"
    );
    assert!(
        overlay_screen.contains("gpu-box:/srv/api"),
        "got:\n{overlay_screen}"
    );
}
