//! Integration tests for `LocalAcpTuiTransport` backed by a real local mock ACP v1 stdio agent.
//!
//! Verifies:
//! 1. `SessionCreated` cwd rewrite to real mount workspace + initial `ConfigOptionsUpdated` & `CurrentModeUpdated`
//! 2. `SessionSendPrompt` streaming + prompt-echo deduplication + `TurnCompleted`
//! 3. `SessionSendPromptWithAttachments` (`upload_attachment` PNG -> `AcpPromptAttachment` image block)
//! 4. `SessionSetConfigOption` (`/model`, `/reasoning`) & `SessionSetMode` (`/mode`)
//! 5. `SessionRespondPermission`, `SessionCancel`, `WorkspaceFileSearch`, `WorkspaceGitDiff`,
//!    `format_mounts_lines()`, and `supports_reconnect() == false`.

use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use ra_acp::{AcpAgentHandle, AcpLaunchSpec};
use ra_cli::mesh::MeshRouter;
use ra_cli::teleport_history::{LocalSessionMode, TeleportHistoryParams, TeleportHistoryRecorder};
use ra_cli::tui::local_agent_transport::LocalAcpTuiTransport;
use ra_config::AppConfig;
use ra_proto::{
    AcpProtocolPreference, AttachmentRef, DaemonRequest, DaemonResponse, NormalizedSessionEvent,
    PermissionDecision, PermissionMode, SessionStatus,
};
use ra_tui::bridge::app_loop::RemoteTuiTransport;
use tokio::sync::mpsc;
use uuid::Uuid;

const SAMPLE_PNG_BYTES: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44, 0x52,
    0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F, 0x15, 0xC4,
    0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00, 0x01, 0x00, 0x00,
    0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE,
    0x42, 0x60, 0x82,
];

const MOCK_LOCAL_ACP_PY: &str = r#"#!/usr/bin/env python3
import json
import queue
import sys
import threading

for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def respond(req_id, result):
    send({"jsonrpc": "2.0", "id": req_id, "result": result})

def notify(method, params):
    send({"jsonrpc": "2.0", "method": method, "params": params})

inbox = queue.Queue()
def _reader():
    while True:
        line = sys.stdin.readline()
        if not line:
            inbox.put(None)
            return
        line = line.strip()
        if line:
            inbox.put(json.loads(line))

threading.Thread(target=_reader, daemon=True).start()

current_model = "gpt-5.4"
current_effort = "medium"
current_mode = "ask"
next_server_id = 5000
pending_replies = {}

def current_config_options():
    return [
        {
            "id": "model",
            "name": "Model",
            "category": "model",
            "type": "select",
            "currentValue": current_model,
            "options": [
                {"value": "gpt-5.4", "name": "GPT-5.4"},
                {"value": "gpt-5.4-mini", "name": "GPT-5.4 Mini"},
            ],
        },
        {
            "id": "reasoning_effort",
            "name": "Reasoning Effort",
            "category": "thought_level",
            "type": "select",
            "currentValue": current_effort,
            "options": [
                {"value": "low", "name": "Low"},
                {"value": "medium", "name": "Medium"},
                {"value": "high", "name": "High"},
            ],
        },
    ]

while True:
    msg = inbox.get()
    if msg is None:
        break
    if "id" in msg and "method" not in msg:
        pending_replies[msg["id"]] = msg
        continue

    method = msg.get("method", "")
    req_id = msg.get("id")
    params = msg.get("params", {}) or {}

    if method == "initialize":
        respond(req_id, {
            "protocolVersion": 1,
            "agentInfo": {"name": "mock-local-acp", "version": "1.0.0"},
            "agentCapabilities": {
                "loadSession": False,
                "promptCapabilities": {
                    "image": True,
                    "audio": False,
                    "embeddedContext": True,
                },
                "sessionCapabilities": {},
            },
            "authMethods": [],
        })
    elif method == "session/new":
        respond(req_id, {
            "sessionId": "local-upstream-42",
            "configOptions": current_config_options(),
            "modes": {
                "currentModeId": current_mode,
                "availableModes": [
                    {"id": "ask", "name": "Ask"},
                    {"id": "accept_edits", "name": "Accept Edits"},
                ],
            },
        })
    elif method == "session/set_config_option":
        cid = params.get("configId", "")
        val = params.get("value", "")
        if cid == "model":
            current_model = val
        elif cid == "reasoning_effort":
            current_effort = val
        respond(req_id, {"configOptions": current_config_options()})
    elif method == "session/set_mode":
        current_mode = params.get("modeId", current_mode)
        respond(req_id, {})
    elif method == "session/cancel":
        if req_id is not None:
            respond(req_id, {})
    elif method == "session/prompt":
        sid = params.get("sessionId", "local-upstream-42")
        blocks = params.get("prompt", [])
        text_parts = [b.get("text", "") for b in blocks if isinstance(b, dict) and b.get("type") == "text"]
        images = [b for b in blocks if isinstance(b, dict) and b.get("type") == "image"]
        prompt_text = " ".join(text_parts)

        # Deliberately echo user_message_chunk to verify LocalAcpTuiTransport deduplication.
        notify("session/update", {
            "sessionId": sid,
            "update": {
                "sessionUpdate": "user_message_chunk",
                "content": {"type": "text", "text": prompt_text},
            },
        })

        if "WAIT_CANCEL" in prompt_text:
            notify("session/update", {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "waiting_for_cancel"},
                },
            })
            cancelled = False
            while True:
                try:
                    sub = inbox.get(timeout=5.0)
                except queue.Empty:
                    break
                if sub is None:
                    break
                if sub.get("method") == "session/cancel":
                    cancelled = True
                    if sub.get("id") is not None:
                        respond(sub["id"], {})
                    break
            respond(req_id, {"stopReason": "cancelled" if cancelled else "end_turn"})
            continue

        if "NEED_PERM" in prompt_text:
            next_server_id += 1
            pid = next_server_id
            send({
                "jsonrpc": "2.0",
                "id": pid,
                "method": "session/request_permission",
                "params": {
                    "sessionId": sid,
                    "toolCall": {
                        "toolCallId": "tc-perm-local",
                        "title": "Run local build",
                        "kind": "execute",
                        "status": "pending",
                    },
                    "options": [
                        {"optionId": "allow_once", "name": "Allow Once", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                    ],
                },
            })
            while pid not in pending_replies:
                sub = inbox.get()
                if sub is None:
                    break
                if "id" in sub and "method" not in sub:
                    pending_replies[sub["id"]] = sub
            reply = pending_replies.pop(pid, {})
            outcome = reply.get("result", {}).get("outcome", {})
            chosen = outcome.get("optionId", outcome.get("outcome", "unknown"))
            notify("session/update", {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"perm_result={chosen}"},
                },
            })
            respond(req_id, {"stopReason": "end_turn"})
            continue

        img_summary = ",".join(img.get("mimeType", "") for img in images)
        reply_text = f"echo:{prompt_text}|images={len(images)}:{img_summary}|model={current_model}"
        notify("session/update", {
            "sessionId": sid,
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": {"type": "text", "text": reply_text},
            },
        })
        respond(req_id, {"stopReason": "end_turn"})
"#;

fn python_cmd() -> Option<&'static str> {
    ["python3", "python"].into_iter().find(|&candidate| {
        Command::new(candidate)
            .arg("--version")
            .output()
            .is_ok_and(|o| o.status.success())
    })
}

async fn drain_until_idle(transport: &mut LocalAcpTuiTransport) -> Vec<NormalizedSessionEvent> {
    let mut events = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while tokio::time::Instant::now() < deadline {
        match tokio::time::timeout(Duration::from_secs(5), transport.next_event()).await {
            Ok(Ok(Some(ev))) => {
                let done = matches!(
                    ev.event,
                    NormalizedSessionEvent::StateChanged {
                        status: SessionStatus::Idle,
                        ..
                    }
                );
                events.push(ev.event);
                if done {
                    break;
                }
            }
            _ => break,
        }
    }
    events
}

#[tokio::test]
async fn local_acp_tui_transport_end_to_end_contract() {
    let Some(py) = python_cmd() else {
        return;
    };

    // Set up a real temporary Git workspace to exercise file search & git diff
    let repo_dir = tempfile::tempdir().expect("create temp git repo");
    std::fs::create_dir_all(repo_dir.path().join("src")).expect("create src dir");
    std::fs::write(
        repo_dir.path().join("src/lib.rs"),
        "pub fn greet() -> &'static str {\n    \"hello\"\n}\n",
    )
    .expect("write initial lib.rs");
    std::fs::write(repo_dir.path().join("README.md"), "# Test Repo\n").expect("write README");

    let git_available = Command::new("git")
        .args(["init"])
        .current_dir(repo_dir.path())
        .output()
        .is_ok_and(|o| o.status.success());
    if git_available {
        let _ = Command::new("git")
            .args(["config", "user.email", "ci@example.com"])
            .current_dir(repo_dir.path())
            .output();
        let _ = Command::new("git")
            .args(["config", "user.name", "CI"])
            .current_dir(repo_dir.path())
            .output();
        let _ = Command::new("git")
            .args(["add", "."])
            .current_dir(repo_dir.path())
            .output();
        let _ = Command::new("git")
            .args(["commit", "-m", "init"])
            .current_dir(repo_dir.path())
            .output();
        // Modify tracked file so `git diff` returns a real unified diff
        std::fs::write(
            repo_dir.path().join("src/lib.rs"),
            "pub fn greet() -> &'static str {\n    \"hello unified tui\"\n}\n",
        )
        .expect("modify lib.rs");
    }

    // Write mock ACP v1 Python script into a separate temp dir
    let script_dir = tempfile::tempdir().expect("script tempdir");
    let script_path = script_dir.path().join("mock_local_acp.py");
    std::fs::write(&script_path, MOCK_LOCAL_ACP_PY).expect("write mock script");

    let shadow_dir = tempfile::tempdir().expect("shadow tempdir");
    let spec = AcpLaunchSpec {
        agent_id: "mock-codex".into(),
        command: py.into(),
        args: vec!["-u".into(), script_path.display().to_string()],
        cwd: shadow_dir.path().to_path_buf(),
        additional_directories: Vec::new(),
        env: std::env::vars().collect(),
        permission_mode: PermissionMode::Ask,
        protocol_preference: AcpProtocolPreference::V1,
        resume_upstream_session_id: None,
        broker_providers: Vec::new(),
        native_codex: false,
        remote_backend: None,
        mcp_servers: Vec::new(),
    };

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let handle = Arc::new(
        AcpAgentHandle::spawn_and_start(spec, ev_tx)
            .await
            .expect("spawn mock local ACP agent"),
    );

    let router = Arc::new(
        MeshRouter::from_local_mounts(vec![("app".into(), repo_dir.path().to_path_buf())])
            .expect("construct local mesh router"),
    );
    let expected_ws = router.primary_workspace();
    let session_id = Uuid::now_v7();
    let history_dir = tempfile::tempdir().expect("history tempdir");
    let recorder = Arc::new(
        TeleportHistoryRecorder::open(TeleportHistoryParams {
            dir: history_dir.path().to_path_buf(),
            mode: LocalSessionMode::Mesh,
            session_id,
            upstream_session_id: Some(handle.upstream_session_id.clone()),
            agent_id: "mock-codex".into(),
            host_alias: "app@local".into(),
            remote_hostname: None,
            workspace: expected_ws.clone(),
            git_branch: None,
            worktree: None,
        })
        .expect("open history recorder"),
    );

    let (mut transport, initial_events) = LocalAcpTuiTransport::new_mesh(
        AppConfig::default(),
        session_id,
        "mock-codex".into(),
        Arc::clone(&handle),
        ev_rx,
        shadow_dir,
        router,
        Some(Arc::clone(&recorder)),
    )
    .expect("construct LocalAcpTuiTransport");

    // 1. Verify supports_reconnect() == false, mounts overlay, and initial events (cwd rewrite + config options)
    assert!(!transport.supports_reconnect());
    let mount_lines: String = transport
        .format_mounts_lines()
        .into_iter()
        .map(|l| l.to_string())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(mount_lines.contains("app"), "got:\n{mount_lines}");
    assert!(mount_lines.contains(&expected_ws), "got:\n{mount_lines}");

    assert!(
        initial_events.iter().any(|e| matches!(
            &e.event,
            NormalizedSessionEvent::ConfigOptionsUpdated { options }
                if options.iter().any(|o| o.config_id == "model" && o.current_value == "gpt-5.4")
        )),
        "initial_events must include ConfigOptionsUpdated: {initial_events:?}"
    );
    assert!(
        initial_events.iter().any(|e| matches!(
            &e.event,
            NormalizedSessionEvent::CurrentModeUpdated { mode_id } if mode_id == "ask"
        )),
        "initial_events must include CurrentModeUpdated"
    );
    assert!(
        initial_events.iter().any(|e| matches!(
            &e.event,
            NormalizedSessionEvent::SessionCreated { cwd, .. } if cwd == &expected_ws
        )),
        "SessionCreated cwd must be rewritten to real workspace `{expected_ws}`: {initial_events:?}"
    );

    // 2. Verify SessionSendPrompt streaming + prompt-echo deduplication + TurnCompleted
    let ack = transport
        .send_request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "hello local tui".into(),
        })
        .await
        .expect("send prompt");
    assert!(matches!(ack, DaemonResponse::PromptAccepted(_)));

    let turn_events = drain_until_idle(&mut transport).await;
    let user_msg_count = turn_events
        .iter()
        .filter(|e| {
            matches!(
                e,
                NormalizedSessionEvent::UserMessage { text } if text == "hello local tui"
            )
        })
        .count();
    assert_eq!(
        user_msg_count, 1,
        "agent echoed user_message_chunk must be deduplicated to exactly 1 UserMessage: {turn_events:?}"
    );
    assert!(turn_events.iter().any(|e| matches!(
        e,
        NormalizedSessionEvent::MessageChunk { text } if text.contains("echo:hello local tui")
    )));
    assert!(turn_events.iter().any(|e| matches!(
        e,
        NormalizedSessionEvent::TurnCompleted { stop_reason } if stop_reason == "EndTurn"
    )));

    // 3. Verify upload_attachment PNG + SessionSendPromptWithAttachments
    let staged_path = transport
        .upload_attachment(
            session_id,
            "shot.png".into(),
            "image/png".into(),
            SAMPLE_PNG_BYTES.to_vec(),
        )
        .await
        .expect("upload PNG locally");
    assert!(std::path::Path::new(&staged_path).exists());

    let _ = transport
        .send_request(DaemonRequest::SessionSendPromptWithAttachments {
            session_id,
            text: "inspect screenshot".into(),
            attachments: vec![AttachmentRef {
                remote_path: staged_path,
                mime_type: "image/png".into(),
                filename: "shot.png".into(),
            }],
        })
        .await
        .expect("send prompt with PNG attachment");
    let img_events = drain_until_idle(&mut transport).await;
    assert!(
        img_events.iter().any(|e| matches!(
            e,
            NormalizedSessionEvent::MessageChunk { text } if text.contains("images=1:image/png")
        )),
        "expected image block delivered to local ACP agent: {img_events:?}"
    );

    // 4. Verify SessionSetConfigOption (/model) & SessionSetMode (/mode)
    let cfg_resp = transport
        .send_request(DaemonRequest::SessionSetConfigOption {
            session_id,
            config_id: "model".into(),
            value: "gpt-5.4-mini".into(),
        })
        .await
        .expect("set model config option");
    assert!(matches!(
        cfg_resp,
        DaemonResponse::SessionConfigOptions { options }
            if options.iter().any(|o| o.config_id == "model" && o.current_value == "gpt-5.4-mini")
    ));

    let mode_resp = transport
        .send_request(DaemonRequest::SessionSetMode {
            session_id,
            mode_id: "accept_edits".into(),
        })
        .await
        .expect("set mode");
    assert!(matches!(
        mode_resp,
        DaemonResponse::SessionConfigOptions { .. }
    ));

    // Drain the synthetic ConfigOptionsUpdated / CurrentModeUpdated events
    while tokio::time::timeout(Duration::from_millis(80), transport.next_event())
        .await
        .is_ok()
    {}

    // 5. Verify SessionRespondPermission
    let _ = transport
        .send_request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "NEED_PERM".into(),
        })
        .await
        .expect("send NEED_PERM");

    let mut approval_id = None;
    let perm_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < perm_deadline {
        if let Ok(Ok(Some(ev))) =
            tokio::time::timeout(Duration::from_secs(2), transport.next_event()).await
            && let NormalizedSessionEvent::PermissionRequested {
                approval_id: id, ..
            } = ev.event
        {
            approval_id = Some(id);
            break;
        }
    }
    let approval_id = approval_id.expect("must receive PermissionRequested");
    let _ = transport
        .send_request(DaemonRequest::SessionRespondPermission {
            session_id,
            approval_id,
            decision: PermissionDecision::Selected("allow_once".into()),
        })
        .await
        .expect("respond permission");

    let perm_events = drain_until_idle(&mut transport).await;
    assert!(
        perm_events
            .iter()
            .any(|e| matches!(e, NormalizedSessionEvent::PermissionResolved { .. }))
    );
    assert!(perm_events.iter().any(|e| matches!(
        e,
        NormalizedSessionEvent::MessageChunk { text } if text.contains("perm_result=allow_once")
    )));

    // 6. Verify SessionCancel
    let _ = transport
        .send_request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "WAIT_CANCEL".into(),
        })
        .await
        .expect("send WAIT_CANCEL");

    let cancel_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while tokio::time::Instant::now() < cancel_deadline {
        if let Ok(Ok(Some(ev))) =
            tokio::time::timeout(Duration::from_secs(2), transport.next_event()).await
            && matches!(
                ev.event,
                NormalizedSessionEvent::MessageChunk { ref text } if text.contains("waiting_for_cancel")
            )
        {
            break;
        }
    }
    let _ = transport
        .send_request(DaemonRequest::SessionCancel { session_id })
        .await
        .expect("cancel active turn");
    let cancel_events = drain_until_idle(&mut transport).await;
    assert!(
        cancel_events.iter().any(|e| matches!(
            e,
            NormalizedSessionEvent::TurnCompleted { stop_reason } if stop_reason == "Cancelled"
        )),
        "expected Cancelled stop_reason after SessionCancel: {cancel_events:?}"
    );

    // 7. Verify WorkspaceFileSearch (@alias:query and bare query)
    let search_resp = transport
        .send_request(DaemonRequest::WorkspaceFileSearch {
            session_id,
            query: "app:lib".into(),
            limit: 10,
        })
        .await
        .expect("workspace file search");
    let DaemonResponse::WorkspaceFileSearchResult { matches } = search_resp else {
        panic!("expected WorkspaceFileSearchResult");
    };
    assert!(
        matches
            .iter()
            .any(|m| m.path.replace('\\', "/") == "app:src/lib.rs"),
        "expected `app:src/lib.rs` (no double `@`), got: {matches:?}"
    );

    // 8. Verify WorkspaceGitDiff returns structured RemoteGitDiffSummary with @alias prefix
    let sh_available = Command::new("sh")
        .args(["-c", "exit 0"])
        .output()
        .is_ok_and(|o| o.status.success());
    if git_available && sh_available {
        let diff_resp = transport
            .send_request(DaemonRequest::WorkspaceGitDiff {
                session_id,
                path: None,
            })
            .await
            .expect("workspace git diff");
        let DaemonResponse::WorkspaceGitDiffResult(summary) = diff_resp else {
            panic!("expected WorkspaceGitDiffResult");
        };
        assert_eq!(summary.changed_files, 1, "got: {summary:?}");
        assert_eq!(summary.files[0].path, "@app:src/lib.rs");
        assert!(summary.added >= 1);
    }

    // 9. Verify checkpoints return clear persistent-mode error notice
    let undo_err = transport
        .send_request(DaemonRequest::CheckpointUndo { session_id })
        .await
        .expect_err("checkpoint undo should explain persistent mode requirement");
    assert!(
        undo_err.to_string().contains("persistent remote mode"),
        "unexpected error: {undo_err}"
    );

    drop(transport);
    if let Ok(owned) = Arc::try_unwrap(handle) {
        owned.close().await;
    }

    let saved = recorder
        .finalize("user_exit")
        .expect("finalize history recorder")
        .expect("non-empty transcript must be saved");
    let md = std::fs::read_to_string(&saved.markdown_path).expect("read saved markdown");
    assert_eq!(
        md.matches("hello local tui").count(),
        2,
        "expected prompt + echo response once each (no duplicate user echo):\n{md}"
    );
    assert!(md.contains("perm_result=allow_once"));
    assert!(md.contains("Cancelled"));
}
