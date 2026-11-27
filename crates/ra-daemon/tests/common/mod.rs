#![allow(dead_code)]

use ra_daemon::server::{DaemonServerConfig, run_daemon_server_with_config};
use ra_proto::{
    DaemonRequest, DaemonResponse, FrameType, MUX_PROTOCOL_VERSION, MuxFrame, RpcEnvelope,
    RpcReply, SequencedEvent, StreamOpenMeta, read_frame, write_frame,
};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::net::UnixStream;
use tokio::sync::{Mutex as AsyncMutex, mpsc};
use tokio::task::JoinHandle;
use uuid::Uuid;

pub fn make_temp_dir(prefix: &str) -> PathBuf {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let tid = format!("{:?}", std::thread::current().id())
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect::<String>();
    let dir = std::env::temp_dir().join(format!("ra-daemon-test-{prefix}-{nanos}-{tid}"));
    std::fs::create_dir_all(&dir).expect("create temp daemon test dir");
    dir
}

pub fn python_available() -> bool {
    Command::new("python3")
        .arg("--version")
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

/// Self-contained Python mock ACP v1/v2 server with Model B HTTP-broker probe support.
pub const MOCK_ACP_DAEMON_AGENT_PY: &str = r#"#!/usr/bin/env python3
import http.client
import json
import os
import select
import sys
import urllib.parse

MODE = os.environ.get("MOCK_MODE", "v2")
LOG_PATH = os.environ.get("MOCK_LOG_FILE", "")
EXIT_CODE_AFTER_PROMPT = int(os.environ.get("MOCK_CRASH_AFTER_PROMPT_CODE", "0"))
PERM_ON_PROMPT = os.environ.get("MOCK_PERM_ON_PROMPT", "0") == "1"
PROMPT_DELAY_MS = int(os.environ.get("MOCK_PROMPT_DELAY_MS", "0"))
CALL_BROKER_ON_PROMPT = os.environ.get("MOCK_CALL_BROKER_ON_PROMPT", "0") == "1"
FORCE_BAD_TOKEN = os.environ.get("MOCK_BAD_BROKER_TOKEN", "0") == "1"

configured_providers = {}

def log_entry(obj):
    if LOG_PATH:
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write(json.dumps(obj, ensure_ascii=False) + "\n")

def send(obj):
    sys.stdout.write(json.dumps(obj, ensure_ascii=False) + "\n")
    sys.stdout.flush()

def respond(req_id, result):
    send({"jsonrpc": "2.0", "id": req_id, "result": result})

def notify(method, params):
    send({"jsonrpc": "2.0", "method": method, "params": params})

def invoke_broker_chat(prompt_text):
    # Pick either providers/set endpoint or OPENAI_BASE_URL from environment
    base_url = None
    headers = {}
    if configured_providers:
        first = next(iter(configured_providers.values()))
        base_url = first.get("baseUrl")
        raw_headers = first.get("headers") or {}
        if isinstance(raw_headers, dict):
            for k, v in raw_headers.items():
                headers[str(k)] = str(v)
        elif isinstance(raw_headers, list):
            for h in raw_headers:
                if isinstance(h, dict) and "name" in h and "value" in h:
                    headers[h["name"]] = h["value"]
                elif isinstance(h, (list, tuple)) and len(h) == 2:
                    headers[h[0]] = h[1]
    if not base_url:
        base_url = os.environ.get("OPENAI_BASE_URL", "")
        api_key = os.environ.get("OPENAI_API_KEY", "")
        if api_key:
            headers["Authorization"] = f"Bearer {api_key}"
    if FORCE_BAD_TOKEN:
        headers["Authorization"] = "Bearer wrong-ephemeral-token"
    if not base_url:
        return 0, "no_broker_url"
    parsed = urllib.parse.urlparse(base_url)
    host = parsed.hostname or "127.0.0.1"
    port = parsed.port or 80
    path = parsed.path.rstrip("/") + "/v1/chat/completions"
    body = json.dumps({"model": "gpt-4o", "messages": [{"role": "user", "content": prompt_text}]}).encode("utf-8")
    headers["Content-Type"] = "application/json"
    headers["Content-Length"] = str(len(body))
    try:
        conn = http.client.HTTPConnection(host, port, timeout=5)
        conn.request("POST", path, body=body, headers=headers)
        resp = conn.getresponse()
        raw = resp.read().decode("utf-8", errors="replace")
        conn.close()
        return resp.status, raw
    except Exception as exc:
        return 599, str(exc)

def main():
    next_srv_id = 8000
    pending_replies = {}
    sess_counter = 0

    def read_msg():
        while True:
            line = sys.stdin.readline()
            if not line:
                return None
            line = line.strip()
            if not line:
                continue
            return json.loads(line)

    while True:
        msg = read_msg()
        if msg is None:
            break
        log_entry(msg)
        if "id" in msg and "method" not in msg:
            pending_replies[msg["id"]] = msg
            continue
        method = msg.get("method", "")
        req_id = msg.get("id")
        params = msg.get("params", {}) or {}

        if method == "initialize":
            req_ver = params.get("protocolVersion", 1)
            use_v2 = (MODE == "v2") and req_ver == 2
            if use_v2:
                respond(req_id, {
                    "protocolVersion": 2,
                    "info": {"name": "mock-daemon-agent", "version": "2.0.0"},
                    "capabilities": {
                        "session": {
                            "prompt": {"image": {}, "embeddedContext": {}},
                            "additionalDirectories": {},
                        },
                        "providers": {},
                    },
                })
            else:
                respond(req_id, {
                    "protocolVersion": 1,
                    "agentInfo": {"name": "mock-daemon-agent", "version": "1.0.0"},
                    "agentCapabilities": {
                        "loadSession": True,
                        "promptCapabilities": {"image": True, "embeddedContext": True},
                        "sessionCapabilities": {"additionalDirectories": {}},
                        "providers": {},
                    },
                })
        elif method == "session/new":
            sess_counter += 1
            respond(req_id, {"sessionId": f"up-{sess_counter}"})
        elif method in ("session/load", "session/resume"):
            sid = params.get("sessionId", "up-resumed")
            if MODE == "v2" or method == "session/resume":
                notify("session/update", {"sessionId": sid, "update": {"sessionUpdate": "replay_complete"}})
            respond(req_id, {})
        elif method == "providers/set":
            pid = params.get("providerId", "default")
            configured_providers[pid] = params
            respond(req_id, {})
        elif method == "session/prompt":
            sid = params.get("sessionId", "up-1")
            blocks = params.get("prompt", [])
            txt = " ".join(b.get("text", "") for b in blocks if isinstance(b, dict) and b.get("type") == "text")

            if EXIT_CODE_AFTER_PROMPT != 0:
                sys.stderr.write(f"simulated crash code={EXIT_CODE_AFTER_PROMPT}\n")
                sys.stderr.flush()
                sys.exit(EXIT_CODE_AFTER_PROMPT)

            if PERM_ON_PROMPT:
                next_srv_id += 1
                pid = next_srv_id
                if MODE == "v2":
                    send({
                        "jsonrpc": "2.0",
                        "id": pid,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": sid,
                            "title": f"Approve action for {txt}?",
                            "options": [
                                {"optionId": "allow_once", "name": "Allow Once", "kind": "allow_once"},
                                {"optionId": "reject_once", "name": "Reject Once", "kind": "reject_once"},
                            ],
                        },
                    })
                else:
                    send({
                        "jsonrpc": "2.0",
                        "id": pid,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": sid,
                            "toolCall": {"toolCallId": "tc-perm", "title": f"Approve action for {txt}?", "kind": "execute", "status": "pending"},
                            "options": [
                                {"optionId": "allow_once", "name": "Allow Once", "kind": "allow_once"},
                                {"optionId": "reject_once", "name": "Reject Once", "kind": "reject_once"},
                            ],
                        },
                    })
                while pid not in pending_replies:
                    sub = read_msg()
                    if sub is None:
                        break
                    log_entry(sub)
                    if "id" in sub and "method" not in sub:
                        pending_replies[sub["id"]] = sub
                reply = pending_replies.pop(pid, {})
                outcome = reply.get("result", {}).get("outcome", {})
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        **({"messageId": "m-perm"} if MODE == "v2" else {}),
                        "content": {"type": "text", "text": f"decision={json.dumps(outcome)};"},
                    },
                })

            if CALL_BROKER_ON_PROMPT:
                status, body = invoke_broker_chat(txt)
                notify("session/update", {
                    "sessionId": sid,
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        **({"messageId": "m-broker"} if MODE == "v2" else {}),
                        "content": {"type": "text", "text": f"broker_status={status};broker_body={body};"},
                    },
                })

            cancelled = False
            if PROMPT_DELAY_MS > 0:
                steps = max(1, PROMPT_DELAY_MS // 25)
                for _ in range(steps):
                    r, _, _ = select.select([sys.stdin], [], [], 0.025)
                    if r:
                        sub = read_msg()
                        if sub:
                            log_entry(sub)
                            if sub.get("method") == "session/cancel":
                                cancelled = True
                                if sub.get("id") is not None:
                                    respond(sub["id"], {})
                                break

            block_summary = [b.get("type") for b in blocks if isinstance(b, dict)]
            notify("session/update", {
                "sessionId": sid,
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    **({"messageId": "m-main"} if MODE == "v2" else {}),
                    "content": {"type": "text", "text": f"cwd={os.getcwd()};blocks={block_summary};echo={txt}"},
                },
            })
            if MODE == "v2":
                notify("session/update", {
                    "sessionId": sid,
                    "update": {"sessionUpdate": "state_update", "state": "idle", "stopReason": "cancelled" if cancelled else "end_turn"},
                })
                respond(req_id, {"messageId": "m-user-turn"})
            else:
                respond(req_id, {"stopReason": "cancelled" if cancelled else "end_turn"})
        elif method == "session/cancel":
            if req_id is not None:
                respond(req_id, {})
        else:
            if req_id is not None:
                respond(req_id, {})

if __name__ == "__main__":
    main()
"#;

pub struct TestDaemonHarness {
    pub root: PathBuf,
    pub socket_path: PathBuf,
    pub db_path: PathBuf,
    pub audit_log_path: PathBuf,
    pub worktrees_dir: PathBuf,
    pub attachments_dir: PathBuf,
    pub mock_agent_script: PathBuf,
    server_task: Option<JoinHandle<anyhow::Result<()>>>,
}

impl TestDaemonHarness {
    pub async fn start(prefix: &str) -> Self {
        unsafe {
            std::env::set_var("REMOTE_AGENTS_SKIP_ENV_PROBE", "1");
        }
        let root = make_temp_dir(prefix);
        let socket_path = root.join("daemon.sock");
        let db_path = root.join("state.db");
        let audit_log_path = root.join("audit.jsonl");
        let worktrees_dir = root.join("worktrees");
        let attachments_dir = root.join("attachments");
        let mock_agent_script = root.join("mock_agent.py");
        std::fs::write(&mock_agent_script, MOCK_ACP_DAEMON_AGENT_PY).expect("write mock_agent.py");

        let config = DaemonServerConfig {
            audit_log_path: Some(audit_log_path.clone()),
            worktrees_dir: Some(worktrees_dir.clone()),
            attachments_dir: Some(attachments_dir.clone()),
        };
        let sock_for_srv = socket_path.clone();
        let db_for_srv = db_path.clone();
        let task = tokio::spawn(async move {
            run_daemon_server_with_config(sock_for_srv, db_for_srv, config).await
        });

        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);
        loop {
            if socket_path.exists() {
                break;
            }
            tokio::select! {
                _ = &mut deadline => panic!("daemon socket {} never appeared", socket_path.display()),
                _ = tokio::time::sleep(Duration::from_millis(20)) => {}
            }
        }

        Self {
            root,
            socket_path,
            db_path,
            audit_log_path,
            worktrees_dir,
            attachments_dir,
            mock_agent_script,
            server_task: Some(task),
        }
    }

    pub async fn connect_client(&self) -> TestMuxClient {
        TestMuxClient::connect(&self.socket_path).await
    }

    pub async fn shutdown(mut self) {
        if let Some(task) = self.server_task.take() {
            let client = self.connect_client().await;
            let _ = client.request(DaemonRequest::Shutdown).await;
            let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
        }
    }
}

impl Drop for TestDaemonHarness {
    fn drop(&mut self) {
        if let Some(task) = self.server_task.take() {
            task.abort();
        }
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

pub type BrokerHandlerFn =
    Arc<dyn Fn(u32, StreamOpenMeta, Vec<u8>) -> Vec<u8> + Send + Sync + 'static>;

type PendingRpcMap = Arc<
    Mutex<BTreeMap<u64, tokio::sync::oneshot::Sender<Result<DaemonResponse, ra_proto::WireError>>>>,
>;
type BrokerFrameLog = Arc<Mutex<Vec<(u32, FrameType, Vec<u8>)>>>;

pub struct TestMuxClient {
    writer: Arc<AsyncMutex<tokio::net::unix::OwnedWriteHalf>>,
    next_req_id: AtomicU64,
    next_odd_channel: AtomicU32,
    pending: PendingRpcMap,
    events_rx: AsyncMutex<mpsc::UnboundedReceiver<SequencedEvent>>,
    broker_frames: BrokerFrameLog,
    reader_task: JoinHandle<()>,
}

impl TestMuxClient {
    pub async fn connect(socket_path: &Path) -> Self {
        Self::connect_with_broker_handler(socket_path, None).await
    }

    pub async fn connect_with_broker_handler(
        socket_path: &Path,
        handler: Option<BrokerHandlerFn>,
    ) -> Self {
        let stream = UnixStream::connect(socket_path)
            .await
            .expect("connect daemon unix socket");
        let (mut reader, mut writer) = stream.into_split();

        let hello = MuxFrame::encode(
            0,
            FrameType::Hello,
            &serde_json::json!({ "protocol_version": MUX_PROTOCOL_VERSION }),
        )
        .unwrap();
        write_frame(&mut writer, &hello).await.unwrap();

        let _server_hello = read_frame(&mut reader)
            .await
            .unwrap()
            .expect("server hello frame");

        let writer = Arc::new(AsyncMutex::new(writer));
        let writer_bg = Arc::clone(&writer);
        let pending: PendingRpcMap = Arc::new(Mutex::new(BTreeMap::new()));
        let pending_bg = Arc::clone(&pending);
        let (ev_tx, ev_rx) = mpsc::unbounded_channel();
        let broker_frames: BrokerFrameLog = Arc::new(Mutex::new(Vec::new()));
        let broker_frames_bg = Arc::clone(&broker_frames);

        let reader_task = tokio::spawn(async move {
            let mut active_broker_meta: BTreeMap<u32, StreamOpenMeta> = BTreeMap::new();
            let mut active_broker_bufs: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
            while let Ok(Some(frame)) = read_frame(&mut reader).await {
                match frame.frame_type {
                    FrameType::ControlResponse => {
                        if let Ok(reply) = frame.decode::<RpcReply>()
                            && let Some(tx) = pending_bg.lock().unwrap().remove(&reply.request_id)
                        {
                            let _ = tx.send(reply.response);
                        }
                    }
                    FrameType::SessionEvent => {
                        if let Ok(ev) = frame.decode::<SequencedEvent>() {
                            let _ = ev_tx.send(ev);
                        }
                    }
                    FrameType::Ping => {
                        if let Ok(pong) = MuxFrame::encode(0, FrameType::Pong, &frame.payload) {
                            let mut w = writer_bg.lock().await;
                            let _ = write_frame(&mut *w, &pong).await;
                        }
                    }
                    FrameType::StreamOpen => {
                        broker_frames_bg.lock().unwrap().push((
                            frame.channel_id,
                            frame.frame_type,
                            frame.payload.clone(),
                        ));
                        if let Ok(meta) = frame.decode::<StreamOpenMeta>() {
                            active_broker_meta.insert(frame.channel_id, meta);
                            active_broker_bufs.insert(frame.channel_id, Vec::new());
                        }
                    }
                    FrameType::StreamData => {
                        broker_frames_bg.lock().unwrap().push((
                            frame.channel_id,
                            frame.frame_type,
                            frame.payload.clone(),
                        ));
                        if let Some(buf) = active_broker_bufs.get_mut(&frame.channel_id) {
                            buf.extend_from_slice(&frame.payload);
                        }
                    }
                    FrameType::StreamClose => {
                        broker_frames_bg.lock().unwrap().push((
                            frame.channel_id,
                            frame.frame_type,
                            frame.payload.clone(),
                        ));
                        let meta = active_broker_meta.remove(&frame.channel_id);
                        let body = active_broker_bufs
                            .remove(&frame.channel_id)
                            .unwrap_or_default();
                        if let (Some(h), Some(m)) = (&handler, meta) {
                            let h_fn = Arc::clone(h);
                            let w_bg = Arc::clone(&writer_bg);
                            let ch = frame.channel_id;
                            tokio::spawn(async move {
                                let resp_bytes =
                                    tokio::task::spawn_blocking(move || h_fn(ch, m, body))
                                        .await
                                        .unwrap_or_default();
                                let open = MuxFrame::encode(
                                    ch,
                                    FrameType::StreamOpen,
                                    &StreamOpenMeta::BrokerHttpResponse {
                                        status: 200,
                                        headers: vec![(
                                            "content-type".into(),
                                            "application/json".into(),
                                        )],
                                    },
                                )
                                .unwrap();
                                let data =
                                    MuxFrame::raw(ch, FrameType::StreamData, resp_bytes).unwrap();
                                let close =
                                    MuxFrame::raw(ch, FrameType::StreamClose, vec![]).unwrap();
                                let mut w = w_bg.lock().await;
                                let _ = write_frame(&mut *w, &open).await;
                                let _ = write_frame(&mut *w, &data).await;
                                let _ = write_frame(&mut *w, &close).await;
                            });
                        }
                    }
                    _ => {}
                }
            }
        });

        Self {
            writer,
            next_req_id: AtomicU64::new(1),
            next_odd_channel: AtomicU32::new(1),
            pending,
            events_rx: AsyncMutex::new(ev_rx),
            broker_frames,
            reader_task,
        }
    }

    pub async fn send_raw_frame(&self, frame: MuxFrame) {
        let mut w = self.writer.lock().await;
        write_frame(&mut *w, &frame).await.expect("write raw frame");
    }

    pub async fn request(
        &self,
        request: DaemonRequest,
    ) -> Result<DaemonResponse, ra_proto::WireError> {
        let request_id = self.next_req_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = tokio::sync::oneshot::channel();
        self.pending.lock().unwrap().insert(request_id, tx);
        let env = RpcEnvelope {
            request_id,
            request,
        };
        let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
        {
            let mut w = self.writer.lock().await;
            write_frame(&mut *w, &frame)
                .await
                .expect("write control request");
        }
        tokio::time::timeout(Duration::from_secs(15), rx)
            .await
            .expect("rpc timeout")
            .expect("rpc channel closed")
    }

    pub async fn upload_attachment(
        &self,
        session_id: Uuid,
        filename: &str,
        mime_type: &str,
        bytes: &[u8],
        chunk_size: usize,
    ) -> Result<ra_proto::DaemonResponse, ra_proto::WireError> {
        let ch = self.next_odd_channel.fetch_add(2, Ordering::Relaxed);
        let attachment_id = Uuid::new_v4();
        let meta = StreamOpenMeta::AttachmentUpload {
            session_id,
            attachment_id,
            filename: filename.into(),
            mime_type: mime_type.into(),
            size_bytes: bytes.len() as u64,
        };
        let open = MuxFrame::encode(ch, FrameType::StreamOpen, &meta).unwrap();
        {
            let mut w = self.writer.lock().await;
            write_frame(&mut *w, &open).await.unwrap();
            for chunk in bytes.chunks(chunk_size.max(1)) {
                let df = MuxFrame::raw(ch, FrameType::StreamData, chunk.to_vec()).unwrap();
                write_frame(&mut *w, &df).await.unwrap();
            }
            let close = MuxFrame::raw(ch, FrameType::StreamClose, vec![]).unwrap();
            write_frame(&mut *w, &close).await.unwrap();
        }

        self.request(DaemonRequest::AttachmentCommit {
            session_id,
            attachment_id,
        })
        .await
    }

    pub async fn next_event(&self, timeout_ms: u64) -> Option<SequencedEvent> {
        let mut rx = self.events_rx.lock().await;
        tokio::time::timeout(Duration::from_millis(timeout_ms), rx.recv())
            .await
            .ok()
            .flatten()
    }

    pub async fn collect_events_until<F>(
        &self,
        timeout_secs: u64,
        mut pred: F,
    ) -> Vec<SequencedEvent>
    where
        F: FnMut(&[SequencedEvent], &SequencedEvent) -> bool,
    {
        let mut out = Vec::new();
        let deadline = tokio::time::sleep(Duration::from_secs(timeout_secs));
        tokio::pin!(deadline);
        let mut rx = self.events_rx.lock().await;
        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out collecting events; collected={out:?}"),
                maybe = rx.recv() => {
                    let Some(ev) = maybe else { break; };
                    let stop = pred(&out, &ev);
                    out.push(ev);
                    if stop { break; }
                }
            }
        }
        out
    }

    pub fn recorded_broker_frames(&self) -> Vec<(u32, FrameType, Vec<u8>)> {
        self.broker_frames.lock().unwrap().clone()
    }
}

impl Drop for TestMuxClient {
    fn drop(&mut self) {
        self.reader_task.abort();
    }
}
