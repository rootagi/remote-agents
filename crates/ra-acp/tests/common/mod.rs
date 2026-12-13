#![allow(dead_code)]

use ra_acp::{AcpAgentHandle, AcpLaunchSpec, AcpProviderEndpoint};
use ra_proto::{AcpProtocolPreference, NormalizedSessionEvent, PermissionMode};
use serde_json::Value;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::mpsc;

pub const SAMPLE_PNG_BASE64: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==";

pub fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tid = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>();
    let dir = std::env::temp_dir().join(format!("ra-acp-test-{prefix}-{nanos}-{tid}"));
    std::fs::create_dir_all(&dir).expect("create temp test dir");
    dir
}

pub fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

const MOCK_ACP_SERVER_PY: &str = r#"#!/usr/bin/env python3
import json
import os
import queue
import sys
import threading

for _stream in (sys.stdin, sys.stdout, sys.stderr):
    if hasattr(_stream, "reconfigure"):
        try:
            _stream.reconfigure(encoding="utf-8", errors="replace")
        except Exception:
            pass

LOG_PATH = os.environ.get("MOCK_LOG_FILE", "")
MODE = os.environ.get("MOCK_MODE", "v2")  # v1 | v2 | fallback_v1 | native_codex | crash_on_init | invalid_json
CAP_LOAD = os.environ.get("MOCK_CAP_LOAD", "1") == "1"
CAP_IMAGES = os.environ.get("MOCK_CAP_IMAGES", "1") == "1"
CAP_PROVIDERS = os.environ.get("MOCK_CAP_PROVIDERS", "1") == "1"
CAP_ADD_DIRS = os.environ.get("MOCK_CAP_ADD_DIRS", "1") == "1"
ERROR_METHOD = os.environ.get("MOCK_ERROR_METHOD", "")
ERROR_CODE = int(os.environ.get("MOCK_ERROR_CODE", "-32601"))
ERROR_MSG = os.environ.get("MOCK_ERROR_MSG", "injected method error")
PERM_SUBJECT = os.environ.get("MOCK_PERM_SUBJECT", "")  # "" | "tool_call" | "command"
PROMPT_DELAY_MS = int(os.environ.get("MOCK_PROMPT_DELAY_MS", "0"))
STDERR_FLOOD_BYTES = int(os.environ.get("MOCK_STDERR_FLOOD_BYTES", "0"))
EMIT_HOSTILE_ANSI = os.environ.get("MOCK_HOSTILE_ANSI", "0") == "1"

def log_req(msg):
    if LOG_PATH:
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write(json.dumps(msg, ensure_ascii=False) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def respond(req_id, result):
    send({"jsonrpc": "2.0", "id": req_id, "result": result})

def respond_err(req_id, code, message, data=None):
    err = {"code": code, "message": message}
    if data is not None:
        err["data"] = data
    send({"jsonrpc": "2.0", "id": req_id, "error": err})

def notify(method, params):
    send({"jsonrpc": "2.0", "method": method, "params": params})

def emit_stderr_flood():
    if STDERR_FLOOD_BYTES > 0:
        chunk = "STDERR_LOG_LINE_" + ("X" * 100) + "\n"
        written = 0
        while written < STDERR_FLOOD_BYTES:
            sys.stderr.write(chunk)
            written += len(chunk)
        sys.stderr.write("STDERR_TAIL_MARKER_OK\n")
        sys.stderr.flush()

def handle_acp():
    session_counter = 0
    cancelled = False

    if MODE == "crash_on_init":
        sys.stderr.write("fatal startup crash\n")
        sys.stderr.flush()
        sys.exit(17)

    if MODE == "invalid_json":
        sys.stdout.write("THIS_IS_NOT_JSON\n")
        sys.stdout.flush()
        sys.exit(0)

    emit_stderr_flood()

    next_server_req_id = 9000
    pending_server_replies = {}

    inbox = queue.Queue()

    def _stdin_reader():
        while True:
            line = sys.stdin.readline()
            if not line:
                inbox.put(None)
                return
            line = line.strip()
            if not line:
                continue
            inbox.put(json.loads(line))

    threading.Thread(target=_stdin_reader, daemon=True).start()

    def read_next_msg(timeout=None):
        try:
            return inbox.get(timeout=timeout)
        except queue.Empty:
            return "__TIMEOUT__"

    while True:
        msg = read_next_msg()
        if msg is None:
            break
        log_req(msg)

        if "id" in msg and "method" not in msg:
            pending_server_replies[msg["id"]] = msg
            continue

        method = msg.get("method", "")
        req_id = msg.get("id")
        params = msg.get("params", {}) or {}

        if ERROR_METHOD and method == ERROR_METHOD and req_id is not None:
            respond_err(req_id, ERROR_CODE, ERROR_MSG, {"method": method})
            continue

        if method == "initialize":
            req_ver = params.get("protocolVersion", 1)
            use_v2 = (MODE == "v2") or (MODE not in ("v1", "fallback_v1") and req_ver == 2)
            if use_v2:
                caps = {
                    "session": {
                        "prompt": {
                            "image": {} if CAP_IMAGES else None,
                            "embeddedContext": {},
                        },
                    }
                }
                if CAP_ADD_DIRS:
                    caps["session"]["additionalDirectories"] = {}
                if CAP_PROVIDERS:
                    caps["providers"] = {}
                respond(req_id, {
                    "protocolVersion": 2,
                    "info": {"name": "mock-acp-v2", "title": "Mock ACP v2", "version": "2.4.0"},
                    "capabilities": caps,
                    "authMethods": [{"type": "agent", "id": "api-key", "name": "API Key"}],
                })
            else:
                caps = {
                    "loadSession": CAP_LOAD,
                    "promptCapabilities": {
                        "image": CAP_IMAGES,
                        "audio": False,
                        "embeddedContext": True,
                    },
                    "sessionCapabilities": {},
                }
                if CAP_ADD_DIRS:
                    caps["sessionCapabilities"]["additionalDirectories"] = {}
                if CAP_PROVIDERS:
                    caps["providers"] = {}
                respond(req_id, {
                    "protocolVersion": 1,
                    "agentInfo": {"name": "mock-acp-v1", "title": "Mock ACP v1", "version": "1.2.3"},
                    "agentCapabilities": caps,
                    "authMethods": [{"id": "oauth", "name": "OAuth Login"}],
                })

        elif method == "session/new":
            session_counter += 1
            sid = f"upstream-sess-{session_counter}"
            respond(req_id, {"sessionId": sid})

        elif method in ("session/load", "session/resume"):
            sid = params.get("sessionId", "restored-sess")
            if MODE == "v2" or method == "session/resume":
                notify("session/update", {
                    "sessionId": sid,
                    "update": {"sessionUpdate": "replay_complete"}
                })
            respond(req_id, {})

        elif method == "providers/set":
            if not CAP_PROVIDERS:
                respond_err(req_id, -32601, "providers/set not supported")
            else:
                respond(req_id, {})

        elif method == "session/cancel":
            cancelled = True
            if req_id is not None:
                respond(req_id, {})

        elif method == "session/prompt":
            cancelled = False
            sid = params.get("sessionId", "unknown")
            blocks = params.get("prompt", [])
            text_parts = [b.get("text", "") for b in blocks if isinstance(b, dict) and b.get("type") == "text"]
            joined = " ".join(text_parts)

            if EMIT_HOSTILE_ANSI:
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        **({"messageId": "m-evil"} if MODE == "v2" else {}),
                        "content": {"type": "text", "text": "\u001b]52;c;cHdu\u0007hello\u202Eworld"}
                    }
                })

            if MODE == "v2":
                notify("session/update", {
                    "sessionId": sid,
                    "update": {"sessionUpdate": "state_update", "state": "running"}
                })
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "messageId": "t-1",
                        "content": {"type": "text", "text": "thinking..."}
                    }
                })
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-v2-1",
                        "title": "Inspect workspace",
                        "kind": "read",
                        "status": "completed"
                    }
                })
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "notice",
                        "severity": "info",
                        "title": "v2 notice",
                        "description": "all good"
                    }
                })
            else:
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_thought_chunk",
                        "content": {"type": "text", "text": "planning v1..."}
                    }
                })
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "tool_call",
                        "toolCallId": "tc-v1-1",
                        "title": "Run check",
                        "kind": "execute",
                        "status": "in_progress"
                    }
                })
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "tool_call_update",
                        "toolCallId": "tc-v1-1",
                        "status": "completed"
                    }
                })

            if PERM_SUBJECT:
                next_server_req_id += 1
                pid = next_server_req_id
                if MODE == "v2":
                    subj = (
                        {"type": "command", "command": "rm -rf /tmp/test", "cwd": "/tmp"}
                        if PERM_SUBJECT == "command"
                        else {
                            "type": "tool_call",
                            "toolCall": {
                                "toolCallId": "tc-perm",
                                "title": "Write Cargo.toml",
                                "kind": "edit",
                                "status": "pending"
                            }
                        }
                    )
                    send({
                        "jsonrpc": "2.0",
                        "id": pid,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": sid,
                            "title": "Allow dangerous action?",
                            "description": "Testing approval gate",
                            "subject": subj,
                            "options": [
                                {"optionId": "allow_once", "name": "Allow Once", "kind": "allow_once"},
                                {"optionId": "reject_once", "name": "Deny Once", "kind": "reject_once"},
                            ]
                        }
                    })
                else:
                    send({
                        "jsonrpc": "2.0",
                        "id": pid,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": sid,
                            "toolCall": {
                                "toolCallId": "tc-perm-v1",
                                "title": "Execute shell command",
                                "kind": "execute",
                                "status": "pending"
                            },
                            "options": [
                                {"optionId": "allow_once", "name": "Allow Once", "kind": "allow_once"},
                                {"optionId": "allow_always", "name": "Allow Always", "kind": "allow_always"},
                                {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"},
                            ]
                        }
                    })

                while pid not in pending_server_replies:
                    sub = read_next_msg()
                    if sub is None:
                        break
                    log_req(sub)
                    if "id" in sub and "method" not in sub:
                        pending_server_replies[sub["id"]] = sub
                    elif sub.get("method") == "session/cancel":
                        cancelled = True
                        if sub.get("id") is not None:
                            respond(sub["id"], {})

                reply = pending_server_replies.pop(pid, {})
                outcome = reply.get("result", {}).get("outcome", {})
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        **({"messageId": "m-perm"} if MODE == "v2" else {}),
                        "content": {"type": "text", "text": f"perm_outcome={json.dumps(outcome)}"}
                    }
                })

            if PROMPT_DELAY_MS > 0:
                steps = max(1, PROMPT_DELAY_MS // 25)
                for _ in range(steps):
                    sub = read_next_msg(timeout=0.025)
                    if sub == "__TIMEOUT__":
                        continue
                    if sub is None:
                        break
                    log_req(sub)
                    if sub.get("method") == "session/cancel":
                        cancelled = True
                        if sub.get("id") is not None:
                            respond(sub["id"], {})
                        break

            if cancelled:
                if MODE == "v2":
                    notify("session/update", {
                        "sessionId": sid,
                        "update": {
                            "sessionUpdate": "state_update",
                            "state": "idle",
                            "stopReason": "cancelled"
                        }
                    })
                    respond(req_id, {"messageId": "m-user-cancelled"})
                else:
                    respond(req_id, {"stopReason": "cancelled"})
                continue

            summary_msg = {
                "text": joined,
                "blockTypes": [b.get("type") for b in blocks if isinstance(b, dict)],
                "blockCount": len(blocks),
            }
            notify("session/update", {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    **({"messageId": "m-reply"} if MODE == "v2" else {}),
                    "content": {"type": "text", "text": f"echo:{json.dumps(summary_msg)}"}
                }
            })
            if MODE == "v2":
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "state_update",
                        "state": "idle",
                        "stopReason": "end_turn"
                    }
                })
                respond(req_id, {"messageId": "m-user-1"})
            else:
                respond(req_id, {"stopReason": "end_turn"})

        else:
            if req_id is not None:
                respond(req_id, {})

def handle_native_codex():
    next_id = 5000
    while True:
        line = sys.stdin.readline()
        if not line:
            break
        line = line.strip()
        if not line:
            continue
        msg = json.loads(line)
        log_req(msg)
        if "id" in msg and "method" not in msg:
            continue
        method = msg.get("method", "")
        req_id = msg.get("id")
        params = msg.get("params", {}) or {}
        if method == "initialize":
            respond(req_id, {"serverInfo": {"name": "codex-app-server", "version": "0.1.0"}})
        elif method == "thread/start":
            respond(req_id, {"thread": {"id": "thread-codex-1"}})
        elif method == "thread/resume":
            respond(req_id, {"thread": {"id": params.get("threadId", "thread-codex-resumed")}})
        elif method == "turn/start":
            tid = params.get("threadId", "thread-codex-1")
            turn_id = "turn-1"
            respond(req_id, {"turn": {"id": turn_id, "status": "inProgress"}})
            notify("turn/started", {"threadId": tid, "turn": {"id": turn_id}})
            if PERM_SUBJECT == "command":
                next_id += 1
                send({
                    "jsonrpc": "2.0",
                    "id": next_id,
                    "method": "item/commandExecution/requestApproval",
                    "params": {
                        "threadId": tid,
                        "turnId": turn_id,
                        "itemId": "cmd-1",
                        "command": "cargo check",
                        "cwd": "/tmp"
                    }
                })
                reply_line = sys.stdin.readline().strip()
                reply = json.loads(reply_line)
                log_req(reply)
                dec = reply.get("result", {}).get("decision", "decline")
                notify("item/agentMessage/delta", {"threadId": tid, "turnId": turn_id, "delta": f"approval={dec} "})
            input_text = ""
            for item in params.get("input", []):
                if item.get("type") == "text":
                    input_text += item.get("text", "")
            notify("item/agentMessage/delta", {"threadId": tid, "turnId": turn_id, "delta": f"codex_ok:{input_text}"})
            notify("turn/completed", {"threadId": tid, "turn": {"id": turn_id, "status": "completed"}})
        elif method == "turn/interrupt":
            if req_id is not None:
                respond(req_id, {})
            notify("turn/completed", {
                "threadId": params.get("threadId", "thread-codex-1"),
                "turn": {"id": params.get("turnId", "turn-1"), "status": "interrupted"}
            })
        else:
            if req_id is not None:
                respond(req_id, {})

if __name__ == "__main__":
    if MODE == "native_codex":
        handle_native_codex()
    else:
        handle_acp()
"#;

pub struct MockAgentHarness {
    pub dir: PathBuf,
    pub script_path: PathBuf,
    pub log_path: PathBuf,
    pub env: BTreeMap<String, String>,
}

impl MockAgentHarness {
    pub fn new(name: &str, mode: &str) -> Self {
        let dir = make_temp_dir(name);
        let script_path = dir.join("mock_agent.py");
        let log_path = dir.join("requests.jsonl");
        std::fs::write(&script_path, MOCK_ACP_SERVER_PY).expect("write mock_agent.py");
        let mut env = BTreeMap::new();
        env.insert("MOCK_MODE".into(), mode.into());
        env.insert("MOCK_LOG_FILE".into(), log_path.display().to_string());
        Self {
            dir,
            script_path,
            log_path,
            env,
        }
    }

    pub fn with_env(mut self, k: &str, v: &str) -> Self {
        self.env.insert(k.to_string(), v.to_string());
        self
    }

    pub fn launch_spec(
        &self,
        protocol_preference: AcpProtocolPreference,
        cwd: &Path,
    ) -> AcpLaunchSpec {
        AcpLaunchSpec {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), self.script_path.display().to_string()],
            cwd: cwd.to_path_buf(),
            additional_directories: Vec::new(),
            env: self
                .env
                .iter()
                .map(|(k, v)| (k.clone(), v.clone()))
                .collect(),
            permission_mode: PermissionMode::Ask,
            protocol_preference,
            resume_upstream_session_id: None,
            broker_providers: Vec::new(),
            native_codex: false,
            remote_backend: None,
            mcp_servers: Vec::new(),
            clear_inherited_env: false,
            initial_prompt_preamble: None,
            teleport_tool_policy: ra_acp::TeleportToolPolicy::Disabled,
        }
    }

    pub fn logged_messages(&self) -> Vec<Value> {
        let Ok(raw) = std::fs::read_to_string(&self.log_path) else {
            return Vec::new();
        };
        raw.lines()
            .filter(|l| !l.trim().is_empty())
            .filter_map(|l| serde_json::from_str::<Value>(l).ok())
            .collect()
    }

    pub fn logged_methods(&self) -> Vec<String> {
        self.logged_messages()
            .into_iter()
            .filter_map(|v| v.get("method").and_then(|m| m.as_str()).map(str::to_string))
            .collect()
    }
}

impl Drop for MockAgentHarness {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

pub async fn spawn_mock_acp(
    spec: AcpLaunchSpec,
) -> Result<
    (
        AcpAgentHandle,
        mpsc::UnboundedReceiver<NormalizedSessionEvent>,
    ),
    ra_acp::AcpError,
> {
    let (tx, rx) = mpsc::unbounded_channel();
    let handle = AcpAgentHandle::spawn_and_start(spec, tx).await?;
    Ok((handle, rx))
}

pub async fn run_prompt_collecting_events<Fut, R>(
    prompt_fut: Fut,
    handle: &Arc<AcpAgentHandle>,
    rx: &mut mpsc::UnboundedReceiver<NormalizedSessionEvent>,
    perm_decision: Option<ra_proto::PermissionDecision>,
) -> (Result<R, ra_acp::AcpError>, Vec<NormalizedSessionEvent>)
where
    Fut: std::future::Future<Output = Result<R, ra_acp::AcpError>>,
{
    let _ = (prompt_fut, handle, rx, perm_decision);
    unreachable!()
}

pub async fn drain_rx_briefly(
    rx: &mut mpsc::UnboundedReceiver<NormalizedSessionEvent>,
    quiet_ms: u64,
) -> Vec<NormalizedSessionEvent> {
    let mut events = Vec::new();
    let max_wait = tokio::time::sleep(Duration::from_secs(5));
    tokio::pin!(max_wait);
    loop {
        tokio::select! {
            _ = &mut max_wait => break,
            _ = tokio::time::sleep(Duration::from_millis(quiet_ms)) => break,
            maybe = rx.recv() => {
                match maybe {
                    Some(ev) => events.push(ev),
                    None => break,
                }
            }
        }
    }
    events
}

pub async fn collect_until_prompt_done<T, Fut>(
    prompt_fut: Fut,
    rx: &mut mpsc::UnboundedReceiver<NormalizedSessionEvent>,
) -> (Result<T, ra_acp::AcpError>, Vec<NormalizedSessionEvent>)
where
    Fut: std::future::Future<Output = Result<T, ra_acp::AcpError>>,
{
    let mut events = Vec::new();
    tokio::pin!(prompt_fut);
    let timeout = tokio::time::sleep(Duration::from_secs(10));
    tokio::pin!(timeout);
    let res = loop {
        tokio::select! {
            _ = &mut timeout => panic!("timed out waiting for prompt completion; collected={events:?}"),
            r = &mut prompt_fut => break r,
            maybe = rx.recv() => {
                if let Some(ev) = maybe {
                    events.push(ev);
                }
            }
        }
    };
    while let Ok(ev) = rx.try_recv() {
        events.push(ev);
    }
    events.extend(drain_rx_briefly(rx, 80).await);
    (res, events)
}

pub fn sample_provider_endpoint() -> AcpProviderEndpoint {
    AcpProviderEndpoint {
        provider_id: "openai".into(),
        api_type: ra_proto::BrokerLlmApi::OpenAi,
        base_url: "http://127.0.0.1:41234/v1".into(),
        headers: vec![("Authorization".into(), "Bearer ra-ephemeral-token".into())],
    }
}
