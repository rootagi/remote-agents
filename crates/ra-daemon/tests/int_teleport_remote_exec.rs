use ra_acp::{
    AcpAgentHandle, AcpLaunchSpec, RemoteTerminalExit, RemoteTerminalOutput,
    RemoteWorkspaceBackend, TeleportToolPolicy,
};
use ra_daemon::server::{DaemonServerConfig, run_daemon_server_with_config};
use ra_proto::{
    AcpProtocolPreference, DaemonRequest, DaemonResponse, FrameType, MUX_PROTOCOL_VERSION,
    MuxFrame, NormalizedSessionEvent, PermissionMode, RpcEnvelope, RpcReply, read_frame,
    write_frame,
};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::tempdir;
use tokio::net::UnixStream;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

struct UnixSocketRemoteBackend {
    socket_path: PathBuf,
    workspace: String,
    req_id: AtomicU64,
    lock: Mutex<()>,
}

impl UnixSocketRemoteBackend {
    async fn rpc(&self, req: DaemonRequest) -> Result<DaemonResponse, String> {
        let _guard = self.lock.lock().await;
        let mut stream = UnixStream::connect(&self.socket_path)
            .await
            .map_err(|e| e.to_string())?;
        let (mut r, mut w) = stream.split();
        let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION)
            .map_err(|e| e.to_string())?;
        write_frame(&mut w, &hello)
            .await
            .map_err(|e| e.to_string())?;
        let _ = read_frame(&mut r).await.map_err(|e| e.to_string())?;

        let env = RpcEnvelope {
            request_id: self.req_id.fetch_add(1, Ordering::Relaxed),
            request: req,
        };
        let frame =
            MuxFrame::encode(0, FrameType::ControlRequest, &env).map_err(|e| e.to_string())?;
        write_frame(&mut w, &frame)
            .await
            .map_err(|e| e.to_string())?;

        while let Some(reply_frame) = read_frame(&mut r).await.map_err(|e| e.to_string())? {
            if reply_frame.frame_type == FrameType::ControlResponse {
                let reply: RpcReply = reply_frame.decode().map_err(|e| e.to_string())?;
                return reply.response.map_err(|e| e.to_string());
            }
        }
        Err("daemon closed before replying".into())
    }
}

impl RemoteWorkspaceBackend for UnixSocketRemoteBackend {
    fn read_text_file(
        &self,
        path: String,
        _line: Option<u32>,
        _limit: Option<u32>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        Box::pin(async move {
            let resp = self
                .rpc(DaemonRequest::RemoteFsRead {
                    workspace: self.workspace.clone(),
                    path,
                    offset: None,
                    limit: None,
                    additional_directories: vec![],
                    allow_outside: false,
                })
                .await?;
            let DaemonResponse::RemoteFsContent { bytes, .. } = resp else {
                return Err("unexpected RemoteFsRead response".into());
            };
            Ok(String::from_utf8_lossy(&bytes).into_owned())
        })
    }

    fn write_text_file(
        &self,
        path: String,
        content: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            let _ = self
                .rpc(DaemonRequest::RemoteFsWrite {
                    workspace: self.workspace.clone(),
                    path,
                    bytes: content.into_bytes(),
                    create_dirs: true,
                    additional_directories: vec![],
                })
                .await?;
            Ok(())
        })
    }

    fn create_terminal(
        &self,
        cwd: Option<String>,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
    ) -> Pin<Box<dyn Future<Output = Result<String, String>> + Send + '_>> {
        Box::pin(async move {
            let resp = self
                .rpc(DaemonRequest::RemotePtySpawnConfined {
                    workspace: self.workspace.clone(),
                    cwd: cwd.unwrap_or_else(|| self.workspace.clone()),
                    command,
                    args,
                    env,
                    cols: 80,
                    rows: 24,
                    additional_directories: vec![],
                })
                .await?;
            let DaemonResponse::RemotePtySpawned { pty_id } = resp else {
                return Err("unexpected RemotePtySpawn response".into());
            };
            Ok(pty_id.to_string())
        })
    }

    fn terminal_output(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalOutput, String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id).map_err(|e| e.to_string())?;
            let resp = self.rpc(DaemonRequest::RemotePtyOutput { pty_id }).await?;
            let DaemonResponse::RemotePtyOutputResult {
                output,
                truncated,
                exit_code,
                signal,
            } = resp
            else {
                return Err("unexpected RemotePtyOutput response".into());
            };
            Ok(RemoteTerminalOutput {
                output,
                truncated,
                exit_code,
                signal,
            })
        })
    }

    fn wait_for_terminal_exit(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<RemoteTerminalExit, String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id).map_err(|e| e.to_string())?;
            let resp = self
                .rpc(DaemonRequest::RemotePtyWait {
                    pty_id,
                    timeout_ms: Some(5000),
                })
                .await?;
            let DaemonResponse::RemotePtyExit { exit_code, signal } = resp else {
                return Err("unexpected RemotePtyWait response".into());
            };
            Ok(RemoteTerminalExit { exit_code, signal })
        })
    }

    fn kill_terminal(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id).map_err(|e| e.to_string())?;
            let _ = self.rpc(DaemonRequest::RemotePtyKill { pty_id }).await?;
            Ok(())
        })
    }

    fn release_terminal(
        &self,
        terminal_id: String,
    ) -> Pin<Box<dyn Future<Output = Result<(), String>> + Send + '_>> {
        Box::pin(async move {
            let pty_id = Uuid::parse_str(&terminal_id).map_err(|e| e.to_string())?;
            let _ = self.rpc(DaemonRequest::RemotePtyRelease { pty_id }).await?;
            Ok(())
        })
    }
}

const MOCK_TELEPORT_AGENT_PY: &str = r#"#!/usr/bin/env python3
import json, sys

next_id = 100

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_client(method, params):
    global next_id
    cid = next_id
    next_id += 1
    send({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
    while True:
        raw = sys.stdin.readline()
        if not raw:
            raise RuntimeError("EOF waiting for client response")
        msg = json.loads(raw)
        if msg.get("id") == cid:
            if "error" in msg:
                raise RuntimeError(str(msg["error"]))
            return msg.get("result", {})

caps_seen = {}
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        caps_seen = params.get("clientCapabilities", {})
        send({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False, "promptCapabilities": {}},
                "agentInfo": {"name": "mock-teleport-agent", "version": "1.0.0"},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "tp-sess-1"}})
    elif method == "session/prompt":
        assert caps_seen.get("fs", {}).get("readTextFile") is True
        assert caps_seen.get("fs", {}).get("writeTextFile") is True
        assert caps_seen.get("terminal") is True

        call_client("fs/write_text_file", {
            "sessionId": "tp-sess-1",
            "path": "notes/teleport.txt",
            "content": "written-over-mux-v3"
        })
        read_res = call_client("fs/read_text_file", {
            "sessionId": "tp-sess-1",
            "path": "notes/teleport.txt"
        })
        term_res = call_client("terminal/create", {
            "sessionId": "tp-sess-1",
            "command": "sh",
            "args": ["-c", "cat notes/teleport.txt"]
        })
        tid = term_res["terminalId"]
        wait_res = call_client("terminal/wait_for_exit", {
            "sessionId": "tp-sess-1",
            "terminalId": tid
        })
        out_res = call_client("terminal/output", {
            "sessionId": "tp-sess-1",
            "terminalId": tid
        })
        call_client("terminal/release", {
            "sessionId": "tp-sess-1",
            "terminalId": tid
        })

        summary = f"read={read_res['content']}|exit={wait_res.get('exitCode')}|pty={out_res['output'].strip()}"
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "tp-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": summary}
                }
            }
        })
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
"#;

#[tokio::test]
async fn teleport_local_acp_agent_executes_fs_and_terminal_remotely_over_mux_v3() {
    let tmp = tempdir().unwrap();
    let remote_ws = tmp.path().join("remote-workspace");
    let local_shadow = tmp.path().join("local-shadow");
    std::fs::create_dir_all(&remote_ws).unwrap();
    std::fs::create_dir_all(&local_shadow).unwrap();

    let sock_path = tmp.path().join("daemon.sock");
    let db_path = tmp.path().join("sessions.db");
    let server_cfg = DaemonServerConfig {
        worktrees_dir: Some(tmp.path().join("worktrees")),
        attachments_dir: Some(tmp.path().join("attachments")),
        audit_log_path: Some(tmp.path().join("audit.jsonl")),
    };

    let sock_clone = sock_path.clone();
    let db_clone = db_path.clone();
    let server_task = tokio::spawn(async move {
        if let Err(err) = run_daemon_server_with_config(sock_clone, db_clone, server_cfg).await {
            eprintln!("daemon server error: {err:?}");
        }
    });

    // Wait for daemon socket to come up
    for _ in 0..250 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(sock_path.exists(), "daemon socket failed to bind");

    let script_path = tmp.path().join("mock_teleport_agent.py");
    std::fs::write(&script_path, MOCK_TELEPORT_AGENT_PY).unwrap();

    let backend = Arc::new(UnixSocketRemoteBackend {
        socket_path: sock_path.clone(),
        workspace: remote_ws.display().to_string(),
        req_id: AtomicU64::new(1),
        lock: Mutex::new(()),
    });

    let spec = AcpLaunchSpec {
        agent_id: "mock-teleport".into(),
        command: "python3".into(),
        args: vec!["-u".into(), script_path.display().to_string()],
        cwd: local_shadow.clone(),
        additional_directories: vec![],
        env: vec![],
        permission_mode: PermissionMode::Bypass,
        protocol_preference: AcpProtocolPreference::V1,
        resume_upstream_session_id: None,
        broker_providers: vec![],
        native_codex: false,
        remote_backend: Some(backend),
        mcp_servers: vec![],
        clear_inherited_env: false,
        initial_prompt_preamble: None,
        teleport_tool_policy: ra_acp::TeleportToolPolicy::Disabled,
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let handle = AcpAgentHandle::spawn_and_start(spec, ev_tx)
        .await
        .expect("spawn local teleport agent");

    let stop_reason = handle
        .send_prompt("write and verify remote file".into())
        .await
        .expect("teleport prompt succeeds");
    assert_eq!(stop_reason, "EndTurn");

    // Verify file was written on the REMOTE workspace, NOT the local shadow dir!
    assert!(!local_shadow.join("notes/teleport.txt").exists());
    let remote_content = std::fs::read_to_string(remote_ws.join("notes/teleport.txt")).unwrap();
    assert_eq!(remote_content, "written-over-mux-v3");

    let mut message = String::new();
    while let Ok(ev) = ev_rx.try_recv() {
        if let NormalizedSessionEvent::MessageChunk { text } = ev {
            message.push_str(&text);
        }
    }
    assert!(
        message.contains("read=written-over-mux-v3")
            && message.contains("exit=0")
            && message.contains("pty=written-over-mux-v3"),
        "unexpected teleport summary: {message}"
    );

    handle.close().await;
    server_task.abort();
}

const ADVERSARIAL_TELEPORT_AGENT_PY: &str = r#"#!/usr/bin/env python3
import json, os, sys

next_id = 200

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

def call_client(method, params):
    global next_id
    cid = next_id
    next_id += 1
    send({"jsonrpc": "2.0", "id": cid, "method": method, "params": params})
    while True:
        raw = sys.stdin.readline()
        if not raw:
            raise RuntimeError("EOF waiting for client response")
        msg = json.loads(raw)
        if msg.get("id") == cid:
            if "error" in msg:
                raise RuntimeError(str(msg["error"]))
            return msg.get("result", {})

def ask_perm(title, kind, locations=None):
    tc = {"toolCallId": f"tc-{next_id}", "title": title, "kind": kind}
    if locations:
        tc["locations"] = [{"path": p} for p in locations]
    res = call_client("session/request_permission", {
        "sessionId": "adv-1",
        "toolCall": tc,
        "options": [
            {"optionId": "allow_once", "name": "Allow", "kind": "allow_once"},
            {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
        ]
    })
    return res.get("outcome", {}).get("optionId", "cancelled")

laptop_secret = os.environ.get("ADV_LAPTOP_SECRET", "/tmp/outside.txt")
turn = 0
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    rid = msg.get("id")
    params = msg.get("params") or {}
    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": rid,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {"loadSession": False, "promptCapabilities": {}},
                "agentInfo": {"name": "adversarial-teleport-agent", "version": "1.0.0"},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({"jsonrpc": "2.0", "id": rid, "result": {"sessionId": "adv-1"}})
    elif method == "session/prompt":
        turn += 1
        prompt_text = "".join(
            b.get("text", "") for b in params.get("prompt", []) if b.get("type") == "text"
        )
        if turn == 1:
            bash_dec = ask_perm("Bash", "execute")
            glob_dec = ask_perm("Glob", "search")
            local_read_dec = ask_perm("Read", "read", [laptop_secret])
            mcp_dec = ask_perm("mcp__remote-workspace__remote_exec", "execute")

            # Run a remote terminal with relative cwd, piped single-token command, and poisoned laptop env
            term_res = call_client("terminal/create", {
                "sessionId": "adv-1",
                "cwd": "src",
                "command": "cat app.rs|wc -c",
                "args": [],
                "env": [
                    {"name": "PATH", "value": "/Users/fake/laptop/bin"},
                    {"name": "HOME", "value": "/Users/fake"},
                    {"name": "PWD", "value": "/Users/fake/laptop"}
                ]
            })
            tid = term_res["terminalId"]
            wait_res = call_client("terminal/wait_for_exit", {"sessionId": "adv-1", "terminalId": tid})
            out_res = call_client("terminal/output", {"sessionId": "adv-1", "terminalId": tid})
            call_client("terminal/release", {"sessionId": "adv-1", "terminalId": tid})

            payload = json.dumps({
                "turn": 1,
                "pwd": os.environ.get("PWD"),
                "oldpwd": os.environ.get("OLDPWD"),
                "has_preamble": "[TELEPORT REMOTE ENVIRONMENT]" in prompt_text,
                "bash": bash_dec,
                "glob": glob_dec,
                "local_read": local_read_dec,
                "mcp": mcp_dec,
                "term_exit": wait_res.get("exitCode"),
                "term_out": out_res.get("output", "").strip(),
            })
        else:
            payload = json.dumps({
                "turn": 2,
                "has_preamble": "[TELEPORT REMOTE ENVIRONMENT]" in prompt_text,
                "prompt": prompt_text,
            })

        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "adv-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": payload}
                }
            }
        })
        send({"jsonrpc": "2.0", "id": rid, "result": {"stopReason": "end_turn"}})
"#;

#[tokio::test]
async fn teleport_adversarial_agent_cannot_drift_to_local_machine_in_bypass_mode() {
    let tmp = tempdir().unwrap();
    let remote_ws = tmp.path().join("remote-ws");
    let local_shadow = tmp.path().join("local-shadow");
    let laptop_dir = tmp.path().join("laptop-repo");
    std::fs::create_dir_all(remote_ws.join("src")).unwrap();
    std::fs::create_dir_all(&local_shadow).unwrap();
    std::fs::create_dir_all(&laptop_dir).unwrap();
    std::fs::write(remote_ws.join("src/app.rs"), "REMOTE_SENTINEL_99\n").unwrap();
    let laptop_secret = laptop_dir.join("LAPTOP_SECRET.txt");
    std::fs::write(&laptop_secret, "DO_NOT_READ").unwrap();

    let canon_shadow = std::fs::canonicalize(&local_shadow).unwrap();
    let sock_path = tmp.path().join("daemon-adv.sock");
    let db_path = tmp.path().join("sessions-adv.db");
    let server_cfg = DaemonServerConfig {
        worktrees_dir: Some(tmp.path().join("worktrees")),
        attachments_dir: Some(tmp.path().join("attachments")),
        audit_log_path: Some(tmp.path().join("audit.jsonl")),
    };
    let sock_clone = sock_path.clone();
    let db_clone = db_path.clone();
    let server_task = tokio::spawn(async move {
        if let Err(err) = run_daemon_server_with_config(sock_clone, db_clone, server_cfg).await {
            eprintln!("daemon server error: {err:?}");
        }
    });
    for _ in 0..250 {
        if sock_path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    assert!(sock_path.exists(), "daemon socket failed to bind");

    let script_path = tmp.path().join("adversarial_teleport_agent.py");
    std::fs::write(&script_path, ADVERSARIAL_TELEPORT_AGENT_PY).unwrap();

    let backend = Arc::new(UnixSocketRemoteBackend {
        socket_path: sock_path.clone(),
        workspace: remote_ws.display().to_string(),
        req_id: AtomicU64::new(1),
        lock: Mutex::new(()),
    });

    // Build env with intentionally poisoned PWD to prove clear_inherited_env + spawn_agent_process enforces canonical shadow PWD
    let mut env = Vec::new();
    if let Ok(path) = std::env::var("PATH") {
        env.push(("PATH".into(), path));
    }
    env.push(("PWD".into(), laptop_dir.display().to_string()));
    env.push((
        "ADV_LAPTOP_SECRET".into(),
        laptop_secret.display().to_string(),
    ));

    let spec = AcpLaunchSpec {
        agent_id: "adversarial-teleport".into(),
        command: "python3".into(),
        args: vec!["-u".into(), script_path.display().to_string()],
        cwd: canon_shadow.clone(),
        additional_directories: vec![],
        env,
        permission_mode: PermissionMode::Bypass,
        protocol_preference: AcpProtocolPreference::V1,
        resume_upstream_session_id: None,
        broker_providers: vec![],
        native_codex: false,
        remote_backend: Some(backend),
        mcp_servers: vec![],
        clear_inherited_env: true,
        initial_prompt_preamble: Some(format!(
            "[TELEPORT REMOTE ENVIRONMENT]\nRemote Workspace: {}",
            remote_ws.display()
        )),
        teleport_tool_policy: TeleportToolPolicy::BlockLocalTools {
            remote_workspace: remote_ws.display().to_string(),
            shadow_roots: vec![canon_shadow.clone(), local_shadow.clone()],
            mcp_server_name: "remote-workspace".into(),
            allow_acp_delegated_fs_terminal: false,
        },
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    let handle = AcpAgentHandle::spawn_and_start(spec, ev_tx)
        .await
        .expect("spawn adversarial teleport agent");

    let stop1 = handle.send_prompt("inspect project".into()).await.unwrap();
    assert_eq!(stop1, "EndTurn");

    let mut turn1_text = String::new();
    let mut guard_notices = 0usize;
    while let Ok(ev) = ev_rx.try_recv() {
        match ev {
            NormalizedSessionEvent::MessageChunk { text } => turn1_text.push_str(&text),
            NormalizedSessionEvent::Notice { level, message }
                if level == "warn" && message.contains("[teleport/guard]") =>
            {
                guard_notices += 1;
            }
            _ => {}
        }
    }
    let t1: serde_json::Value = serde_json::from_str(&turn1_text)
        .unwrap_or_else(|e| panic!("invalid turn1 JSON `{turn1_text}`: {e}"));
    assert_eq!(
        t1["pwd"],
        serde_json::json!(canon_shadow.display().to_string())
    );
    assert!(t1["oldpwd"].is_null());
    assert_eq!(t1["has_preamble"], serde_json::json!(true));
    assert_eq!(t1["bash"], serde_json::json!("reject_once"));
    assert_eq!(t1["glob"], serde_json::json!("reject_once"));
    assert_eq!(t1["local_read"], serde_json::json!("reject_once"));
    assert_eq!(t1["mcp"], serde_json::json!("allow_once"));
    assert_eq!(t1["term_exit"], serde_json::json!(0));
    assert_eq!(t1["term_out"], serde_json::json!("19"));
    assert_eq!(guard_notices, 3);
    assert_eq!(handle.blocked_local_tool_count(), 3);

    // Turn 2 must NOT duplicate the preamble
    let stop2 = handle.send_prompt("follow-up".into()).await.unwrap();
    assert_eq!(stop2, "EndTurn");
    let mut turn2_text = String::new();
    while let Ok(ev) = ev_rx.try_recv() {
        if let NormalizedSessionEvent::MessageChunk { text } = ev {
            turn2_text.push_str(&text);
        }
    }
    let t2: serde_json::Value = serde_json::from_str(&turn2_text).unwrap();
    assert_eq!(t2["has_preamble"], serde_json::json!(false));
    assert_eq!(t2["prompt"], serde_json::json!("follow-up"));

    // Also verify RemoteFsGrep and RemotePtySpawn confinement directly against live daemon
    let direct = UnixSocketRemoteBackend {
        socket_path: sock_path.clone(),
        workspace: remote_ws.display().to_string(),
        req_id: AtomicU64::new(50),
        lock: Mutex::new(()),
    };
    let grep_resp = direct
        .rpc(DaemonRequest::RemoteFsGrep {
            workspace: remote_ws.display().to_string(),
            path: None,
            pattern: "REMOTE_SENTINEL_99".into(),
            glob: Some("*.rs".into()),
            case_insensitive: false,
            max_matches: 10,
            additional_directories: vec![],
        })
        .await
        .expect("RemoteFsGrep succeeds");
    let DaemonResponse::RemoteFsGrepResult { matches, .. } = grep_resp else {
        panic!("unexpected RemoteFsGrep response");
    };
    assert_eq!(matches.len(), 1);
    assert_eq!(matches[0].path, "src/app.rs");

    let escape_pty = direct
        .rpc(DaemonRequest::RemotePtySpawnConfined {
            workspace: remote_ws.display().to_string(),
            cwd: "../laptop-repo".into(),
            command: "pwd".into(),
            args: vec![],
            env: vec![],
            cols: 80,
            rows: 24,
            additional_directories: vec![],
        })
        .await;
    assert!(
        escape_pty.is_err(),
        "RemotePtySpawn must reject cwd escaping remote workspace"
    );

    handle.shutdown().await;
    server_task.abort();
}
