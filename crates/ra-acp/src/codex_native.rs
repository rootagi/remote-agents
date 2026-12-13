use crate::client::{
    AcpAgentHandle, AcpError, AcpLaunchSpec, ControlCommand, PendingApprovalsMap, emit_exit_event,
    kill_process_group, spawn_agent_process, take_child_io,
};
use ra_proto::{
    AgentCapabilitiesSummary, NormalizedSessionEvent, PermissionDecision, PermissionMode,
    PermissionOptionKindLite, PermissionOptionSummary, SessionConfigChoice,
    SessionConfigOptionSummary, ToolCallKindLite, ToolCallStatusLite,
};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

type PendingRpcMap = Arc<Mutex<HashMap<u64, oneshot::Sender<Result<Value, String>>>>>;
type TurnReplySlot = Arc<Mutex<Option<oneshot::Sender<Result<String, String>>>>>;

/// Direct native `codex app-server --stdio` JSON-RPC 2.0 adapter (zero Node.js dependency).
pub async fn spawn_codex_native(
    mut spec: AcpLaunchSpec,
    event_tx: mpsc::UnboundedSender<NormalizedSessionEvent>,
) -> Result<AcpAgentHandle, AcpError> {
    if spec.args.is_empty() {
        spec.args = vec!["app-server".to_string(), "--stdio".to_string()];
    }

    let mut child = spawn_agent_process(&spec)?;
    let pgid = child.id().map(|pid| pid as i32);
    let (mut stdin, stdout, stderr_ring) = take_child_io(&mut child, &spec.command)?;

    let (cmd_tx, mut cmd_rx) = mpsc::unbounded_channel::<ControlCommand>();
    let (init_tx, init_rx) = oneshot::channel::<
        Result<
            (
                String,
                AgentCapabilitiesSummary,
                Vec<SessionConfigOptionSummary>,
            ),
            AcpError,
        >,
    >();
    let pending_approvals: PendingApprovalsMap = Arc::new(Mutex::new(HashMap::new()));
    let pending_rpc: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
    let active_turn_reply: TurnReplySlot = Arc::new(Mutex::new(None));
    let active_turn_id: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
    let next_rpc_id = Arc::new(AtomicU64::new(1));

    let (write_tx, mut write_rx) = mpsc::unbounded_channel::<String>();
    tokio::spawn(async move {
        while let Some(line) = write_rx.recv().await {
            if stdin.write_all(line.as_bytes()).await.is_err()
                || stdin.write_all(b"\n").await.is_err()
                || stdin.flush().await.is_err()
            {
                break;
            }
        }
    });

    let initialized = Arc::new(AtomicBool::new(false));
    let init_flag = Arc::clone(&initialized);
    let approvals_reader = Arc::clone(&pending_approvals);
    let rpc_reader = Arc::clone(&pending_rpc);
    let turn_reply_reader = Arc::clone(&active_turn_reply);
    let turn_id_reader = Arc::clone(&active_turn_id);
    let write_for_reader = write_tx.clone();
    let events_reader = event_tx.clone();
    let events_exit = event_tx;
    let perm_mode = spec.permission_mode;

    tokio::spawn(async move {
        let mut lines = BufReader::new(stdout).lines();
        while let Ok(Some(line)) = lines.next_line().await {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };

            if let Some(method) = msg.get("method").and_then(Value::as_str) {
                // Server request (has `id` + `method`) vs notification.
                if let Some(req_id) = msg.get("id").cloned() {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    handle_codex_server_request(
                        method,
                        req_id,
                        params,
                        perm_mode,
                        &approvals_reader,
                        &events_reader,
                        &write_for_reader,
                    );
                } else {
                    let params = msg.get("params").cloned().unwrap_or(Value::Null);
                    handle_codex_notification(
                        method,
                        &params,
                        &events_reader,
                        &turn_id_reader,
                        &turn_reply_reader,
                    );
                }
            } else if let Some(id_val) = msg.get("id").and_then(Value::as_u64)
                && let Some(tx) = rpc_reader.lock().expect("rpc lock").remove(&id_val)
            {
                if let Some(err) = msg.get("error") {
                    let _ = tx.send(Err(err.to_string()));
                } else {
                    let _ = tx.send(Ok(msg.get("result").cloned().unwrap_or(Value::Null)));
                }
            }
        }

        if let Some(reply) = turn_reply_reader.lock().expect("turn reply").take() {
            let _ = reply.send(Err("codex app-server exited before turn completed".into()));
        }
        for (_, tx) in rpc_reader.lock().expect("rpc lock").drain() {
            let _ = tx.send(Err("codex app-server exited".into()));
        }

        if init_flag.load(Ordering::Acquire) {
            emit_exit_event(child, stderr_ring, events_exit).await;
        } else {
            let _ = child.kill().await;
        }
    });

    // Perform JSON-RPC initialization + thread/start or thread/resume.
    let rpc_call = |method: &str, params: Value| {
        let id = next_rpc_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        pending_rpc.lock().expect("rpc lock").insert(id, tx);
        let payload = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        let _ = write_tx.send(payload.to_string());
        rx
    };

    let init_res = async {
        let _init = rpc_call(
            "initialize",
            json!({
                "clientInfo": {
                    "name": "remote-agentsd",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        )
        .await
        .map_err(|_| AcpError::ChannelClosed)?
        .map_err(AcpError::ProtocolMismatch)?;

        let _ = write_tx.send(
            json!({
                "jsonrpc": "2.0",
                "method": "initialized",
                "params": {}
            })
            .to_string(),
        );

        let thread_id = if let Some(resume_tid) = &spec.resume_upstream_session_id {
            let res = rpc_call(
                "thread/resume",
                json!({
                    "threadId": resume_tid,
                    "cwd": spec.cwd.display().to_string(),
                }),
            )
            .await
            .map_err(|_| AcpError::ChannelClosed)?
            .map_err(AcpError::UnsupportedResume)?;
            res.get("thread")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| resume_tid.clone())
        } else {
            let res = rpc_call(
                "thread/start",
                json!({
                    "cwd": spec.cwd.display().to_string(),
                }),
            )
            .await
            .map_err(|_| AcpError::ChannelClosed)?
            .map_err(|e| {
                AcpError::Protocol(agent_client_protocol::Error::internal_error().data(e))
            })?;
            res.get("thread")
                .and_then(|t| t.get("id"))
                .and_then(Value::as_str)
                .map(str::to_string)
                .unwrap_or_else(|| format!("codex-thread-{}", Uuid::new_v4().simple()))
        };

        let mut initial_config_options = Vec::new();
        if let Ok(Ok(Ok(models_val))) = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            rpc_call("model/list", json!({})),
        )
        .await
        {
            initial_config_options = parse_codex_model_list(&models_val);
        }

        let caps = AgentCapabilitiesSummary {
            protocol_version: 2,
            agent_name: Some("codex-native".into()),
            agent_version: Some("app-server".into()),
            load_session: true,
            resume_session: true,
            image_prompt: true,
            embedded_context: false,
            llm_providers: false,
            auth_methods: vec!["chatgpt".into(), "openai_api_key".into()],
        };
        Ok::<_, AcpError>((thread_id, caps, initial_config_options))
    }
    .await;

    match init_res {
        Ok((thread_id, caps, initial_config_options)) => {
            initialized.store(true, Ordering::Release);
            let _ = init_tx.send(Ok((
                thread_id.clone(),
                caps,
                initial_config_options.clone(),
            )));

            let tid_for_loop = thread_id.clone();
            let pending_rpc_loop = Arc::clone(&pending_rpc);
            let write_loop = write_tx.clone();
            let turn_reply_loop = Arc::clone(&active_turn_reply);
            let turn_id_loop = Arc::clone(&active_turn_id);
            let next_id_loop = Arc::clone(&next_rpc_id);
            let config_state = Arc::new(Mutex::new(initial_config_options));

            tokio::spawn(async move {
                while let Some(cmd) = cmd_rx.recv().await {
                    match cmd {
                        ControlCommand::Prompt {
                            text,
                            attachments,
                            reply,
                        } => {
                            *turn_reply_loop.lock().expect("turn reply") = Some(reply);
                            let mut input_items = vec![json!({ "type": "text", "text": text })];
                            for att in attachments {
                                if att.mime_type.starts_with("image/") {
                                    input_items.push(json!({
                                        "type": "localImage",
                                        "path": att.remote_path,
                                    }));
                                }
                            }
                            let (selected_model, selected_effort) = {
                                let opts = config_state.lock().expect("config state");
                                let model = opts
                                    .iter()
                                    .find(|o| o.config_id == "model")
                                    .map(|o| o.current_value.clone())
                                    .filter(|v| !v.is_empty());
                                let effort = opts
                                    .iter()
                                    .find(|o| o.config_id == "reasoning_effort")
                                    .map(|o| o.current_value.clone())
                                    .filter(|v| !v.is_empty());
                                (model, effort)
                            };
                            let mut params = json!({
                                "threadId": tid_for_loop,
                                "input": input_items,
                            });
                            if let Some(m) = selected_model {
                                params["model"] = json!(m);
                            }
                            if let Some(e) = selected_effort {
                                params["effort"] = json!(e);
                            }
                            let id = next_id_loop.fetch_add(1, Ordering::Relaxed);
                            let (tx, rx) = oneshot::channel();
                            pending_rpc_loop.lock().expect("rpc lock").insert(id, tx);
                            let _ = write_loop.send(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "method": "turn/start",
                                    "params": params,
                                })
                                .to_string(),
                            );
                            let turn_id_ref = Arc::clone(&turn_id_loop);
                            let turn_reply_err = Arc::clone(&turn_reply_loop);
                            tokio::spawn(async move {
                                match rx.await {
                                    Ok(Ok(val)) => {
                                        if let Some(tid) = val
                                            .get("turn")
                                            .and_then(|t| t.get("id"))
                                            .and_then(Value::as_str)
                                        {
                                            *turn_id_ref.lock().expect("turn id") =
                                                Some(tid.to_string());
                                        }
                                    }
                                    Ok(Err(err)) => {
                                        if let Some(r) =
                                            turn_reply_err.lock().expect("turn reply").take()
                                        {
                                            let _ = r.send(Err(err));
                                        }
                                    }
                                    Err(_) => {
                                        if let Some(r) =
                                            turn_reply_err.lock().expect("turn reply").take()
                                        {
                                            let _ = r.send(Err("channel closed".into()));
                                        }
                                    }
                                }
                            });
                        }
                        ControlCommand::SetProvider { reply, .. } => {
                            let _ = reply.send(Err(
                                "codex native adapter uses env-based base URL configuration".into(),
                            ));
                        }
                        ControlCommand::SetConfigOption {
                            config_id,
                            value,
                            reply,
                        } => {
                            let updated = {
                                let mut opts = config_state.lock().expect("config state");
                                if let Some(opt) =
                                    opts.iter_mut().find(|o| o.config_id == config_id)
                                {
                                    opt.current_value = value;
                                } else {
                                    opts.push(SessionConfigOptionSummary {
                                        config_id: config_id.clone(),
                                        name: config_id.clone(),
                                        description: None,
                                        category: Some(config_id),
                                        current_value: value,
                                        choices: Vec::new(),
                                    });
                                }
                                opts.clone()
                            };
                            let _ = reply.send(Ok(updated));
                        }
                        ControlCommand::SetMode { mode_id, reply } => {
                            let updated = {
                                let mut opts = config_state.lock().expect("config state");
                                if let Some(opt) = opts.iter_mut().find(|o| {
                                    o.config_id == "mode" || o.category.as_deref() == Some("mode")
                                }) {
                                    opt.current_value = mode_id;
                                }
                                opts.clone()
                            };
                            let _ = reply.send(Ok(updated));
                        }
                        ControlCommand::Cancel => {
                            let tid_opt = turn_id_loop.lock().expect("turn id").clone();
                            let id = next_id_loop.fetch_add(1, Ordering::Relaxed);
                            let _ = write_loop.send(
                                json!({
                                    "jsonrpc": "2.0",
                                    "id": id,
                                    "method": "turn/interrupt",
                                    "params": {
                                        "threadId": tid_for_loop,
                                        "turnId": tid_opt,
                                    }
                                })
                                .to_string(),
                            );
                        }
                        ControlCommand::Close => {
                            break;
                        }
                    }
                }
            });

            let (upstream_session_id, capabilities, initial_config_options) =
                init_rx.await.map_err(|_| AcpError::ChannelClosed)??;
            Ok(AcpAgentHandle {
                upstream_session_id,
                capabilities,
                initial_config_options,
                initial_mode_id: None,
                cmd_tx,
                pending_approvals,
                pgid,
                blocked_local_tools: Arc::new(std::sync::atomic::AtomicU64::new(0)),
                closed: std::sync::atomic::AtomicBool::new(false),
            })
        }
        Err(err) => {
            #[cfg(unix)]
            if let Some(pgid) = pgid {
                let _ = kill_process_group(pgid, rustix::process::Signal::KILL);
            }
            Err(err)
        }
    }
}

fn handle_codex_server_request(
    method: &str,
    req_id: Value,
    params: Value,
    perm_mode: PermissionMode,
    approvals: &PendingApprovalsMap,
    events: &mpsc::UnboundedSender<NormalizedSessionEvent>,
    write_tx: &mpsc::UnboundedSender<String>,
) {
    let (title, kind, locations) = match method {
        "item/commandExecution/requestApproval" => {
            let cmd = params
                .get("command")
                .and_then(Value::as_str)
                .unwrap_or("Run shell command");
            let cwd = params
                .get("cwd")
                .and_then(Value::as_str)
                .map(str::to_string)
                .into_iter()
                .collect();
            (cmd.to_string(), ToolCallKindLite::Execute, cwd)
        }
        "item/fileChange/requestApproval" => {
            let reason = params
                .get("reason")
                .and_then(Value::as_str)
                .unwrap_or("Apply file changes");
            (reason.to_string(), ToolCallKindLite::Edit, Vec::new())
        }
        _ => return,
    };

    if perm_mode == PermissionMode::Bypass {
        let _ = write_tx.send(
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "decision": "accept" }
            })
            .to_string(),
        );
        return;
    }

    let approval_id = format!("apr_{}", Uuid::new_v4().simple());
    let tool_call_id = params
        .get("itemId")
        .and_then(Value::as_str)
        .unwrap_or("codex-item")
        .to_string();

    let (tx, rx) = oneshot::channel();
    approvals
        .lock()
        .expect("approvals lock")
        .insert(approval_id.clone(), tx);

    let _ = events.send(NormalizedSessionEvent::PermissionRequested {
        approval_id,
        tool_call_id,
        title,
        kind,
        locations,
        options: vec![
            PermissionOptionSummary {
                option_id: "accept".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            },
            PermissionOptionSummary {
                option_id: "acceptForSession".into(),
                name: "Allow for session".into(),
                kind: PermissionOptionKindLite::AllowAlways,
            },
            PermissionOptionSummary {
                option_id: "decline".into(),
                name: "Decline".into(),
                kind: PermissionOptionKindLite::RejectOnce,
            },
        ],
    });

    let write_tx = write_tx.clone();
    tokio::spawn(async move {
        let decision_str = match rx.await {
            Ok(PermissionDecision::Selected(id))
                if id == "accept" || id == "acceptForSession" || id == "allow_once" =>
            {
                if id == "acceptForSession" {
                    "acceptForSession"
                } else {
                    "accept"
                }
            }
            _ => "decline",
        };
        let _ = write_tx.send(
            json!({
                "jsonrpc": "2.0",
                "id": req_id,
                "result": { "decision": decision_str }
            })
            .to_string(),
        );
    });
}

fn handle_codex_notification(
    method: &str,
    params: &Value,
    events: &mpsc::UnboundedSender<NormalizedSessionEvent>,
    turn_id_slot: &Arc<Mutex<Option<String>>>,
    turn_reply_slot: &TurnReplySlot,
) {
    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let _ = events.send(NormalizedSessionEvent::MessageChunk {
                    text: delta.to_string(),
                });
            }
        }
        "item/reasoning/delta" | "item/reasoning/summaryTextDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let _ = events.send(NormalizedSessionEvent::ThoughtChunk {
                    text: delta.to_string(),
                });
            }
        }
        "item/started" | "item/completed" => {
            if let Some(item) = params.get("item") {
                let id = item
                    .get("id")
                    .and_then(Value::as_str)
                    .unwrap_or("item")
                    .to_string();
                let item_type = item.get("type").and_then(Value::as_str).unwrap_or("");
                let status = if method == "item/started" {
                    ToolCallStatusLite::InProgress
                } else {
                    ToolCallStatusLite::Completed
                };
                if item_type == "commandExecution" || item_type == "fileChange" {
                    let kind = if item_type == "commandExecution" {
                        ToolCallKindLite::Execute
                    } else {
                        ToolCallKindLite::Edit
                    };
                    let title = item
                        .get("command")
                        .and_then(Value::as_str)
                        .unwrap_or(item_type)
                        .to_string();
                    let detail = item
                        .get("aggregatedOutput")
                        .and_then(Value::as_str)
                        .map(str::to_string);
                    let _ = events.send(NormalizedSessionEvent::ToolCallUpdate {
                        tool_call_id: id,
                        title: Some(title),
                        kind: Some(kind),
                        status: Some(status),
                        detail,
                        locations: Vec::new(),
                    });
                }
            }
        }
        "item/commandExecution/outputDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let id = params
                    .get("itemId")
                    .and_then(Value::as_str)
                    .unwrap_or("exec")
                    .to_string();
                let _ = events.send(NormalizedSessionEvent::ToolCallOutputDelta {
                    tool_call_id: id,
                    text: delta.to_string(),
                });
            }
        }
        "thread/tokenUsage/updated" => {
            if let Some(usage) = params.get("tokenUsage") {
                let bucket = usage.get("last").or_else(|| usage.get("total"));
                let total = bucket
                    .and_then(|u| u.get("totalTokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let input_tokens = bucket
                    .and_then(|u| u.get("inputTokens"))
                    .and_then(Value::as_u64);
                let output_tokens = bucket
                    .and_then(|u| u.get("outputTokens"))
                    .and_then(Value::as_u64);
                let cached_input_tokens = bucket
                    .and_then(|u| u.get("cachedInputTokens"))
                    .and_then(Value::as_u64);
                let reasoning_tokens = bucket
                    .and_then(|u| u.get("reasoningOutputTokens"))
                    .and_then(Value::as_u64);
                let window = usage
                    .get("modelContextWindow")
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let _ = events.send(NormalizedSessionEvent::UsageUpdated {
                    used_tokens: total,
                    context_size: window,
                    cost_amount: None,
                    cost_currency: None,
                    input_tokens,
                    output_tokens,
                    cached_input_tokens,
                    reasoning_tokens,
                    rate_limit_summary: None,
                });
            }
        }
        "account/rateLimits/updated" => {
            if let Some(summary) = format_codex_rate_limits(params) {
                let _ = events.send(NormalizedSessionEvent::UsageUpdated {
                    used_tokens: 0,
                    context_size: 0,
                    cost_amount: None,
                    cost_currency: None,
                    input_tokens: None,
                    output_tokens: None,
                    cached_input_tokens: None,
                    reasoning_tokens: None,
                    rate_limit_summary: Some(summary),
                });
            }
        }
        "turn/completed" => {
            *turn_id_slot.lock().expect("turn id") = None;
            let status = params
                .get("turn")
                .and_then(|t| t.get("status"))
                .and_then(Value::as_str)
                .unwrap_or("completed")
                .to_string();
            if let Some(reply) = turn_reply_slot.lock().expect("turn reply").take() {
                let _ = reply.send(Ok(status));
            }
        }
        _ => {}
    }
}

fn parse_codex_model_list(val: &Value) -> Vec<SessionConfigOptionSummary> {
    let Some(items) = val
        .get("data")
        .or_else(|| val.get("models"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut model_choices = Vec::new();
    let mut default_model = String::new();
    let mut effort_choices = Vec::new();
    let mut default_effort = String::new();

    for item in items {
        let id = item
            .get("id")
            .or_else(|| item.get("model"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        if id.is_empty() {
            continue;
        }
        let name = item
            .get("displayName")
            .or_else(|| item.get("name"))
            .and_then(Value::as_str)
            .unwrap_or(&id)
            .to_string();
        let description = item
            .get("description")
            .and_then(Value::as_str)
            .map(str::to_string);
        let is_default = item
            .get("isDefault")
            .and_then(Value::as_bool)
            .unwrap_or(false);
        if is_default || default_model.is_empty() {
            default_model = id.clone();
            if let Some(efforts) = item
                .get("supportedReasoningEfforts")
                .and_then(Value::as_array)
            {
                effort_choices = efforts
                    .iter()
                    .filter_map(|e| {
                        let ev = e
                            .get("reasoningEffort")
                            .or_else(|| e.get("effort"))
                            .and_then(Value::as_str)
                            .or_else(|| e.as_str())?;
                        let desc = e
                            .get("description")
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        Some(SessionConfigChoice {
                            value: ev.to_string(),
                            name: ev.to_string(),
                            description: desc,
                            group: None,
                        })
                    })
                    .collect();
            }
            if let Some(def_eff) = item.get("defaultReasoningEffort").and_then(Value::as_str) {
                default_effort = def_eff.to_string();
            }
        }
        model_choices.push(SessionConfigChoice {
            value: id,
            name,
            description,
            group: None,
        });
    }

    let mut out = Vec::new();
    if !model_choices.is_empty() {
        out.push(SessionConfigOptionSummary {
            config_id: "model".to_string(),
            name: "Model".to_string(),
            description: Some("Select the Codex model".to_string()),
            category: Some("model".to_string()),
            current_value: default_model,
            choices: model_choices,
        });
    }
    if !effort_choices.is_empty() {
        if default_effort.is_empty() {
            default_effort = effort_choices[0].value.clone();
        }
        out.push(SessionConfigOptionSummary {
            config_id: "reasoning_effort".to_string(),
            name: "Reasoning Effort".to_string(),
            description: Some("Reasoning effort level for the active model".to_string()),
            category: Some("thought_level".to_string()),
            current_value: default_effort,
            choices: effort_choices,
        });
    }
    out
}

fn format_codex_rate_limits(params: &Value) -> Option<String> {
    let rl = params.get("rateLimits").unwrap_or(params);
    let mut parts = Vec::new();
    for (label, key) in [("5h", "primary"), ("weekly", "secondary")] {
        if let Some(win) = rl.get(key)
            && let Some(used_pct) = win.get("usedPercent").and_then(Value::as_f64)
        {
            let remaining = (100.0 - used_pct).clamp(0.0, 100.0);
            parts.push(format!("{label}: {remaining:.0}% left"));
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" · "))
    }
}
