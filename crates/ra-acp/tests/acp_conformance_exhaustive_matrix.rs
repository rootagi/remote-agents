#[cfg(feature = "native-codex")]
mod common;

use agent_client_protocol::{v1, v2};
#[cfg(feature = "native-codex")]
use common::{make_temp_dir, python_available};
#[cfg(feature = "native-codex")]
use ra_acp::{AcpAgentHandle, AcpLaunchSpec, AcpPromptAttachment, AcpProviderEndpoint};
use ra_acp::{normalize_v1_session_update, normalize_v2_session_update};
#[cfg(feature = "native-codex")]
use ra_proto::{AcpProtocolPreference, BrokerLlmApi, PermissionDecision, PermissionMode};
use ra_proto::{NormalizedSessionEvent, SessionStatus, ToolCallKindLite, ToolCallStatusLite};
#[cfg(feature = "native-codex")]
use std::path::PathBuf;
#[cfg(feature = "native-codex")]
use std::time::Duration;
#[cfg(feature = "native-codex")]
use tokio::sync::mpsc;

#[test]
fn normalize_v1_covers_every_content_block_and_unmapped_session_update() {
    let text_chunk = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::Text(v1::schema::TextContent::new("hello v1")),
    ));
    assert_eq!(
        normalize_v1_session_update(&text_chunk),
        Some(NormalizedSessionEvent::MessageChunk {
            text: "hello v1".into()
        })
    );

    let img_chunk = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::Image(v1::schema::ImageContent::new("AAAA", "image/png")),
    ));
    match normalize_v1_session_update(&img_chunk) {
        Some(NormalizedSessionEvent::MessageChunk { text }) => {
            assert!(text.contains("image/png"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    let audio_chunk = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::Audio(v1::schema::AudioContent::new("BBBB", "audio/wav")),
    ));
    match normalize_v1_session_update(&audio_chunk) {
        Some(NormalizedSessionEvent::MessageChunk { text }) => {
            assert!(text.contains("audio/wav"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    let link_chunk = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::ResourceLink(v1::schema::ResourceLink::new(
            "spec.md",
            "file:///srv/spec.md",
        )),
    ));
    match normalize_v1_session_update(&link_chunk) {
        Some(NormalizedSessionEvent::MessageChunk { text }) => {
            assert!(text.contains("spec.md") && text.contains("file:///srv/spec.md"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    let user_thought = v1::schema::SessionUpdate::UserMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::Text(v1::schema::TextContent::new("user line")),
    ));
    assert_eq!(
        normalize_v1_session_update(&user_thought),
        Some(NormalizedSessionEvent::UserMessage {
            text: "user line".into()
        })
    );

    let agent_thought =
        v1::schema::SessionUpdate::AgentThoughtChunk(v1::schema::ContentChunk::new(
            v1::schema::ContentBlock::Text(v1::schema::TextContent::new("thinking...")),
        ));
    assert_eq!(
        normalize_v1_session_update(&agent_thought),
        Some(NormalizedSessionEvent::ThoughtChunk {
            text: "thinking...".into()
        })
    );

    let plan = v1::schema::SessionUpdate::Plan(v1::schema::Plan::new(vec![
        v1::schema::PlanEntry::new(
            "Inspect repository",
            v1::schema::PlanEntryPriority::High,
            v1::schema::PlanEntryStatus::Completed,
        ),
        v1::schema::PlanEntry::new(
            "Write tests",
            v1::schema::PlanEntryPriority::Medium,
            v1::schema::PlanEntryStatus::InProgress,
        ),
    ]));
    match normalize_v1_session_update(&plan) {
        Some(NormalizedSessionEvent::PlanUpdate { entries }) => {
            assert_eq!(entries.len(), 2);
            assert!(entries[0].contains("Inspect repository"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // CurrentModeUpdate maps cleanly or yields None without panicking
    let mode_upd =
        v1::schema::SessionUpdate::CurrentModeUpdate(v1::schema::CurrentModeUpdate::new("code"));
    let _ = normalize_v1_session_update(&mode_upd);
}

#[test]
fn normalize_v2_covers_markdown_plan_all_notice_severities_and_tool_statuses() {
    let md_plan: v2::schema::SessionUpdate = serde_json::from_str(
        r#"{ "sessionUpdate": "plan_update", "plan": { "type": "markdown", "planId": "plan-1", "content": "1. Do A\n2. Do B" } }"#,
    )
    .unwrap();
    assert_eq!(
        normalize_v2_session_update(&md_plan),
        Some(NormalizedSessionEvent::PlanUpdate {
            entries: vec!["1. Do A\n2. Do B".into()]
        })
    );

    let rich_notice = v2::schema::SessionUpdate::Notice(
        v2::schema::Notice::new(v2::schema::NoticeSeverity::Warning, "Rate Limit")
            .description("Retrying in 2s"),
    );
    assert_eq!(
        normalize_v2_session_update(&rich_notice),
        Some(NormalizedSessionEvent::Notice {
            level: "warning".into(),
            message: "Rate Limit: Retrying in 2s".into(),
        })
    );

    // ReplayComplete is internal and normalizes cleanly to None
    let replay_done = v2::schema::SessionUpdate::ReplayComplete(v2::schema::ReplayComplete::new());
    assert_eq!(normalize_v2_session_update(&replay_done), None);

    // Every ToolKind & ToolCallStatus variant in v2
    for (k_json, exp_k) in [
        ("read", ToolCallKindLite::Read),
        ("edit", ToolCallKindLite::Edit),
        ("delete", ToolCallKindLite::Delete),
        ("move", ToolCallKindLite::Move),
        ("search", ToolCallKindLite::Search),
        ("execute", ToolCallKindLite::Execute),
        ("think", ToolCallKindLite::Think),
        ("fetch", ToolCallKindLite::Fetch),
        ("other", ToolCallKindLite::Other),
    ] {
        for (st_json, exp_st) in [
            ("pending", ToolCallStatusLite::Pending),
            ("in_progress", ToolCallStatusLite::InProgress),
            ("completed", ToolCallStatusLite::Completed),
            ("failed", ToolCallStatusLite::Failed),
        ] {
            let upd: v2::schema::SessionUpdate = serde_json::from_str(&format!(
                r#"{{ "sessionUpdate": "tool_call_update", "toolCallId": "tc-m", "title": "op", "kind": "{k_json}", "status": "{st_json}" }}"#
            ))
            .unwrap();
            assert_eq!(
                normalize_v2_session_update(&upd),
                Some(NormalizedSessionEvent::ToolCallUpdate {
                    tool_call_id: "tc-m".into(),
                    title: Some("op".into()),
                    kind: Some(exp_k.clone()),
                    status: Some(exp_st),
                    detail: None,
                    locations: vec![],
                })
            );
        }
    }

    // Also test StateUpdate variants map deterministically
    for (state, exp) in [
        (
            v2::schema::StateUpdate::Running(v2::schema::RunningStateUpdate::new()),
            SessionStatus::Running,
        ),
        (
            v2::schema::StateUpdate::Idle(v2::schema::IdleStateUpdate::new()),
            SessionStatus::Idle,
        ),
        (
            v2::schema::StateUpdate::RequiresAction(v2::schema::RequiresActionStateUpdate::new()),
            SessionStatus::WaitingApproval,
        ),
    ] {
        let ev = normalize_v2_session_update(&v2::schema::SessionUpdate::StateUpdate(state));
        assert_eq!(
            ev,
            Some(NormalizedSessionEvent::StateChanged {
                status: exp,
                detail: None
            })
        );
    }
}

#[cfg(feature = "native-codex")]
const MOCK_NATIVE_CODEX_PY: &str = r#"#!/usr/bin/env python3
import json, os, queue, sys, threading

for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

CRASH_ON_PROMPT = os.environ.get("MOCK_CODEX_CRASH", "0") == "1"
REQ_APPROVAL = os.environ.get("MOCK_CODEX_APPROVAL", "0") == "1"
SLOW_TURN = os.environ.get("MOCK_CODEX_SLOW", "0") == "1"
LOG = os.environ.get("MOCK_CODEX_LOG", "")

def write(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def log(obj):
    if LOG:
        with open(LOG, "a", encoding="utf-8") as f:
            f.write(json.dumps(obj) + "\n")

inbox = queue.Queue()

def _reader():
    while True:
        line = sys.stdin.readline()
        if not line:
            inbox.put(None)
            return
        line = line.strip()
        if not line:
            continue
        inbox.put(json.loads(line))

threading.Thread(target=_reader, daemon=True).start()

while True:
    msg = inbox.get()
    if msg is None:
        break
    log(msg)
    m = msg.get("method", "")
    rid = msg.get("id")
    params = msg.get("params") or {}
    if m == "initialize":
        write({"jsonrpc": "2.0", "id": rid, "result": {"serverInfo": {"name": "codex", "version": "1.0"}}})
    elif m == "thread/start":
        write({"jsonrpc": "2.0", "id": rid, "result": {"thread": {"id": "th-native-1"}}})
    elif m == "thread/resume":
        write({"jsonrpc": "2.0", "id": rid, "result": {"thread": {"id": params.get("threadId", "th-resumed")}}})
    elif m == "model/list":
        write({"jsonrpc": "2.0", "id": rid, "result": {"data": []}})
    elif m == "turn/start":
        write({"jsonrpc": "2.0", "id": rid, "result": {"turn": {"id": "turn-1"}}})
        if CRASH_ON_PROMPT:
            sys.stderr.write("codex fatal crash\n")
            sys.stderr.flush()
            sys.exit(9)
        write({"jsonrpc": "2.0", "method": "item/reasoning/delta", "params": {"delta": "thinking "}})
        write({"jsonrpc": "2.0", "method": "item/started", "params": {"item": {"id": "cmd-1", "type": "commandExecution", "command": "cargo test"}}})
        if REQ_APPROVAL:
            write({"jsonrpc": "2.0", "id": 777, "method": "item/commandExecution/requestApproval", "params": {"itemId": "cmd-1", "command": "rm -rf /tmp/x", "cwd": "/srv/repo"}})
            reply_msg = inbox.get()
            if reply_msg is None:
                break
            log(reply_msg)
            decision = reply_msg.get("result", {}).get("decision", "decline")
            write({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"delta": f"approval={decision};"}})
        interrupted = False
        if SLOW_TURN:
            for _ in range(50):
                try:
                    sub = inbox.get(timeout=0.03)
                except queue.Empty:
                    continue
                if sub is None:
                    break
                log(sub)
                if sub.get("method") == "turn/interrupt":
                    write({"jsonrpc": "2.0", "id": sub.get("id"), "result": {}})
                    interrupted = True
                    break
        write({"jsonrpc": "2.0", "method": "item/completed", "params": {"item": {"id": "cmd-1", "type": "commandExecution", "command": "cargo test"}}})
        write({"jsonrpc": "2.0", "method": "item/agentMessage/delta", "params": {"delta": "done"}})
        write({"jsonrpc": "2.0", "method": "turn/completed", "params": {"turn": {"status": "interrupted" if interrupted else "completed"}}})
"#;

#[cfg(feature = "native-codex")]
#[tokio::test]
async fn native_codex_full_lifecycle_approval_interrupt_resume_and_crash() {
    if !python_available() {
        return;
    }

    let dir = make_temp_dir("native_codex_matrix");
    let script = dir.join("mock_codex.py");
    let log_file = dir.join("codex.log");
    std::fs::write(&script, MOCK_NATIVE_CODEX_PY).unwrap();

    // 1. Approval flow + image attachment + reasoning + tool lifecycle + SetProvider fallback error
    let spec = AcpLaunchSpec {
        agent_id: "codex".into(),
        command: "python3".into(),
        args: vec!["-u".into(), script.display().to_string()],
        cwd: dir.clone(),
        additional_directories: vec![],
        env: vec![
            ("MOCK_CODEX_APPROVAL".into(), "1".into()),
            ("MOCK_CODEX_LOG".into(), log_file.display().to_string()),
        ],
        permission_mode: PermissionMode::Ask,
        protocol_preference: AcpProtocolPreference::Auto,
        resume_upstream_session_id: None,
        broker_providers: vec![],
        native_codex: true,
        remote_backend: None,
        mcp_servers: vec![],
        clear_inherited_env: false,
        initial_prompt_preamble: None,
        teleport_tool_policy: ra_acp::TeleportToolPolicy::Disabled,
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let handle = AcpAgentHandle::spawn_and_start(spec, ev_tx)
        .await
        .expect("spawn native codex");
    assert_eq!(handle.upstream_session_id, "th-native-1");

    // native_codex uses env-based base URLs so set_provider returns explicit error
    assert!(
        handle
            .set_provider(AcpProviderEndpoint {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                base_url: "http://127.0.0.1:40000".into(),
                headers: vec![],
            })
            .await
            .is_err()
    );

    let mut approved = false;
    let mut saw_thought = false;
    let mut saw_completed = false;
    let mut text = String::new();
    let mut record_ev =
        |ev: NormalizedSessionEvent| match ev {
            NormalizedSessionEvent::ThoughtChunk { .. } => saw_thought = true,
            NormalizedSessionEvent::ToolCallUpdate {
                status: Some(ToolCallStatusLite::Completed),
                ..
            } => saw_completed = true,
            NormalizedSessionEvent::MessageChunk { text: t } => text.push_str(&t),
            NormalizedSessionEvent::PermissionRequested { approval_id, .. } => {
                assert!(handle.respond_permission(
                    &approval_id,
                    PermissionDecision::Selected("accept".into())
                ));
                approved = true;
            }
            _ => {}
        };
    let turn_status = {
        let prompt_fut = handle.send_prompt_with_attachments(
            "run cargo".into(),
            vec![AcpPromptAttachment {
                remote_path: "/tmp/shot.png".into(),
                mime_type: "image/png".into(),
                filename: "shot.png".into(),
                image_base64: None,
            }],
        );
        tokio::pin!(prompt_fut);
        let deadline = tokio::time::sleep(Duration::from_secs(6));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => panic!("native codex approval turn timed out"),
                res = &mut prompt_fut => break res.unwrap(),
                maybe = ev_rx.recv() => {
                    if let Some(ev) = maybe {
                        record_ev(ev);
                    }
                }
            }
        }
    };
    while let Ok(ev) = ev_rx.try_recv() {
        record_ev(ev);
    }
    assert_eq!(turn_status, "completed");
    assert!(approved && saw_thought && saw_completed);
    assert!(text.contains("approval=accept;done"));
    handle.close().await;

    // 2. Thread resume + turn/interrupt
    let resume_spec = AcpLaunchSpec {
        agent_id: "codex".into(),
        command: "python3".into(),
        args: vec!["-u".into(), script.display().to_string()],
        cwd: dir.clone(),
        additional_directories: vec![],
        env: vec![("MOCK_CODEX_SLOW".into(), "1".into())],
        permission_mode: PermissionMode::Bypass,
        protocol_preference: AcpProtocolPreference::Auto,
        resume_upstream_session_id: Some("th-prev-99".into()),
        broker_providers: vec![],
        native_codex: true,
        remote_backend: None,
        mcp_servers: vec![],
        clear_inherited_env: false,
        initial_prompt_preamble: None,
        teleport_tool_policy: ra_acp::TeleportToolPolicy::Disabled,
    };
    let (ev_tx2, mut ev_rx2) = mpsc::unbounded_channel();
    let h2 = AcpAgentHandle::spawn_and_start(resume_spec, ev_tx2)
        .await
        .unwrap();
    assert_eq!(h2.upstream_session_id, "th-prev-99");
    let cancel_status = {
        let cancel_fut = h2.send_prompt("slow".into());
        tokio::pin!(cancel_fut);
        // Wait until turn/start has actively started executing on the mock server before cancelling.
        let mut started = false;
        while !started {
            tokio::select! {
                res = &mut cancel_fut => panic!("turn finished unexpectedly early: {res:?}"),
                ev = ev_rx2.recv() => {
                    if matches!(ev, Some(NormalizedSessionEvent::ToolCallUpdate { .. })) {
                        started = true;
                    }
                }
            }
        }
        h2.cancel();
        tokio::time::timeout(Duration::from_secs(4), &mut cancel_fut)
            .await
            .unwrap()
            .unwrap()
    };
    assert_eq!(cancel_status, "interrupted");
    h2.close().await;

    // 3. Process crash emits AgentExited immediately
    let crash_spec = AcpLaunchSpec {
        agent_id: "codex".into(),
        command: "python3".into(),
        args: vec!["-u".into(), script.display().to_string()],
        cwd: PathBuf::from(&dir),
        additional_directories: vec![],
        env: vec![("MOCK_CODEX_CRASH".into(), "1".into())],
        permission_mode: PermissionMode::Bypass,
        protocol_preference: AcpProtocolPreference::Auto,
        resume_upstream_session_id: None,
        broker_providers: vec![],
        native_codex: true,
        remote_backend: None,
        mcp_servers: vec![],
        clear_inherited_env: false,
        initial_prompt_preamble: None,
        teleport_tool_policy: ra_acp::TeleportToolPolicy::Disabled,
    };
    let (ev_tx3, mut ev_rx3) = mpsc::unbounded_channel();
    let h3 = AcpAgentHandle::spawn_and_start(crash_spec, ev_tx3)
        .await
        .unwrap();
    let _ = h3.send_prompt("boom".into()).await;
    let exited = tokio::time::timeout(Duration::from_secs(3), async {
        while let Some(ev) = ev_rx3.recv().await {
            if let NormalizedSessionEvent::AgentExited { exit_code, .. } = ev {
                return exit_code;
            }
        }
        None
    })
    .await
    .unwrap();
    assert_eq!(exited, Some(9));
}
