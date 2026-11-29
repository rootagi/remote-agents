use ra_daemon::server::{DaemonServerConfig, run_daemon_server_with_config};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuthMode, DaemonRequest, DaemonResponse, FrameType,
    MUX_PROTOCOL_VERSION, MuxFrame, NormalizedSessionEvent, PermissionMode, RpcEnvelope, RpcReply,
    SequencedEvent, read_frame, write_frame,
};
use std::path::Path;
use tempfile::tempdir;
use tokio::net::UnixStream;

const MOCK_EDITOR_AGENT_PY: &str = r#"#!/usr/bin/env python3
import json, os, sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    m = msg.get("method")
    rid = msg.get("id")
    if m == "initialize":
        send({
            "jsonrpc": "2.0", "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False, "promptCapabilities": {}},
                "agentInfo": {"name": "mock-editor", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif m == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "ed-1"}})
    elif m == "session/prompt":
        prompt = msg.get("params", {}).get("prompt", [{}])[0].get("text", "")
        if "turn1" in prompt:
            with open("app.txt", "w", encoding="utf-8") as f:
                f.write("v2-from-turn1\n")
            with open("extra1.txt", "w", encoding="utf-8") as f:
                f.write("untracked-1\n")
        elif "turn2" in prompt:
            with open("app.txt", "w", encoding="utf-8") as f:
                f.write("v3-broken-turn2\n")
            with open("junk2.txt", "w", encoding="utf-8") as f:
                f.write("untracked-2\n")
        send({
            "jsonrpc": "2.0", "method": "session/update",
            "params": {
                "sessionId": "ed-1",
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"done:{prompt}"}}
            }
        })
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
"#;

async fn rpc(
    r: &mut tokio::net::unix::ReadHalf<'_>,
    w: &mut tokio::net::unix::WriteHalf<'_>,
    req_id: u64,
    request: DaemonRequest,
) -> DaemonResponse {
    let env = RpcEnvelope {
        request_id: req_id,
        request,
    };
    let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
    write_frame(w, &frame).await.unwrap();
    loop {
        let f = read_frame(r).await.unwrap().expect("daemon frame");
        if f.frame_type == FrameType::ControlResponse {
            let reply: RpcReply = f.decode().unwrap();
            if reply.request_id == req_id {
                return reply.response.expect("rpc ok");
            }
        }
    }
}

async fn wait_turn_complete(r: &mut tokio::net::unix::ReadHalf<'_>) {
    loop {
        let f = tokio::time::timeout(std::time::Duration::from_secs(10), read_frame(r))
            .await
            .expect("turn complete timeout")
            .unwrap()
            .expect("daemon frame");
        if f.frame_type == FrameType::SessionEvent {
            let ev: SequencedEvent = f.decode().unwrap();
            if matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. }) {
                return;
            }
        }
    }
}

#[tokio::test]
async fn pre_turn_checkpoints_support_undo_rewind_diff_fork_and_prune() {
    let tmp = tempdir().unwrap();
    let repo = tmp.path().join("repo");
    std::fs::create_dir_all(&repo).unwrap();

    // Initialize a real git repo in workspace.
    let run_git = |args: &[&str]| {
        std::process::Command::new("git")
            .current_dir(&repo)
            .env("GIT_AUTHOR_NAME", "Tester")
            .env("GIT_AUTHOR_EMAIL", "tester@example.com")
            .env("GIT_COMMITTER_NAME", "Tester")
            .env("GIT_COMMITTER_EMAIL", "tester@example.com")
            .args(args)
            .output()
            .expect("git")
    };
    assert!(run_git(&["init", "-q"]).status.success());
    std::fs::write(repo.join("app.txt"), "v1-initial\n").unwrap();
    assert!(run_git(&["add", "."]).status.success());
    assert!(run_git(&["commit", "-q", "-m", "init"]).status.success());

    let mock_script = tmp.path().join("mock_editor.py");
    std::fs::write(&mock_script, MOCK_EDITOR_AGENT_PY).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&mock_script, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let socket_path = tmp.path().join("daemon.sock");
    let db_path = tmp.path().join("sessions.db");
    let cfg = DaemonServerConfig {
        worktrees_dir: Some(tmp.path().join("worktrees")),
        attachments_dir: Some(tmp.path().join("attachments")),
        audit_log_path: Some(tmp.path().join("audit.jsonl")),
    };
    let sock_clone = socket_path.clone();
    let daemon = tokio::spawn(async move {
        let _ = run_daemon_server_with_config(sock_clone, db_path, cfg).await;
    });

    let mut stream = loop {
        match UnixStream::connect(&socket_path).await {
            Ok(s) => break s,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
        }
    };
    let (mut r, mut w) = stream.split();
    let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION).unwrap();
    write_frame(&mut w, &hello).await.unwrap();
    let _ = read_frame(&mut r).await.unwrap().expect("hello");

    let DaemonResponse::SessionCreated(session) = rpc(
        &mut r,
        &mut w,
        1,
        DaemonRequest::SessionCreate {
            agent_id: "mock-editor".into(),
            command: "python3".into(),
            args: vec!["-u".into(), mock_script.display().to_string()],
            cwd: repo.display().to_string(),
            additional_directories: vec![],
            permission_mode: PermissionMode::Bypass,
            extra_env: vec![],
            protocol_preference: AcpProtocolPreference::V1,
            requested_session_id: None,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        },
    )
    .await
    else {
        panic!("expected SessionCreated");
    };
    let sid = session.ra_session_id;

    let _ = rpc(
        &mut r,
        &mut w,
        2,
        DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 0,
            mode: AttachMode::Controller,
        },
    )
    .await;

    // Turn 1
    let _ = rpc(
        &mut r,
        &mut w,
        3,
        DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: "apply turn1 edits".into(),
        },
    )
    .await;
    wait_turn_complete(&mut r).await;
    assert_eq!(
        std::fs::read_to_string(repo.join("app.txt")).unwrap(),
        "v2-from-turn1\n"
    );
    assert!(repo.join("extra1.txt").is_file());

    // Turn 2
    let _ = rpc(
        &mut r,
        &mut w,
        4,
        DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: "apply turn2 edits".into(),
        },
    )
    .await;
    wait_turn_complete(&mut r).await;
    assert_eq!(
        std::fs::read_to_string(repo.join("app.txt")).unwrap(),
        "v3-broken-turn2\n"
    );
    assert!(repo.join("junk2.txt").is_file());

    // List checkpoints: should have Turn 1 (v1-initial) and Turn 2 (v2-from-turn1 + extra1.txt).
    let DaemonResponse::CheckpointList(cps) = rpc(
        &mut r,
        &mut w,
        5,
        DaemonRequest::CheckpointList { session_id: sid },
    )
    .await
    else {
        panic!("expected CheckpointList");
    };
    assert_eq!(cps.len(), 2);
    assert_eq!(cps[0].turn_number, 1);
    assert_eq!(cps[1].turn_number, 2);

    // Preview diff from Turn 2 checkpoint -> should show app.txt & junk2.txt.
    let DaemonResponse::WorkspaceGitDiffResult(diff) = rpc(
        &mut r,
        &mut w,
        6,
        DaemonRequest::CheckpointDiff {
            session_id: sid,
            turn_number: 2,
        },
    )
    .await
    else {
        panic!("expected WorkspaceGitDiffResult");
    };
    assert!(diff.files.iter().any(|f| f.path == "app.txt"));
    assert!(diff.files.iter().any(|f| f.path == "junk2.txt"));

    // Fork Turn 1 into a fresh worktree -> worktree should have v1-initial without extra1.txt or junk2.txt!
    let DaemonResponse::CheckpointForked(forked) = rpc(
        &mut r,
        &mut w,
        7,
        DaemonRequest::CheckpointFork {
            session_id: sid,
            turn_number: 1,
            name: Some("alt-fork".into()),
            branch: None,
        },
    )
    .await
    else {
        panic!("expected CheckpointForked");
    };
    assert_eq!(
        std::fs::read_to_string(Path::new(&forked.worktree_path).join("app.txt")).unwrap(),
        "v1-initial\n"
    );
    assert!(!Path::new(&forked.worktree_path).join("extra1.txt").exists());

    // Undo last turn (restores Turn 2 pre-turn snapshot -> v2-from-turn1 + extra1.txt, removes junk2.txt).
    let DaemonResponse::CheckpointRestored(undone) = rpc(
        &mut r,
        &mut w,
        8,
        DaemonRequest::CheckpointUndo { session_id: sid },
    )
    .await
    else {
        panic!("expected CheckpointRestored");
    };
    assert_eq!(undone.turn_number, 2);
    assert_eq!(
        std::fs::read_to_string(repo.join("app.txt")).unwrap(),
        "v2-from-turn1\n"
    );
    assert!(repo.join("extra1.txt").is_file());
    assert!(!repo.join("junk2.txt").exists());

    // Rewind to Turn 1 (restores v1-initial, removes extra1.txt).
    let DaemonResponse::CheckpointRestored(rewound) = rpc(
        &mut r,
        &mut w,
        9,
        DaemonRequest::CheckpointRewind {
            session_id: sid,
            turn_number: 1,
        },
    )
    .await
    else {
        panic!("expected CheckpointRestored");
    };
    assert_eq!(rewound.turn_number, 1);
    assert_eq!(
        std::fs::read_to_string(repo.join("app.txt")).unwrap(),
        "v1-initial\n"
    );
    assert!(!repo.join("extra1.txt").exists());

    // Stop session, then prune inactive sessions + snapshot stores (`keep_latest = Some(0)`).
    let _ = rpc(
        &mut r,
        &mut w,
        10,
        DaemonRequest::SessionStop { session_id: sid },
    )
    .await;
    let DaemonResponse::PruneReport(report) = rpc(
        &mut r,
        &mut w,
        11,
        DaemonRequest::SessionPrune {
            max_age_days: None,
            keep_latest: Some(0),
            max_events_per_session: None,
            include_snapshots: true,
        },
    )
    .await
    else {
        panic!("expected PruneReport");
    };
    assert_eq!(report.sessions_deleted, 1);
    assert_eq!(report.snapshots_deleted, 1);
    assert!(report.reclaimed_bytes > 0);

    daemon.abort();
}
