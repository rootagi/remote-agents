//! Phase 4: End-to-end mock daemon <-> `RemoteSessionWidget` workflow tests covering:
//! 1. Streaming tool execution + live output deltas + diff + markdown + queued prompt dequeue
//! 2. SSH reconnect replay deduplication via monotonic `after_seq`
//! 3. Multi-client takeover lock enforcement & recovery
//! 4. Local-only Model B keyring secret flow (never crosses wire)

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_proto::{
    AttachmentRole, BrokerLlmApi, NormalizedSessionEvent, SessionStatus, ToolCallKindLite,
    ToolCallStatusLite,
};
use ra_tui::bridge::session_widget::{BridgeIntent, RemoteSessionWidget};
use ra_tui::remote_header::RemoteTelemetry;
use uuid::Uuid;

fn make_session() -> RemoteSessionWidget {
    let telemetry = RemoteTelemetry::new(
        Uuid::new_v4(),
        "claude".into(),
        "dev@remote-box".into(),
        "/home/dev/project".into(),
    );
    RemoteSessionWidget::new(telemetry, ra_tui::test_frame_requester(), false)
}

#[test]
fn e2e_full_turn_with_tool_deltas_and_queued_prompt_dequeue() {
    let mut widget = make_session();

    // User submits first prompt
    for ch in "fix build".chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        intents,
        vec![BridgeIntent::SubmitPrompt("fix build".into())]
    );

    // Daemon reports turn running
    let _ = widget.apply_session_event(
        1,
        NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: Some("Running cargo check".into()),
        },
    );
    assert!(widget.is_task_running());

    // While running, user types a follow-up prompt and presses Tab to queue it
    for ch in "then run clippy".chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let queue_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
    assert!(queue_intents.is_empty());
    assert_eq!(widget.queued_prompts.len(), 1);

    // Daemon streams thought + shell tool call + output delta + completion + assistant response
    let _ = widget.apply_session_event(
        2,
        NormalizedSessionEvent::ThoughtChunk {
            text: "Checking workspace compilation first...".into(),
        },
    );
    let _ = widget.apply_session_event(
        3,
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "cmd-1".into(),
            title: Some("cargo check".into()),
            kind: Some(ToolCallKindLite::Execute),
            status: Some(ToolCallStatusLite::InProgress),
            detail: None,
            locations: vec![],
        },
    );
    let _ = widget.apply_session_event(
        4,
        NormalizedSessionEvent::ToolCallOutputDelta {
            tool_call_id: "cmd-1".into(),
            text: "Checking ra-tui v0.1.0\nFinished dev profile\n".into(),
        },
    );
    let _ = widget.apply_session_event(
        5,
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "cmd-1".into(),
            title: Some("cargo check".into()),
            kind: Some(ToolCallKindLite::Execute),
            status: Some(ToolCallStatusLite::Completed),
            detail: Some("Finished dev profile".into()),
            locations: vec![],
        },
    );
    let _ = widget.apply_session_event(
        6,
        NormalizedSessionEvent::MessageChunk {
            text: "Build is **green**!\n".into(),
        },
    );
    let _ = widget.apply_session_event(
        7,
        NormalizedSessionEvent::UsageUpdated {
            used_tokens: 4_200,
            context_size: 200_000,
            cost_amount: None,
            cost_currency: None,
            input_tokens: None,
            output_tokens: None,
            cached_input_tokens: None,
            reasoning_tokens: None,
            rate_limit_summary: None,
        },
    );
    let done_intents = widget.apply_session_event(
        8,
        NormalizedSessionEvent::TurnCompleted {
            stop_reason: "end_turn".into(),
        },
    );

    // Completing the turn automatically dequeues and submits the queued follow-up prompt!
    assert_eq!(
        done_intents,
        vec![BridgeIntent::SubmitPrompt("then run clippy".into())]
    );
    assert!(widget.queued_prompts.is_empty());
    assert_eq!(widget.telemetry.used_tokens, Some(4_200));
    assert_eq!(widget.last_seq, 8);
}

#[test]
fn e2e_reconnect_replay_deduplicates_already_seen_sequences() {
    let mut widget = make_session();

    let _ = widget.apply_session_event(
        10,
        NormalizedSessionEvent::UserMessage {
            text: "hello".into(),
        },
    );
    let _ = widget.apply_session_event(
        11,
        NormalizedSessionEvent::MessageChunk {
            text: "world\n".into(),
        },
    );
    let _ = widget.apply_session_event(
        12,
        NormalizedSessionEvent::TurnCompleted {
            stop_reason: "end_turn".into(),
        },
    );
    let first_scrollback = widget.take_pending_scrollback();
    assert!(!first_scrollback.is_empty());

    // Simulate SSH drop + reconnect replaying overlapping seqs 10..=13
    widget.set_reconnecting(1, Some(2.0), "SSH dropped".into());
    assert!(!widget.telemetry.ssh_connected);
    widget.set_connected();
    assert!(widget.telemetry.ssh_connected);

    // Replayed seqs <= 12 must be ignored cleanly
    let _ = widget.apply_session_event(
        10,
        NormalizedSessionEvent::UserMessage {
            text: "hello".into(),
        },
    );
    let _ = widget.apply_session_event(
        12,
        NormalizedSessionEvent::TurnCompleted {
            stop_reason: "end_turn".into(),
        },
    );
    assert!(
        widget.take_pending_scrollback().is_empty(),
        "duplicate replayed events must not emit duplicate scrollback lines"
    );

    // New seq 13 is applied normally
    let _ = widget.apply_session_event(
        13,
        NormalizedSessionEvent::Notice {
            level: "info".into(),
            message: "reconnected stream alive".into(),
        },
    );
    assert_eq!(widget.last_seq, 13);
    let next_lines = widget.take_pending_scrollback();
    assert!(
        next_lines
            .iter()
            .any(|l| l.to_string().contains("reconnected stream alive"))
    );
}

#[test]
fn e2e_readonly_blocks_prompts_but_allows_local_commands_and_secret_stays_local() {
    let mut widget = make_session();
    widget.set_role(AttachmentRole::Observer, Some("other-client".into()));

    // Normal prompt is blocked in ReadOnly mode
    for ch in "rm -rf /".chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let blocked = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert!(blocked.is_empty());

    // /diff is still allowed in ReadOnly mode
    widget.composer.set_text("/diff");
    let diff_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(diff_intents, vec![BridgeIntent::RequestRemoteGitDiff]);

    // /takeover switches back to Controller
    widget.composer.set_text("/takeover");
    let tk_intents = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(tk_intents, vec![BridgeIntent::RequestTakeover]);

    // Model B /secret produces local keyring intent only (never SubmitPrompt)
    widget.set_role(AttachmentRole::Controller, None);
    widget.composer.set_text("/secret");
    let sec_open = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(sec_open, vec![BridgeIntent::OpenSecretModal]);

    widget.open_secret_modal(vec![(BrokerLlmApi::Anthropic, false)]);
    widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    for ch in "sk-ant-local-only".chars() {
        widget.handle_key_event(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
    }
    let save = widget.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(
        save,
        vec![BridgeIntent::SaveSecretToKeyring {
            api: BrokerLlmApi::Anthropic,
            secret: "sk-ant-local-only".into(),
        }]
    );
}
