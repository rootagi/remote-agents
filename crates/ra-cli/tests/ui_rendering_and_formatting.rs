mod common;

use common::{MockUpstreamMode, MockUpstreamServer, render_tui_to_string};
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_cli::broker::{BrokerProviderTarget, BrokerStreamEvent, LocalHttpBroker, UpstreamPolicy};
use ra_cli::secrets::{InMemorySecretVault, SecretVault};
use ra_cli::tui::{PermissionModalState, TuiAction, TuiApp, handle_key_event};
use ra_cli::ui::render_event;
use ra_proto::{
    AttachmentRole, BrokerLlmApi, FrameType, NormalizedSessionEvent, PermissionDecision,
    PermissionOptionKindLite, PermissionOptionSummary, SequencedEvent, SessionStatus,
    StreamOpenMeta, ToolCallKindLite, ToolCallStatusLite, WorkspaceInfo,
};
use std::collections::BTreeSet;
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

fn seq_ev(sid: Uuid, seq: u64, event: NormalizedSessionEvent) -> SequencedEvent {
    SequencedEvent {
        session_id: sid,
        seq,
        timestamp_ms: (seq as i64) * 1000,
        event,
    }
}

#[test]
fn render_event_covers_all_normalized_variants_in_both_plain_and_json_modes() {
    let sid = Uuid::new_v4();
    let samples = vec![
        NormalizedSessionEvent::SessionCreated {
            agent_id: "codex".into(),
            upstream_session_id: "up-1".into(),
            cwd: "/srv/repo".into(),
        },
        NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: Some("streaming\x1b[31m".into()),
        },
        NormalizedSessionEvent::UserMessage {
            text: "inspect main\x1b]0;bad\x07".into(),
        },
        NormalizedSessionEvent::MessageChunk {
            text: "hello\n".into(),
        },
        NormalizedSessionEvent::ThoughtChunk {
            text: "reasoning\n".into(),
        },
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-1".into(),
            title: Some("Edit lib".into()),
            kind: Some(ToolCallKindLite::Edit),
            status: Some(ToolCallStatusLite::InProgress),
            detail: Some("diff".into()),
            locations: vec!["src/lib.rs".into()],
        },
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["Step 1".into(), "Step 2".into()],
        },
        NormalizedSessionEvent::PermissionRequested {
            approval_id: "apr-1".into(),
            tool_call_id: "tc-1".into(),
            title: "Run cargo test".into(),
            kind: ToolCallKindLite::Execute,
            locations: vec!["Cargo.toml".into()],
            options: vec![PermissionOptionSummary {
                option_id: "allow".into(),
                name: "Allow".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            }],
        },
        NormalizedSessionEvent::PermissionResolved {
            approval_id: "apr-1".into(),
            decision: PermissionDecision::Selected("allow".into()),
        },
        NormalizedSessionEvent::TurnCompleted {
            stop_reason: "EndTurn".into(),
        },
        NormalizedSessionEvent::Notice {
            level: "info".into(),
            message: "worktree created".into(),
        },
        NormalizedSessionEvent::AuthRequired {
            message: "run claude login".into(),
        },
        NormalizedSessionEvent::AgentExited {
            exit_code: Some(1),
            stderr_tail: "oom".into(),
        },
        NormalizedSessionEvent::ControllerChanged {
            new_controller: Some("client-2".into()),
            reason: "takeover".into(),
        },
        NormalizedSessionEvent::DetachedByTakeover {
            by_client: "client-2".into(),
        },
        NormalizedSessionEvent::BrokerDisconnected {
            message: "workstation lost".into(),
        },
    ];

    for (idx, event) in samples.into_iter().enumerate() {
        let sev = seq_ev(sid, (idx + 1) as u64, event);
        render_event(&sev, true);
        render_event(&sev, false);
    }
}

#[test]
fn tui_app_tool_call_upserts_plan_replacement_and_role_transitions() {
    let sid = Uuid::new_v4();
    let mut app = TuiApp::new(sid, "gemini".into(), "gpu-01".into(), "/srv/app".into());

    // 1. Progress single tool call through Pending -> InProgress -> Completed
    app.apply_session_event(&seq_ev(
        sid,
        1,
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-99".into(),
            title: Some("Read config".into()),
            kind: Some(ToolCallKindLite::Read),
            status: Some(ToolCallStatusLite::Pending),
            detail: None,
            locations: vec![],
        },
    ));
    app.apply_session_event(&seq_ev(
        sid,
        2,
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-99".into(),
            title: None,
            kind: None,
            status: Some(ToolCallStatusLite::InProgress),
            detail: None,
            locations: vec![],
        },
    ));
    app.apply_session_event(&seq_ev(
        sid,
        3,
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-99".into(),
            title: None,
            kind: None,
            status: Some(ToolCallStatusLite::Completed),
            detail: None,
            locations: vec![],
        },
    ));
    assert_eq!(app.tool_calls.len(), 1);
    assert_eq!(app.tool_calls[0].title, "Read config");
    assert_eq!(app.tool_calls[0].status, ToolCallStatusLite::Completed);

    // 2. PlanUpdate replaces previous plan list
    app.apply_session_event(&seq_ev(
        sid,
        4,
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["Old phase".into()],
        },
    ));
    app.apply_session_event(&seq_ev(
        sid,
        5,
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["Phase A".into(), "Phase B".into()],
        },
    ));
    assert_eq!(app.plan_entries, vec!["Phase A", "Phase B"]);

    // 3. DetachedByTakeover sets Observer role and explanatory banner
    app.set_role(AttachmentRole::Controller);
    app.apply_session_event(&seq_ev(
        sid,
        0,
        NormalizedSessionEvent::DetachedByTakeover {
            by_client: "cli-other".into(),
        },
    ));
    assert_eq!(app.role, AttachmentRole::Observer);
    assert!(app.status_banner.as_deref().unwrap().contains("taken over"));

    // 4. BrokerDisconnected and TurnCompleted reset status & banners
    app.apply_session_event(&seq_ev(
        sid,
        6,
        NormalizedSessionEvent::BrokerDisconnected {
            message: "workstation went offline".into(),
        },
    ));
    assert!(
        app.status_banner
            .as_deref()
            .unwrap()
            .contains("workstation went offline")
    );
    app.apply_session_event(&seq_ev(
        sid,
        7,
        NormalizedSessionEvent::TurnCompleted {
            stop_reason: "EndTurn".into(),
        },
    ));
    assert_eq!(app.session_status, SessionStatus::Idle);

    // 5. Git ahead/behind/changed_files populate Git sidebar summary
    app.apply_workspace_info(&WorkspaceInfo {
        requested_path: "/srv/app".into(),
        canonical_path: "/srv/app".into(),
        exists: true,
        is_dir: true,
        readable: true,
        writable: true,
        git_root: Some("/srv/app".into()),
        git_branch: Some("feature/tui".into()),
        git_dirty: Some(false),
        git_ahead: Some(3),
        git_behind: Some(1),
        git_changed_files: Some(2),
        preferred_agent: None,
        additional_directories: vec![],
        allow_read_outside_workspace: false,
    });
    let frame = render_tui_to_string(&app, 110, 30);
    assert!(frame.contains("branch: feature/tui"));
    assert!(frame.contains("changed files: 2"));
    assert!(frame.contains("ahead +3 / behind -1"));
}

#[tokio::test]
async fn local_broker_multiplexes_16_concurrent_even_channels_without_crosstalk() {
    let upstream = MockUpstreamServer::start(MockUpstreamMode::Fixed {
        status: 429,
        content_type: "application/json".into(),
        body: br#"{"error":"rate_limited"}"#.to_vec(),
    })
    .await;

    let vault = Arc::new(InMemorySecretVault::default());
    vault.set_secret("openai", "sk-conc-test".into()).unwrap();

    let broker = Arc::new(LocalHttpBroker::with_policy(
        vault,
        vec![BrokerProviderTarget {
            provider_id: "openai".into(),
            api_type: BrokerLlmApi::OpenAi,
            upstream_base_url: upstream.base_url.clone(),
        }],
        UpstreamPolicy::CustomAllowlist(vec![upstream.addr.clone()]),
    ));

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (mux_out_tx, mut mux_out_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        broker.run(ev_rx, mux_out_tx).await;
    });

    for idx in 1..=16_u32 {
        let ch = idx * 2;
        ev_tx
            .send((
                ch,
                BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                    session_id: Uuid::new_v4(),
                    target_provider: "openai".into(),
                    method: "POST".into(),
                    path_and_query: format!("/v1/chat/completions?req={idx}"),
                    headers: vec![("x-request-tag".into(), format!("tag-{idx}"))],
                }),
            ))
            .unwrap();
        ev_tx
            .send((
                ch,
                BrokerStreamEvent::Data(format!("body-{idx}").into_bytes()),
            ))
            .unwrap();
        ev_tx.send((ch, BrokerStreamEvent::Close)).unwrap();
    }

    let mut closed_channels = BTreeSet::new();
    let mut statuses = std::collections::BTreeMap::new();
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(6));
    tokio::pin!(deadline);
    while closed_channels.len() < 16 {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for 16 multiplexed responses"),
            maybe = mux_out_rx.recv() => {
                let frame = maybe.expect("mux channel open");
                match frame.frame_type {
                    FrameType::StreamOpen => {
                        if let Ok(StreamOpenMeta::BrokerHttpResponse { status, .. }) = frame.decode() {
                            statuses.insert(frame.channel_id, status);
                        }
                    }
                    FrameType::StreamClose => {
                        closed_channels.insert(frame.channel_id);
                    }
                    _ => {}
                }
            }
        }
    }

    assert_eq!(closed_channels.len(), 16);
    for idx in 1..=16_u32 {
        assert_eq!(statuses.get(&(idx * 2)).copied(), Some(429));
    }

    drop(ev_tx);
    let _ = runner.await;
}

#[test]
fn tui_permission_modal_handles_empty_options_and_boundary_digit_keys() {
    let mut app = TuiApp::new(Uuid::new_v4(), "codex".into(), "h".into(), "/w".into());
    app.set_role(AttachmentRole::Controller);
    app.pending_permission = Some(PermissionModalState {
        approval_id: "apr-empty".into(),
        title: "Empty".into(),
        kind: ToolCallKindLite::Other,
        locations: vec![],
        options: vec![],
        selected_idx: 0,
    });
    // Empty options cancel gracefully on Enter or navigation
    assert_eq!(
        handle_key_event(&mut app, KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)),
        TuiAction::None
    );
    assert_eq!(
        handle_key_event(&mut app, KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)),
        TuiAction::None
    );
    // Digit '9' out of range leaves modal open
    assert_eq!(
        handle_key_event(
            &mut app,
            KeyEvent::new(KeyCode::Char('9'), KeyModifiers::NONE)
        ),
        TuiAction::None
    );
    assert!(app.pending_permission.is_some());
    assert_eq!(
        handle_key_event(&mut app, KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE)),
        TuiAction::RespondPermission {
            approval_id: "apr-empty".into(),
            decision: PermissionDecision::Cancelled,
        }
    );
}
