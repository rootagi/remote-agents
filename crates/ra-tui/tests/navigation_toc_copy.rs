//! Integration & `TestBackend` snapshot tests for `ra-tui` Navigation, Table of Contents,
//! Semantic Outline, Prompt/Stage Hopping, Incremental Search, Folding, and Granular Copy/Export.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ra_proto::{
    AttachmentRole, AuthMode, CheckpointSummary, NormalizedSessionEvent, ToolCallDiffSummary,
    ToolCallKindLite, ToolCallStatusLite,
};
use ra_tui::CopyStatus;
use ra_tui::bridge::session_widget::{BridgeIntent, CopyPayloadFormat, RemoteSessionWidget};
use ra_tui::outline::StageKind;
use ra_tui::remote_header::RemoteTelemetry;
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use uuid::Uuid;

fn make_widget() -> RemoteSessionWidget {
    let mut telemetry = RemoteTelemetry::new(
        Uuid::parse_str("11111111-2222-3333-4444-555555555555").unwrap(),
        "claude".into(),
        "prod-box".into(),
        "/srv/repo".into(),
    );
    telemetry.role = AttachmentRole::Controller;
    telemetry.auth_mode = AuthMode::RemoteStorage;
    telemetry.active_model = Some("claude-opus".into());
    telemetry.git_branch = Some("main".into());
    let mut w = RemoteSessionWidget::new(telemetry, ra_tui::test_frame_requester(), false);
    w.set_owned_screen(true);
    w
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

fn seed_multi_turn_session(widget: &mut RemoteSessionWidget) {
    let mut seq = 0u64;
    let mut push = |ev: NormalizedSessionEvent| {
        seq += 1;
        let _ = widget.apply_session_event(seq, ev);
    };

    push(NormalizedSessionEvent::SessionCreated {
        agent_id: "claude".into(),
        upstream_session_id: "up-1234567890".into(),
        cwd: "/srv/repo".into(),
    });

    // Turn 1: prompt -> thought -> plan -> tool -> partial response -> tool -> final response -> diff -> checkpoint
    push(NormalizedSessionEvent::UserMessage {
        text: "Fix teleport remote isolation".into(),
    });
    push(NormalizedSessionEvent::ThoughtChunk {
        text: "Inspecting `teleport.rs` and MCP bridge wiring.".into(),
    });
    push(NormalizedSessionEvent::PlanUpdate {
        entries: vec![
            "[x] Inspect teleport.rs".into(),
            "[x] Patch MCP bridge".into(),
            "[ ] Run cargo test".into(),
        ],
    });
    push(NormalizedSessionEvent::ToolCallUpdate {
        tool_call_id: "tc-1".into(),
        title: Some("cargo test -p ra-cli".into()),
        kind: Some(ToolCallKindLite::Execute),
        status: Some(ToolCallStatusLite::Completed),
        detail: Some("test result: ok. 12 passed".into()),
        locations: vec![],
    });
    push(NormalizedSessionEvent::MessageChunk {
        text: "First part of the diagnosis before checking diffs.\n\n```rust\nfn isolate() -> bool { true }\n```\n".into(),
    });
    push(NormalizedSessionEvent::ToolCallDiff {
        tool_call_id: "tc-diff-1".into(),
        diffs: vec![ToolCallDiffSummary {
            path: "crates/ra-cli/src/teleport.rs".into(),
            old_text: Some("let isolate = false;\n".into()),
            new_text: Some("let isolate = true;\n".into()),
            patch: None,
        }],
    });
    push(NormalizedSessionEvent::MessageChunk {
        text: "Second part after applying the patch — all tests pass.\n".into(),
    });
    push(NormalizedSessionEvent::CheckpointCaptured {
        checkpoint: CheckpointSummary {
            turn_number: 1,
            commit_sha: "abcdef1234567890".into(),
            timestamp_ms: 1_700_000_000_000,
            prompt_preview: "Fix teleport remote isolation".into(),
            files_changed: 1,
            added: 1,
            removed: 1,
            seq_anchor: 8,
        },
    });
    push(NormalizedSessionEvent::TurnCompleted {
        stop_reason: "end_turn".into(),
    });

    // Turn 2: long multi-paragraph response so scrolling spans multiple viewports
    push(NormalizedSessionEvent::UserMessage {
        text: "Write a detailed rollout checklist".into(),
    });
    let mut long_body = String::from("## Rollout Checklist\n\n");
    for i in 1..=24 {
        long_body.push_str(&format!(
            "{i}. Verify isolated worker step {i} completes cleanly.\n"
        ));
    }
    push(NormalizedSessionEvent::MessageChunk { text: long_body });
    push(NormalizedSessionEvent::TurnCompleted {
        stop_reason: "end_turn".into(),
    });

    // Turn 3
    push(NormalizedSessionEvent::UserMessage {
        text: "Update CHANGELOG.md".into(),
    });
    push(NormalizedSessionEvent::MessageChunk {
        text: "Updated CHANGELOG.md with the teleport fix.\n".into(),
    });
    push(NormalizedSessionEvent::TurnCompleted {
        stop_reason: "end_turn".into(),
    });
}

#[test]
fn outline_tracks_multi_turn_stages_and_merges_interrupted_responses() {
    let mut widget = make_widget();
    seed_multi_turn_session(&mut widget);

    assert_eq!(widget.outline.turn_count(), 3);
    let t1 = widget.outline.turn(0).expect("turn 1");
    assert_eq!(t1.turn_number, 1);
    assert_eq!(t1.prompt_text, "Fix teleport remote isolation");
    assert_eq!(t1.checkpoint_turn, Some(1));
    assert!(t1.stages.iter().any(|s| s.kind == StageKind::Thought));
    assert!(t1.stages.iter().any(|s| s.kind == StageKind::Plan));
    assert!(t1.stages.iter().any(|s| s.kind == StageKind::ToolExec));
    assert!(t1.stages.iter().any(|s| s.kind == StageKind::Diff));
    assert!(t1.stages.iter().any(|s| s.kind == StageKind::Checkpoint));

    // Merged response for Turn 1 contains BOTH tool-interrupted chunks!
    let merged = widget
        .outline
        .turn_response_markdown(0)
        .expect("merged turn 1 response");
    assert!(merged.contains("First part of the diagnosis"));
    assert!(merged.contains("Second part after applying the patch"));
}

#[test]
fn granular_copy_picker_inline_args_and_export_work() {
    let mut widget = make_widget();
    seed_multi_turn_session(&mut widget);

    // 1. `/copy` with no args opens contextual Copy Picker with Last Answer at index 0
    widget.composer.set_text("/copy");
    let intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(intents.is_empty());
    assert!(widget.is_picker_open());

    let picker_screen = render_to_string(&mut widget, 110, 28);
    assert!(
        picker_screen.contains("Copy from Session"),
        "expected Copy Picker title:\n{picker_screen}"
    );
    assert!(picker_screen.contains("Whole Session"));

    // Pressing Enter immediately copies index 0 (Turn 3 Answer as Markdown)
    let copy_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(!widget.is_picker_open());
    assert!(matches!(
        copy_intents.as_slice(),
        [BridgeIntent::CopyToClipboard {
            format: CopyPayloadFormat::Markdown,
            text,
            ..
        }] if text.contains("Updated CHANGELOG.md")
    ));

    // 2. `/copy turn 1` -> Q&A Markdown (includes merged response, omits thought)
    widget.composer.set_text("/copy turn 1");
    let turn_qa = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match turn_qa.as_slice() {
        [
            BridgeIntent::CopyToClipboard {
                label,
                text,
                format: CopyPayloadFormat::Markdown,
            },
        ] => {
            assert_eq!(label, "Turn 1 (Q&A)");
            assert!(text.contains("## Prompt"));
            assert!(text.contains("First part of the diagnosis"));
            assert!(text.contains("Second part after applying the patch"));
            assert!(!text.contains("### Thought"));
        }
        other => panic!("unexpected /copy turn 1 intents: {other:?}"),
    }

    // 3. `/copy turn-full 1` -> includes Thought, Plan, Tool, Diff, and Response
    widget.composer.set_text("/copy turn-full 1");
    let turn_full = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match turn_full.as_slice() {
        [
            BridgeIntent::CopyToClipboard {
                text,
                format: CopyPayloadFormat::Markdown,
                ..
            },
        ] => {
            assert!(text.contains("### Thought"));
            assert!(text.contains("### Plan"));
            assert!(text.contains("```diff"));
            assert!(text.contains("+let isolate = true;"));
        }
        other => panic!("unexpected /copy turn-full 1 intents: {other:?}"),
    }

    // 4. `/copy diff 1` -> raw unified diff as PlainText
    widget.composer.set_text("/copy diff 1");
    let diff_copy = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match diff_copy.as_slice() {
        [
            BridgeIntent::CopyToClipboard {
                text,
                format: CopyPayloadFormat::PlainText,
                ..
            },
        ] => {
            assert!(text.contains("--- a/crates/ra-cli/src/teleport.rs"));
            assert!(text.contains("+let isolate = true;"));
        }
        other => panic!("unexpected /copy diff 1 intents: {other:?}"),
    }

    // 5. `/copy prompt 2` -> exact prompt text
    widget.composer.set_text("/copy prompt 2");
    let prompt_copy = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        prompt_copy,
        vec![BridgeIntent::CopyToClipboard {
            label: "Turn 2 Prompt".into(),
            text: "Write a detailed rollout checklist".into(),
            format: CopyPayloadFormat::PlainText,
        }]
    );

    // 6. `/copy all` -> Whole Session Q&A Markdown
    widget.composer.set_text("/copy all");
    let all_copy = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match all_copy.as_slice() {
        [
            BridgeIntent::CopyToClipboard {
                label,
                text,
                format: CopyPayloadFormat::Markdown,
            },
        ] => {
            assert!(label.contains("Whole Session"));
            assert!(text.contains("# Remote Agents Session Transcript"));
            assert!(text.contains("prod-box"));
            assert!(text.contains("Fix teleport remote isolation"));
            assert!(text.contains("Update CHANGELOG.md"));
        }
        other => panic!("unexpected /copy all intents: {other:?}"),
    }

    // 7. `/export ./out.md --full --turn 1` -> emits ExportTranscript intent
    widget.composer.set_text("/export ./out.md --full --turn 1");
    let export_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    match export_intents.as_slice() {
        [
            BridgeIntent::ExportTranscript {
                path,
                content,
                summary,
            },
        ] => {
            assert_eq!(path, "./out.md");
            assert!(summary.contains("Turn 1"));
            assert!(content.contains("### Thought"));
        }
        other => panic!("unexpected /export intents: {other:?}"),
    }

    // 8. Labeled copy feedback renders target label cleanly in composer gap
    widget.show_labeled_copy_feedback(
        Some("Turn 1 (Q&A)".into()),
        &Ok(CopyStatus::Confirmed),
        420,
        12,
    );
    let toast = render_to_string(&mut widget, 110, 24);
    assert!(
        toast.contains("Copied Turn 1 (Q&A)"),
        "expected labeled copy toast:\n{toast}"
    );
}

#[test]
fn copy_mode_select_mode_search_and_folding_wire_footer_and_state() {
    let mut widget = make_widget();
    seed_multi_turn_session(&mut widget);
    let _ = render_to_string(&mut widget, 110, 24);

    // Alt+C enters Semantic CopyMode and renders contextual footer
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('c'), KeyModifiers::ALT));
    assert!(widget.is_copy_mode_active());
    let copy_screen = render_to_string(&mut widget, 110, 24);
    assert!(
        copy_screen.contains("Copy ") && copy_screen.contains("enter copy"),
        "expected CopyMode contextual footer:\n{copy_screen}"
    );
    // Esc exits CopyMode
    widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!widget.is_copy_mode_active());

    // Alt+V enters Keyboard Visual SelectMode and renders hints
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('v'), KeyModifiers::ALT));
    assert!(widget.is_select_mode_active());
    let sel_screen = render_to_string(&mut widget, 110, 24);
    assert!(
        sel_screen.contains("mark") || sel_screen.contains("close"),
        "expected SelectMode footer:\n{sel_screen}"
    );
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('q'), KeyModifiers::NONE));
    assert!(!widget.is_select_mode_active());

    // Ctrl+F enters Incremental Search
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::CONTROL));
    assert!(widget.is_search_active());
    for ch in "checklist".chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let search_screen = render_to_string(&mut widget, 110, 24);
    assert!(
        search_screen.contains("checklist"),
        "expected search query in footer:\n{search_screen}"
    );
    widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!widget.is_search_active());

    // Ctrl+O toggles Turn Detail Folding (and shows Folded indicator in statusline)
    assert!(!widget.fold_turn_details);
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(widget.fold_turn_details);
    let folded_screen = render_to_string(&mut widget, 110, 24);
    assert!(
        folded_screen.contains("Folded"),
        "expected Folded badge in statusline:\n{folded_screen}"
    );
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('o'), KeyModifiers::CONTROL));
    assert!(!widget.fold_turn_details);
}

#[test]
fn prompt_stage_hopping_and_jumplist_bookmarks_work() {
    let mut widget = make_widget();
    seed_multi_turn_session(&mut widget);
    let _ = render_to_string(&mut widget, 100, 20);

    // Alt+Up jumps to Turn 3 prompt, then Turn 2, then Turn 1
    widget.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    assert!(!widget.is_transcript_following());
    assert_eq!(widget.jump_history_len(), 1);
    let _ = render_to_string(&mut widget, 100, 20);
    let t3_cell = widget.outline.turn(2).unwrap().prompt_cell_index;
    assert_eq!(widget.top_visible_cell_index(), Some(t3_cell));

    widget.handle_key_event(KeyEvent::new(KeyCode::Up, KeyModifiers::ALT));
    let _ = render_to_string(&mut widget, 100, 20);
    let t2_cell = widget.outline.turn(1).unwrap().prompt_cell_index;
    assert_eq!(widget.top_visible_cell_index(), Some(t2_cell));

    // Alt+] steps forward to next stage inside Turn 2 (its Response stage)
    widget.handle_key_event(KeyEvent::new(KeyCode::Char(']'), KeyModifiers::ALT));
    let _ = render_to_string(&mut widget, 100, 20);
    let t2_resp_cell = widget.outline.turn(1).unwrap().stages[1].cell_range.start;
    assert_eq!(widget.top_visible_cell_index(), Some(t2_resp_cell));

    // Alt+Backspace pops jumplist back to Turn 2 prompt
    widget.handle_key_event(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
    let _ = render_to_string(&mut widget, 100, 20);
    assert_eq!(widget.top_visible_cell_index(), Some(t2_cell));

    // Esc returns to latest AND pushes bookmark so Alt+Backspace can undo accidental Esc!
    widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(widget.is_transcript_following());
    widget.handle_key_event(KeyEvent::new(KeyCode::Backspace, KeyModifiers::ALT));
    assert!(!widget.is_transcript_following());
}

#[test]
fn outline_modal_and_responsive_toc_side_rail_render_and_interact() {
    let mut widget = make_widget();
    seed_multi_turn_session(&mut widget);

    // 1. Open Outline Modal via Ctrl+P, preview jump, Esc restores following state
    let _ = render_to_string(&mut widget, 100, 24);
    assert!(widget.is_transcript_following());
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('p'), KeyModifiers::CONTROL));
    assert!(widget.is_outline_modal_open());
    let modal_screen = render_to_string(&mut widget, 100, 24);
    assert!(
        modal_screen.contains("Session Outline (3 turns"),
        "expected outline modal:\n{modal_screen}"
    );
    assert!(modal_screen.contains("Fix teleport remote isolation"));

    // Filter to Diffs ('4'), copy with 'y', then Esc restores pre-modal bookmark (following)
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('4'), KeyModifiers::NONE));
    let copy_intents =
        widget.handle_key_event(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
    assert!(matches!(
        copy_intents.as_slice(),
        [BridgeIntent::CopyToClipboard { text, .. }] if text.contains("+let isolate = true;")
    ));
    widget.handle_key_event(KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE));
    assert!(!widget.is_outline_modal_open());
    assert!(
        widget.is_transcript_following(),
        "Esc in outline modal must restore pre-modal bookmark"
    );

    // 2. Responsive TOC Side Rail: starts collapsed by default
    assert!(!widget.is_toc_rail_visible());
    let wide_closed = render_to_string(&mut widget, 140, 32);
    assert!(
        !wide_closed.contains("OUTLINE (3)"),
        "TOC rail should start collapsed by default:\n{wide_closed}"
    );
    assert!(
        wide_closed.contains("Turn 3/3"),
        "statusline should display Turn 3/3 indicator:\n{wide_closed}"
    );

    // Ctrl+B opens TOC Side Rail on wide terminal (140x32)
    widget.handle_key_event(KeyEvent::new(KeyCode::Char('b'), KeyModifiers::CONTROL));
    assert!(widget.is_toc_rail_visible());
    let wide_open = render_to_string(&mut widget, 140, 32);
    assert!(
        wide_open.contains("OUTLINE (3)"),
        "expected TOC side rail at 140 cols:\n{wide_open}"
    );

    // Clicking Turn 1 in the right-hand TOC rail jumps transcript to Turn 1
    let rail_col = 140 - 15;
    let turn1_row = wide_open
        .lines()
        .enumerate()
        .find_map(|(y, line)| (line.contains("1. Fix teleport") && y < 10).then_some(y as u16))
        .expect("Turn 1 row in TOC side rail");
    let _ = widget.handle_mouse_event(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: rail_col,
        row: turn1_row,
        modifiers: KeyModifiers::NONE,
    });
    assert!(!widget.is_transcript_following());
    let _ = render_to_string(&mut widget, 140, 32);
    assert_eq!(
        widget.top_visible_cell_index(),
        Some(widget.outline.turn(0).unwrap().prompt_cell_index)
    );

    // On medium (100x26) and narrow (80x24) viewports, TOC side rail auto-hides cleanly
    let med = render_to_string(&mut widget, 100, 26);
    assert!(
        !med.contains("OUTLINE (3)"),
        "TOC side rail must auto-hide below 110 cols:\n{med}"
    );
    let narrow = render_to_string(&mut widget, 80, 24);
    assert!(!narrow.contains("OUTLINE (3)"));
}
