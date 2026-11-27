use ra_daemon::server::run_daemon_server;
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuthMode, DaemonRequest, DaemonResponse, FrameType,
    MUX_PROTOCOL_VERSION, MuxFrame, NormalizedSessionEvent, PermissionDecision, PermissionMode,
    RpcEnvelope, RpcReply, SequencedEvent, SessionStatus, read_frame, write_frame,
};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tempfile::TempDir;
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::time::{Duration, timeout};

const MOCK_ACP_V1_PY: &str = r#"
import json
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

pending_prompt_id = None

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": 1,
                "agentCapabilities": {
                    "loadSession": True,
                    "promptCapabilities": {"image": False, "embeddedContext": False}
                },
                "agentInfo": {"name": "mock-acp", "version": "0.1.0"},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"sessionId": "mock-sess-1"}
        })
    elif method == "session/load":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
    elif method == "session/prompt":
        pending_prompt_id = msg_id
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": "Working...\n"}
                }
            }
        })
        send({
            "jsonrpc": "2.0",
            "id": 9001,
            "method": "session/request_permission",
            "params": {
                "sessionId": "mock-sess-1",
                "toolCall": {
                    "toolCallId": "tc-1",
                    "title": "Run pwd",
                    "kind": "execute",
                    "status": "pending",
                    "locations": [{"path": "Cargo.toml"}]
                },
                "options": [
                    {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                    {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
                ]
            }
        })
    elif msg_id == 9001 and "result" in msg:
        outcome = msg["result"].get("outcome", {})
        option_id = outcome.get("optionId", "cancelled")
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "mock-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "content": {"type": "text", "text": f"Approved:{option_id}\n"}
                }
            }
        })
        send({
            "jsonrpc": "2.0",
            "id": pending_prompt_id,
            "result": {"stopReason": "end_turn"}
        })
        pending_prompt_id = None
"#;

const MOCK_ACP_V2_PY: &str = r#"
import json
import sys

def send(obj):
    sys.stdout.write(json.dumps(obj) + "\n")
    sys.stdout.flush()

msg_counter = 0

for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    method = msg.get("method")
    msg_id = msg.get("id")

    if method == "initialize":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {
                "protocolVersion": 2,
                "info": {"name": "mock-acp-v2", "version": "0.2.0"},
                "capabilities": {"session": {}},
                "authMethods": []
            }
        })
    elif method == "session/new":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {"sessionId": "v2-sess-1"}
        })
    elif method == "session/resume":
        send({
            "jsonrpc": "2.0",
            "id": msg_id,
            "result": {}
        })
    elif method == "session/close":
        send({"jsonrpc": "2.0", "id": msg_id, "result": {}})
    elif method == "session/prompt":
        msg_counter += 1
        mid = f"msg-{msg_counter}"
        prompt_text = msg["params"]["prompt"][0].get("text", "")
        send({"jsonrpc": "2.0", "id": msg_id, "result": {"messageId": mid}})
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "v2-sess-1",
                "update": {"sessionUpdate": "state_update", "state": "running"}
            }
        })
        if prompt_text == "second":
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "v2-sess-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": mid,
                        "content": {"type": "text", "text": "Resumed v2 reply\n"}
                    }
                }
            })
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "v2-sess-1",
                    "update": {"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}
                }
            })
        else:
            send({
                "jsonrpc": "2.0",
                "method": "session/update",
                "params": {
                    "sessionId": "v2-sess-1",
                    "update": {
                        "sessionUpdate": "agent_message_chunk",
                        "messageId": mid,
                        "content": {"type": "text", "text": "v2 working...\n"}
                    }
                }
            })
            send({
                "jsonrpc": "2.0",
                "id": 9101,
                "method": "session/request_permission",
                "params": {
                    "sessionId": "v2-sess-1",
                    "title": "Run v2 check",
                    "subject": {
                        "type": "tool_call",
                        "toolCall": {
                            "toolCallId": "v2-tc-1",
                            "kind": "execute",
                            "status": "pending"
                        }
                    },
                    "options": [
                        {"optionId": "allow_once", "name": "Allow once", "kind": "allow_once"},
                        {"optionId": "reject_once", "name": "Reject", "kind": "reject_once"}
                    ]
                }
            })
    elif msg_id == 9101 and "result" in msg:
        outcome = msg["result"].get("outcome", {})
        option_id = outcome.get("optionId", "cancelled")
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "v2-sess-1",
                "update": {
                    "sessionUpdate": "agent_message_chunk",
                    "messageId": "msg-perm",
                    "content": {"type": "text", "text": f"v2 approved:{option_id}\n"}
                }
            }
        })
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": "v2-sess-1",
                "update": {"sessionUpdate": "state_update", "state": "idle", "stopReason": "end_turn"}
            }
        })
"#;

type PendingRpcMap =
    Arc<Mutex<HashMap<u64, oneshot::Sender<Result<DaemonResponse, ra_proto::WireError>>>>>;

struct TestBridgeClient {
    out_tx: mpsc::UnboundedSender<MuxFrame>,
    pending: PendingRpcMap,
    events_rx: mpsc::UnboundedReceiver<SequencedEvent>,
    next_id: AtomicU64,
    child: Child,
    tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl TestBridgeClient {
    async fn connect(socket: &Path) -> Self {
        let bin = env!("CARGO_BIN_EXE_remote-agentsd");
        let mut child = Command::new(bin)
            .arg("--socket")
            .arg(socket)
            .arg("stdio-bridge")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn stdio-bridge");

        let stdin = child.stdin.take().expect("bridge stdin");
        let stdout = child.stdout.take().expect("bridge stdout");

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MuxFrame>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<SequencedEvent>();
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));

        let write_task = tokio::spawn(async move {
            let mut w = stdin;
            while let Some(frame) = out_rx.recv().await {
                if write_frame(&mut w, &frame).await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        let read_task = tokio::spawn(async move {
            let mut r = stdout;
            while let Ok(Some(frame)) = read_frame(&mut r).await {
                match frame.frame_type {
                    FrameType::ControlResponse => {
                        if let Ok(reply) = frame.decode::<RpcReply>()
                            && let Some(tx) = pending_reader.lock().await.remove(&reply.request_id)
                        {
                            let _ = tx.send(reply.response);
                        }
                    }
                    FrameType::SessionEvent => {
                        if let Ok(ev) = frame.decode::<SequencedEvent>() {
                            let _ = events_tx.send(ev);
                        }
                    }
                    _ => {}
                }
            }
        });

        let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION).expect("hello");
        out_tx.send(hello).expect("send hello");

        Self {
            out_tx,
            pending,
            events_rx,
            next_id: AtomicU64::new(1),
            child,
            tasks: vec![write_task, read_task],
        }
    }

    async fn request(&self, req: DaemonRequest) -> DaemonResponse {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(id, tx);
        let env = RpcEnvelope {
            request_id: id,
            request: req,
        };
        let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env).expect("encode rpc");
        self.out_tx.send(frame).expect("enqueue frame");
        timeout(Duration::from_secs(10), rx)
            .await
            .expect("rpc timeout")
            .expect("rpc oneshot dropped")
            .expect("daemon returned WireError")
    }

    async fn next_event(&mut self) -> SequencedEvent {
        timeout(Duration::from_secs(10), self.events_rx.recv())
            .await
            .expect("event timeout")
            .expect("event stream closed")
    }

    async fn close(mut self) {
        drop(self.out_tx);
        for task in self.tasks {
            let _ = task.await;
        }
        let status = timeout(Duration::from_secs(5), self.child.wait())
            .await
            .expect("bridge exit timeout")
            .expect("bridge wait");
        assert!(status.success(), "stdio-bridge exited with {status}");
    }
}

async fn wait_for_socket(socket_path: &Path) {
    let wait_res = timeout(Duration::from_secs(15), async {
        while !socket_path.exists() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
    assert!(wait_res.is_ok(), "daemon socket was not created in time");
}

#[tokio::test]
async fn full_acp_session_lifecycle_permission_and_replay_via_stdio_bridge() {
    let dir = TempDir::new().expect("tempdir");
    let socket_path = dir.path().join("daemon.sock");
    let db_path = dir.path().join("state.db");
    let ws_dir = dir.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).expect("create workspace");
    std::fs::write(
        ws_dir.join(".remote-agents.toml"),
        "version = 1\npreferred_agent = \"codex\"\n",
    )
    .unwrap();

    let mock_script = dir.path().join("mock_acp_v1.py");
    std::fs::write(&mock_script, MOCK_ACP_V1_PY).expect("write mock_acp_v1.py");

    let daemon_sock = socket_path.clone();
    let daemon_db = db_path.clone();
    let daemon_handle =
        tokio::spawn(async move { run_daemon_server(daemon_sock, daemon_db).await });
    wait_for_socket(&socket_path).await;

    let mode = std::fs::metadata(&socket_path)
        .expect("socket metadata")
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(mode, 0o600, "daemon socket must have 0600 permissions");

    // Client 1 connects over `remote-agentsd stdio-bridge`.
    let mut client1 = TestBridgeClient::connect(&socket_path).await;

    match client1
        .request(DaemonRequest::WorkspaceInspect {
            path: ws_dir.display().to_string(),
        })
        .await
    {
        DaemonResponse::Workspace(ws) => {
            assert!(ws.exists && ws.is_dir);
            assert_eq!(ws.preferred_agent.as_deref(), Some("codex"));
        }
        other => panic!("unexpected WorkspaceInspect response: {other:?}"),
    }

    match client1
        .request(DaemonRequest::AgentPreflight {
            agent_id: "mock".to_string(),
            command: "python3".to_string(),
            args: vec![mock_script.display().to_string()],
            env_allowlist: vec![],
            protocol_preference: AcpProtocolPreference::Auto,
        })
        .await
    {
        DaemonResponse::AgentPreflight(pf) => {
            assert!(pf.command_found, "expected python3 in PATH: {pf:?}");
            let caps = pf.capabilities.expect("capabilities");
            assert_eq!(caps.protocol_version, 1);
            assert_eq!(caps.agent_name.as_deref(), Some("mock-acp"));
        }
        other => panic!("unexpected AgentPreflight response: {other:?}"),
    }

    match client1
        .request(DaemonRequest::AuthStatus {
            agent_id: "codex".to_string(),
            command: "python3".to_string(),
            args: vec![mock_script.display().to_string()],
            env_allowlist: vec!["OPENAI_API_KEY".into()],
        })
        .await
    {
        DaemonResponse::AuthStatus(st) => {
            assert_eq!(st.agent_id, "codex");
            assert!(st.login_command.is_some());
        }
        other => panic!("unexpected AuthStatus response: {other:?}"),
    }

    let summary = match client1
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock".to_string(),
            command: "python3".to_string(),
            args: vec![mock_script.display().to_string()],
            cwd: ws_dir.display().to_string(),
            additional_directories: vec![],
            permission_mode: PermissionMode::Ask,
            extra_env: vec![],
            protocol_preference: AcpProtocolPreference::Auto,
            requested_session_id: None,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
    {
        DaemonResponse::SessionCreated(s) => s,
        other => panic!("unexpected SessionCreate response: {other:?}"),
    };
    let sid = summary.ra_session_id;
    assert_eq!(summary.upstream_session_id.as_deref(), Some("mock-sess-1"));

    match client1
        .request(DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
    {
        DaemonResponse::SessionAttached { events, .. } => {
            assert_eq!(events.len(), 1);
            assert!(matches!(
                events[0].event,
                NormalizedSessionEvent::SessionCreated { .. }
            ));
        }
        other => panic!("unexpected SessionAttach response: {other:?}"),
    }

    match client1
        .request(DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: "Run check".to_string(),
        })
        .await
    {
        DaemonResponse::PromptAccepted(_) => {}
        other => panic!("unexpected SessionSendPrompt response: {other:?}"),
    }

    let mut approval_id = None;
    let mut saw_working_chunk = false;
    for _ in 0..8 {
        let ev = client1.next_event().await;
        match ev.event {
            NormalizedSessionEvent::MessageChunk { text } if text.contains("Working...") => {
                saw_working_chunk = true;
            }
            NormalizedSessionEvent::PermissionRequested {
                approval_id: id,
                title,
                options,
                ..
            } => {
                assert_eq!(title, "Run pwd");
                assert_eq!(options.len(), 2);
                approval_id = Some(id);
                break;
            }
            _ => {}
        }
    }
    assert!(saw_working_chunk, "expected streamed message chunk");
    let approval_id = approval_id.expect("expected PermissionRequested event");

    match client1
        .request(DaemonRequest::SessionRespondPermission {
            session_id: sid,
            approval_id,
            decision: PermissionDecision::Selected("allow_once".to_string()),
        })
        .await
    {
        DaemonResponse::Ack => {}
        other => panic!("unexpected SessionRespondPermission response: {other:?}"),
    }

    let mut saw_approved_chunk = false;
    let mut saw_turn_done = false;
    for _ in 0..8 {
        let ev = client1.next_event().await;
        match ev.event {
            NormalizedSessionEvent::MessageChunk { text }
                if text.contains("Approved:allow_once") =>
            {
                saw_approved_chunk = true;
            }
            NormalizedSessionEvent::TurnCompleted { .. } => {
                saw_turn_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_approved_chunk, "expected approved response chunk");
    assert!(saw_turn_done, "expected TurnCompleted");

    client1.close().await;

    let client2 = TestBridgeClient::connect(&socket_path).await;
    match client2
        .request(DaemonRequest::SessionList {
            include_closed: false,
        })
        .await
    {
        DaemonResponse::SessionList(list) => {
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].ra_session_id, sid);
            assert_eq!(list[0].status, SessionStatus::Idle);
        }
        other => panic!("unexpected SessionList response: {other:?}"),
    }

    match client2
        .request(DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 2,
            mode: AttachMode::Controller,
        })
        .await
    {
        DaemonResponse::SessionAttached { events, .. } => {
            assert!(events.len() >= 4);
            assert!(events.iter().all(|e| e.seq > 2));
            assert!(events.windows(2).all(|w| w[0].seq < w[1].seq));
        }
        other => panic!("unexpected reconnect SessionAttach response: {other:?}"),
    }

    match client2
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await
    {
        DaemonResponse::Ack => {}
        other => panic!("unexpected SessionStop response: {other:?}"),
    }

    match client2
        .request(DaemonRequest::SessionList {
            include_closed: false,
        })
        .await
    {
        DaemonResponse::SessionList(list) => assert!(list.is_empty()),
        other => panic!("unexpected SessionList response: {other:?}"),
    }

    match client2
        .request(DaemonRequest::SessionList {
            include_closed: true,
        })
        .await
    {
        DaemonResponse::SessionList(list) => {
            assert_eq!(list.len(), 1);
            assert_eq!(list[0].status, SessionStatus::Closed);
        }
        other => panic!("unexpected closed SessionList response: {other:?}"),
    }

    assert!(matches!(
        client2.request(DaemonRequest::Shutdown).await,
        DaemonResponse::ShutdownAck
    ));
    client2.close().await;

    let daemon_res = timeout(Duration::from_secs(5), daemon_handle)
        .await
        .expect("daemon shutdown timeout")
        .expect("daemon task join");
    assert!(
        daemon_res.is_ok(),
        "daemon exited with error: {daemon_res:?}"
    );
    assert!(!socket_path.exists());
}

#[tokio::test]
async fn acp_v2_auto_negotiation_permission_and_daemon_restart_resume() {
    let dir = TempDir::new().expect("tempdir");
    let socket_path = dir.path().join("daemon.sock");
    let db_path = dir.path().join("state.db");
    let ws_dir = dir.path().join("workspace");
    std::fs::create_dir_all(&ws_dir).expect("create workspace");

    let mock_script = dir.path().join("mock_acp_v2.py");
    std::fs::write(&mock_script, MOCK_ACP_V2_PY).expect("write mock_acp_v2.py");

    // Daemon generation 1: negotiate ACP v2 via Auto, run turn with permission request, then stop daemon.
    let daemon1 = tokio::spawn(run_daemon_server(socket_path.clone(), db_path.clone()));
    wait_for_socket(&socket_path).await;

    let mut client1 = TestBridgeClient::connect(&socket_path).await;
    match client1
        .request(DaemonRequest::AgentPreflight {
            agent_id: "mock-v2".into(),
            command: "python3".into(),
            args: vec![mock_script.display().to_string()],
            env_allowlist: vec![],
            protocol_preference: AcpProtocolPreference::Auto,
        })
        .await
    {
        DaemonResponse::AgentPreflight(pf) => {
            let caps = pf.capabilities.expect("v2 caps");
            assert_eq!(caps.protocol_version, 2);
            assert_eq!(caps.agent_name.as_deref(), Some("mock-acp-v2"));
            assert!(caps.resume_session);
        }
        other => panic!("unexpected v2 AgentPreflight: {other:?}"),
    }

    let summary = match client1
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-v2".into(),
            command: "python3".into(),
            args: vec![mock_script.display().to_string()],
            cwd: ws_dir.display().to_string(),
            additional_directories: vec![],
            permission_mode: PermissionMode::Ask,
            extra_env: vec![],
            protocol_preference: AcpProtocolPreference::Auto,
            requested_session_id: None,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
    {
        DaemonResponse::SessionCreated(s) => s,
        other => panic!("unexpected v2 SessionCreate: {other:?}"),
    };
    let sid = summary.ra_session_id;
    assert_eq!(summary.upstream_session_id.as_deref(), Some("v2-sess-1"));

    assert!(matches!(
        client1
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: 0,
                mode: AttachMode::Controller,
            })
            .await,
        DaemonResponse::SessionAttached { .. }
    ));

    assert!(matches!(
        client1
            .request(DaemonRequest::SessionSendPrompt {
                session_id: sid,
                text: "first".into(),
            })
            .await,
        DaemonResponse::PromptAccepted(_)
    ));

    let mut approval_id = None;
    for _ in 0..8 {
        let ev = client1.next_event().await;
        if let NormalizedSessionEvent::PermissionRequested {
            approval_id: id,
            title,
            ..
        } = ev.event
        {
            assert_eq!(title, "Run v2 check");
            approval_id = Some(id);
            break;
        }
    }
    let approval_id = approval_id.expect("expected v2 permission request");

    assert!(matches!(
        client1
            .request(DaemonRequest::SessionRespondPermission {
                session_id: sid,
                approval_id,
                decision: PermissionDecision::Selected("allow_once".into()),
            })
            .await,
        DaemonResponse::Ack
    ));

    let mut last_seq = 0;
    let mut saw_v2_approved = false;
    let mut saw_turn_done = false;
    for _ in 0..10 {
        let ev = client1.next_event().await;
        last_seq = ev.seq;
        match ev.event {
            NormalizedSessionEvent::MessageChunk { text }
                if text.contains("v2 approved:allow_once") =>
            {
                saw_v2_approved = true;
            }
            NormalizedSessionEvent::TurnCompleted { .. } => {
                saw_turn_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_v2_approved && saw_turn_done);

    assert!(matches!(
        client1.request(DaemonRequest::Shutdown).await,
        DaemonResponse::ShutdownAck
    ));
    client1.close().await;
    timeout(Duration::from_secs(5), daemon1)
        .await
        .expect("daemon1 shutdown")
        .expect("join")
        .expect("daemon1 ok");

    // Daemon generation 2: restart against existing SQLite DB, resume v2 session via `session/resume`, and run second prompt.
    let daemon2 = tokio::spawn(run_daemon_server(socket_path.clone(), db_path));
    wait_for_socket(&socket_path).await;

    let mut client2 = TestBridgeClient::connect(&socket_path).await;
    match client2
        .request(DaemonRequest::SessionResume {
            session_id: sid,
            command: "python3".into(),
            args: vec![mock_script.display().to_string()],
            additional_directories: vec![],
            permission_mode: PermissionMode::Ask,
            extra_env: vec![],
            protocol_preference: AcpProtocolPreference::V2,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
    {
        DaemonResponse::SessionCreated(resumed) => {
            assert_eq!(resumed.ra_session_id, sid);
            assert_eq!(resumed.status, SessionStatus::Idle);
        }
        other => panic!("unexpected SessionResume: {other:?}"),
    }

    assert!(matches!(
        client2
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: last_seq,
                mode: AttachMode::Controller,
            })
            .await,
        DaemonResponse::SessionAttached { .. }
    ));

    assert!(matches!(
        client2
            .request(DaemonRequest::SessionSendPrompt {
                session_id: sid,
                text: "second".into(),
            })
            .await,
        DaemonResponse::PromptAccepted(_)
    ));

    let mut saw_resumed_reply = false;
    let mut saw_second_done = false;
    for _ in 0..10 {
        let ev = client2.next_event().await;
        match ev.event {
            NormalizedSessionEvent::MessageChunk { text } if text.contains("Resumed v2 reply") => {
                saw_resumed_reply = true;
            }
            NormalizedSessionEvent::TurnCompleted { .. } => {
                saw_second_done = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_resumed_reply && saw_second_done);

    assert!(matches!(
        client2.request(DaemonRequest::Shutdown).await,
        DaemonResponse::ShutdownAck
    ));
    client2.close().await;
    timeout(Duration::from_secs(5), daemon2)
        .await
        .expect("daemon2 shutdown")
        .expect("join")
        .expect("daemon2 ok");
}
