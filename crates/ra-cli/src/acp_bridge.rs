use crate::orchestrator::connect_host_daemon;
use base64::Engine;
use ra_config::{AppConfig, resolve_agent};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRef, AuthMode, DaemonRequest, DaemonResponse,
    NormalizedSessionEvent, PermissionDecision, PermissionMode, PermissionOptionKindLite,
    SshBackendKind, ToolCallKindLite, ToolCallStatusLite,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicI64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{Mutex, mpsc, oneshot};
use uuid::Uuid;

/// Configuration for running `remote-agents acp` as a local stdio ACP v1 JSON-RPC 2.0 server
/// (consumable directly by Zed, JetBrains, Neovim, or any standard ACP client).
pub struct AcpBridgeParams {
    pub host_alias: String,
    pub agent_name: String,
    pub workspace: Option<String>,
    pub permission_mode: PermissionMode,
    pub protocol_preference: AcpProtocolPreference,
    pub auth_mode: AuthMode,
    pub native_codex: bool,
    pub batch: bool,
    pub ssh_backend: SshBackendKind,
}

/// Run a standard local stdio ACP v1 server backed by a remote `remote-agentsd` session over SSH `Mux v3`.
///
/// Stdout is strictly reserved for newline-delimited JSON-RPC 2.0 messages; all logs go to stderr.
pub async fn run_acp_stdio_bridge(cfg: &AppConfig, params: AcpBridgeParams) -> anyhow::Result<()> {
    let agent = resolve_agent(&params.agent_name, &cfg.agents)
        .ok_or_else(|| anyhow::anyhow!("unknown agent `{}`", params.agent_name))?;
    let (client, _bridge) =
        connect_host_daemon(cfg, &params.host_alias, params.batch, params.ssh_backend).await?;
    let client = Arc::new(client);

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<Value>();
    let writer_task = tokio::spawn(async move {
        let mut stdout = tokio::io::stdout();
        while let Some(msg) = out_rx.recv().await {
            if let Ok(mut line) = serde_json::to_string(&msg) {
                line.push('\n');
                if stdout.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                let _ = stdout.flush().await;
            }
        }
    });

    let pending_prompts: Arc<Mutex<HashMap<Uuid, oneshot::Sender<String>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pending_client_reqs: Arc<Mutex<HashMap<i64, oneshot::Sender<Value>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let next_server_req_id = Arc::new(AtomicI64::new(10_000));

    // Background daemon event pump translating `NormalizedSessionEvent` -> ACP v1 JSON-RPC notifications & requests.
    let ev_client = Arc::clone(&client);
    let ev_out = out_tx.clone();
    let ev_prompts = Arc::clone(&pending_prompts);
    let ev_client_reqs = Arc::clone(&pending_client_reqs);
    let ev_next_id = Arc::clone(&next_server_req_id);
    let event_pump = tokio::spawn(async move {
        while let Some(seq_ev) = ev_client.next_event().await {
            let sid = seq_ev.session_id;
            match seq_ev.event {
                NormalizedSessionEvent::TurnCompleted { stop_reason } => {
                    if let Some(tx) = ev_prompts.lock().await.remove(&sid) {
                        let _ = tx.send(map_stop_reason_to_acp(&stop_reason).to_string());
                    }
                }
                NormalizedSessionEvent::PermissionRequested {
                    approval_id,
                    tool_call_id,
                    title,
                    kind,
                    options,
                    ..
                } => {
                    let rpc_id = ev_next_id.fetch_add(1, Ordering::Relaxed);
                    let (resp_tx, resp_rx) = oneshot::channel::<Value>();
                    ev_client_reqs.lock().await.insert(rpc_id, resp_tx);
                    let req = json!({
                        "jsonrpc": "2.0",
                        "id": rpc_id,
                        "method": "session/request_permission",
                        "params": {
                            "sessionId": sid.to_string(),
                            "toolCall": {
                                "toolCallId": tool_call_id,
                                "title": title,
                                "kind": tool_kind_to_acp(&kind),
                                "status": "pending"
                            },
                            "options": options.iter().map(|o| json!({
                                "optionId": o.option_id,
                                "name": o.name,
                                "kind": permission_kind_to_acp(&o.kind),
                            })).collect::<Vec<_>>()
                        }
                    });
                    let _ = ev_out.send(req);

                    let c = Arc::clone(&ev_client);
                    tokio::spawn(async move {
                        let decision = match resp_rx.await {
                            Ok(reply) => parse_permission_outcome(&reply),
                            Err(_) => PermissionDecision::Cancelled,
                        };
                        let _ = c
                            .request(DaemonRequest::SessionRespondPermission {
                                session_id: sid,
                                approval_id,
                                decision,
                            })
                            .await;
                    });
                }
                NormalizedSessionEvent::AgentExited { stderr_tail, .. } => {
                    let _ = ev_out.send(json!({
                        "jsonrpc": "2.0",
                        "method": "session/update",
                        "params": {
                            "sessionId": sid.to_string(),
                            "update": {
                                "sessionUpdate": "agent_message_chunk",
                                "content": {
                                    "type": "text",
                                    "text": format!("\n[remote agent exited: {stderr_tail}]\n")
                                }
                            }
                        }
                    }));
                    if let Some(tx) = ev_prompts.lock().await.remove(&sid) {
                        let _ = tx.send("refusal".to_string());
                    }
                }
                other => {
                    if let Some(update) = normalized_event_to_acp_update(sid, &other) {
                        let _ = ev_out.send(update);
                    }
                }
            }
        }
    });

    let mut stdin = BufReader::new(tokio::io::stdin()).lines();
    let default_host_ws = cfg
        .hosts
        .get(&params.host_alias)
        .and_then(|h| h.default_workspace.clone());

    while let Ok(Some(line)) = stdin.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };

        // Handle responses to our server->client requests (e.g. `session/request_permission`).
        if msg.get("method").is_none() {
            if let Some(id) = msg.get("id").and_then(Value::as_i64)
                && let Some(tx) = pending_client_reqs.lock().await.remove(&id)
            {
                let _ = tx.send(msg);
            }
            continue;
        }

        let method = msg
            .get("method")
            .and_then(Value::as_str)
            .unwrap_or_default();
        let req_id = msg.get("id").cloned();
        let req_params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        match method {
            "initialize" => {
                if let Some(id) = req_id {
                    let _ = out_tx.send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": 1,
                            "agentCapabilities": {
                                "loadSession": true,
                                "promptCapabilities": {
                                    "image": true,
                                    "embeddedContext": true
                                }
                            },
                            "agentInfo": {
                                "name": "remote-agents-acp",
                                "title": format!("remote-agents ({}@{})", agent.id, params.host_alias),
                                "version": env!("CARGO_PKG_VERSION")
                            },
                            "authMethods": []
                        }
                    }));
                }
            }
            "session/new" => {
                let cwd = params
                    .workspace
                    .clone()
                    .or_else(|| {
                        req_params
                            .get("cwd")
                            .and_then(Value::as_str)
                            .filter(|s| !s.is_empty())
                            .map(str::to_string)
                    })
                    .or_else(|| default_host_ws.clone())
                    .unwrap_or_else(|| ".".to_string());

                let create_res = client
                    .request(DaemonRequest::SessionCreate {
                        agent_id: agent.id.clone(),
                        command: agent.command.clone(),
                        args: agent.args.clone(),
                        cwd,
                        additional_directories: Vec::new(),
                        permission_mode: params.permission_mode,
                        extra_env: Vec::new(),
                        protocol_preference: params.protocol_preference,
                        requested_session_id: None,
                        auth_mode: params.auth_mode,
                        native_codex: params.native_codex,
                    })
                    .await;

                match create_res {
                    Ok(DaemonResponse::SessionCreated(summary)) => {
                        let sid = summary.ra_session_id;
                        if let Err(err) = client
                            .request(DaemonRequest::SessionAttach {
                                session_id: sid,
                                after_seq: 0,
                                mode: AttachMode::Controller,
                            })
                            .await
                        {
                            send_rpc_err(&out_tx, req_id, -32603, &err.to_string());
                            continue;
                        }
                        if let Some(id) = req_id {
                            let _ = out_tx.send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {
                                    "sessionId": sid.to_string()
                                }
                            }));
                        }
                    }
                    Ok(_) => send_rpc_err(
                        &out_tx,
                        req_id,
                        -32603,
                        "unexpected daemon response to SessionCreate",
                    ),
                    Err(err) => send_rpc_err(&out_tx, req_id, -32603, &err.to_string()),
                }
            }
            "session/load" => {
                let Some(sid_str) = req_params.get("sessionId").and_then(Value::as_str) else {
                    send_rpc_err(&out_tx, req_id, -32602, "missing sessionId");
                    continue;
                };
                let Ok(sid) = Uuid::parse_str(sid_str) else {
                    send_rpc_err(&out_tx, req_id, -32602, "invalid sessionId UUID");
                    continue;
                };
                match client
                    .request(DaemonRequest::SessionAttach {
                        session_id: sid,
                        after_seq: 0,
                        mode: AttachMode::Takeover,
                    })
                    .await
                {
                    Ok(DaemonResponse::SessionAttached { events, .. }) => {
                        for ev in events {
                            if let Some(update) = normalized_event_to_acp_update(sid, &ev.event) {
                                let _ = out_tx.send(update);
                            }
                        }
                        if let Some(id) = req_id {
                            let _ = out_tx.send(json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "result": {}
                            }));
                        }
                    }
                    Ok(_) => send_rpc_err(
                        &out_tx,
                        req_id,
                        -32603,
                        "unexpected daemon response to SessionAttach",
                    ),
                    Err(err) => send_rpc_err(&out_tx, req_id, -32603, &err.to_string()),
                }
            }
            "session/prompt" => {
                let Some(sid_str) = req_params.get("sessionId").and_then(Value::as_str) else {
                    send_rpc_err(&out_tx, req_id, -32602, "missing sessionId");
                    continue;
                };
                let Ok(sid) = Uuid::parse_str(sid_str) else {
                    send_rpc_err(&out_tx, req_id, -32602, "invalid sessionId UUID");
                    continue;
                };

                let (text, raw_images) = extract_prompt_blocks(&req_params);
                let client_clone = Arc::clone(&client);
                let prompts_clone = Arc::clone(&pending_prompts);
                let out_clone = out_tx.clone();

                // Spawn prompt dispatch so stdin stays responsive to `session/cancel` and
                // `session/request_permission` replies while the turn is running!
                tokio::spawn(async move {
                    let mut staged: Vec<AttachmentRef> = Vec::new();
                    for (idx, (mime, b64)) in raw_images.into_iter().enumerate() {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&b64) {
                            let ext = if mime.contains("jpeg") || mime.contains("jpg") {
                                "jpg"
                            } else {
                                "png"
                            };
                            let name = format!("ide-image-{}.{ext}", idx + 1);
                            if let Ok(att) = client_clone
                                .stage_attachment_bytes(sid, name, mime, &bytes)
                                .await
                            {
                                staged.push(att);
                            }
                        }
                    }

                    let (done_tx, done_rx) = oneshot::channel::<String>();
                    prompts_clone.lock().await.insert(sid, done_tx);

                    let send_res = if staged.is_empty() {
                        client_clone
                            .request(DaemonRequest::SessionSendPrompt {
                                session_id: sid,
                                text,
                            })
                            .await
                    } else {
                        client_clone
                            .request(DaemonRequest::SessionSendPromptWithAttachments {
                                session_id: sid,
                                text,
                                attachments: staged,
                            })
                            .await
                    };

                    if let Err(err) = send_res {
                        prompts_clone.lock().await.remove(&sid);
                        send_rpc_err(&out_clone, req_id, -32603, &err.to_string());
                        return;
                    }

                    let stop_reason = done_rx.await.unwrap_or_else(|_| "cancelled".to_string());
                    if let Some(id) = req_id {
                        let _ = out_clone.send(json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "result": { "stopReason": stop_reason }
                        }));
                    }
                });
            }
            "session/cancel" => {
                if let Some(sid_str) = req_params.get("sessionId").and_then(Value::as_str)
                    && let Ok(sid) = Uuid::parse_str(sid_str)
                {
                    let _ = client
                        .request(DaemonRequest::SessionCancel { session_id: sid })
                        .await;
                }
                if let Some(id) = req_id {
                    let _ = out_tx.send(json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {}
                    }));
                }
            }
            "session/set_mode" => {
                if let (Some(sid_str), Some(mode_id)) = (
                    req_params.get("sessionId").and_then(Value::as_str),
                    req_params.get("modeId").and_then(Value::as_str),
                ) && let Ok(sid) = Uuid::parse_str(sid_str)
                {
                    let _ = client
                        .request(DaemonRequest::SessionSetMode {
                            session_id: sid,
                            mode_id: mode_id.to_string(),
                        })
                        .await;
                }
                if let Some(id) = req_id {
                    let _ = out_tx.send(json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                }
            }
            "session/set_config_option" => {
                if let (Some(sid_str), Some(config_id), Some(value)) = (
                    req_params.get("sessionId").and_then(Value::as_str),
                    req_params.get("configId").and_then(Value::as_str),
                    req_params.get("value").and_then(Value::as_str),
                ) && let Ok(sid) = Uuid::parse_str(sid_str)
                {
                    let _ = client
                        .request(DaemonRequest::SessionSetConfigOption {
                            session_id: sid,
                            config_id: config_id.to_string(),
                            value: value.to_string(),
                        })
                        .await;
                }
                if let Some(id) = req_id {
                    let _ = out_tx.send(json!({ "jsonrpc": "2.0", "id": id, "result": {} }));
                }
            }
            other => {
                if req_id.is_some() {
                    send_rpc_err(
                        &out_tx,
                        req_id,
                        -32601,
                        &format!("method not found: {other}"),
                    );
                }
            }
        }
    }

    event_pump.abort();
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

fn send_rpc_err(out_tx: &mpsc::UnboundedSender<Value>, id: Option<Value>, code: i32, msg: &str) {
    if let Some(id) = id {
        let _ = out_tx.send(json!({
            "jsonrpc": "2.0",
            "id": id,
            "error": { "code": code, "message": msg }
        }));
    }
}

fn extract_prompt_blocks(params: &Value) -> (String, Vec<(String, String)>) {
    let mut text_parts = Vec::new();
    let mut images = Vec::new();
    if let Some(blocks) = params.get("prompt").and_then(Value::as_array) {
        for block in blocks {
            match block.get("type").and_then(Value::as_str) {
                Some("text") => {
                    if let Some(t) = block.get("text").and_then(Value::as_str) {
                        text_parts.push(t.to_string());
                    }
                }
                Some("image") => {
                    if let Some(data) = block.get("data").and_then(Value::as_str) {
                        let mime = block
                            .get("mimeType")
                            .and_then(Value::as_str)
                            .unwrap_or("image/png")
                            .to_string();
                        images.push((mime, data.to_string()));
                    }
                }
                Some("resource") => {
                    if let Some(res) = block.get("resource")
                        && let Some(t) = res.get("text").and_then(Value::as_str)
                    {
                        let uri = res.get("uri").and_then(Value::as_str).unwrap_or("resource");
                        text_parts.push(format!("--- {uri} ---\n{t}"));
                    }
                }
                _ => {}
            }
        }
    }
    (text_parts.join("\n"), images)
}

#[must_use]
pub fn map_stop_reason_to_acp(stop_reason: &str) -> &'static str {
    let lower = stop_reason.to_ascii_lowercase();
    if lower.contains("cancel") || lower.contains("interrupt") {
        "cancelled"
    } else if lower.contains("token") {
        "max_tokens"
    } else if lower.contains("turn") && lower.contains("max") {
        "max_turn_requests"
    } else if lower.contains("refus") {
        "refusal"
    } else {
        "end_turn"
    }
}

#[must_use]
pub fn normalized_event_to_acp_update(
    session_id: Uuid,
    event: &NormalizedSessionEvent,
) -> Option<Value> {
    let sid = session_id.to_string();
    let update = match event {
        NormalizedSessionEvent::MessageChunk { text } => json!({
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": text }
        }),
        NormalizedSessionEvent::ThoughtChunk { text } => json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": text }
        }),
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id,
            title,
            kind,
            status,
            ..
        } => {
            let mut obj = serde_json::Map::new();
            obj.insert("sessionUpdate".into(), json!("tool_call_update"));
            obj.insert("toolCallId".into(), json!(tool_call_id));
            if let Some(t) = title {
                obj.insert("title".into(), json!(t));
            }
            if let Some(k) = kind {
                obj.insert("kind".into(), json!(tool_kind_to_acp(k)));
            }
            if let Some(s) = status {
                obj.insert("status".into(), json!(tool_status_to_acp(s)));
            }
            Value::Object(obj)
        }
        NormalizedSessionEvent::PlanUpdate { entries } => json!({
            "sessionUpdate": "plan",
            "entries": entries.iter().map(|e| json!({
                "content": e,
                "priority": "medium",
                "status": "pending"
            })).collect::<Vec<_>>()
        }),
        _ => return None,
    };

    Some(json!({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": sid,
            "update": update
        }
    }))
}

#[must_use]
pub fn parse_permission_outcome(reply: &Value) -> PermissionDecision {
    let outcome = reply
        .get("result")
        .and_then(|r| r.get("outcome"))
        .unwrap_or(&Value::Null);
    if outcome.get("outcome").and_then(Value::as_str) == Some("selected")
        && let Some(opt_id) = outcome.get("optionId").and_then(Value::as_str)
    {
        return PermissionDecision::Selected(opt_id.to_string());
    }
    PermissionDecision::Cancelled
}

fn tool_kind_to_acp(kind: &ToolCallKindLite) -> &'static str {
    match kind {
        ToolCallKindLite::Read => "read",
        ToolCallKindLite::Edit => "edit",
        ToolCallKindLite::Delete => "delete",
        ToolCallKindLite::Move => "move",
        ToolCallKindLite::Search => "search",
        ToolCallKindLite::Execute => "execute",
        ToolCallKindLite::Think => "think",
        ToolCallKindLite::Fetch => "fetch",
        ToolCallKindLite::Other => "other",
    }
}

fn tool_status_to_acp(status: &ToolCallStatusLite) -> &'static str {
    match status {
        ToolCallStatusLite::Pending => "pending",
        ToolCallStatusLite::InProgress => "in_progress",
        ToolCallStatusLite::Completed => "completed",
        ToolCallStatusLite::Failed => "failed",
        ToolCallStatusLite::Cancelled => "failed",
    }
}

fn permission_kind_to_acp(kind: &PermissionOptionKindLite) -> &'static str {
    match kind {
        PermissionOptionKindLite::AllowOnce => "allow_once",
        PermissionOptionKindLite::AllowAlways => "allow_always",
        PermissionOptionKindLite::RejectOnce => "reject_once",
        PermissionOptionKindLite::RejectAlways => "reject_always",
        PermissionOptionKindLite::Unknown => "allow_once",
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_stop_reasons_and_permission_outcomes_conformantly() {
        assert_eq!(map_stop_reason_to_acp("EndTurn"), "end_turn");
        assert_eq!(map_stop_reason_to_acp("Cancelled"), "cancelled");
        assert_eq!(map_stop_reason_to_acp("MaxTokens"), "max_tokens");
        assert_eq!(map_stop_reason_to_acp("Refusal"), "refusal");

        let selected = json!({
            "jsonrpc": "2.0",
            "id": 10001,
            "result": { "outcome": { "outcome": "selected", "optionId": "allow_once" } }
        });
        assert_eq!(
            parse_permission_outcome(&selected),
            PermissionDecision::Selected("allow_once".into())
        );

        let cancelled = json!({
            "jsonrpc": "2.0",
            "id": 10002,
            "result": { "outcome": { "outcome": "cancelled" } }
        });
        assert_eq!(
            parse_permission_outcome(&cancelled),
            PermissionDecision::Cancelled
        );
    }

    #[test]
    fn translates_normalized_events_into_acp_v1_session_updates() {
        let sid = Uuid::now_v7();
        let chunk = normalized_event_to_acp_update(
            sid,
            &NormalizedSessionEvent::MessageChunk {
                text: "hello zed".into(),
            },
        )
        .unwrap();
        assert_eq!(chunk["method"], "session/update");
        assert_eq!(chunk["params"]["sessionId"], sid.to_string());
        assert_eq!(
            chunk["params"]["update"]["sessionUpdate"],
            "agent_message_chunk"
        );
        assert_eq!(chunk["params"]["update"]["content"]["text"], "hello zed");

        let tc = normalized_event_to_acp_update(
            sid,
            &NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id: "tc-1".into(),
                title: Some("Edit main.rs".into()),
                kind: Some(ToolCallKindLite::Edit),
                status: Some(ToolCallStatusLite::Completed),
                detail: None,
                locations: vec![],
            },
        )
        .unwrap();
        assert_eq!(tc["params"]["update"]["toolCallId"], "tc-1");
        assert_eq!(tc["params"]["update"]["kind"], "edit");
        assert_eq!(tc["params"]["update"]["status"], "completed");
    }
}
