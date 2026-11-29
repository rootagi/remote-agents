use ra_acp::{
    AcpAgentHandle, AcpLaunchSpec, RemoteTerminalExit, RemoteTerminalOutput, RemoteWorkspaceBackend,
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
                .rpc(DaemonRequest::RemotePtySpawn {
                    cwd: cwd.unwrap_or_else(|| self.workspace.clone()),
                    command,
                    args,
                    env,
                    cols: 80,
                    rows: 24,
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
        let _ = run_daemon_server_with_config(sock_clone, db_clone, server_cfg).await;
    });

    // Wait for daemon socket to come up
    for _ in 0..50 {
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
