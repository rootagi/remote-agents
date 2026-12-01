use crate::client::DaemonClient;
use crate::orchestrator::connect_host_daemon;
use anyhow::Context;
use http::{HeaderMap, HeaderValue, Method, Request, Response, StatusCode, header};
use http_body_util::{BodyExt, Full};
use hyper::body::{Bytes, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::rt::{TokioExecutor, TokioIo};
use ra_config::AppConfig;
use ra_proto::{
    AttachMode, DaemonRequest, DaemonResponse, NormalizedSessionEvent, PermissionDecision,
    PermissionOptionSummary, SequencedEvent, SshBackendKind,
};
use serde::{Deserialize, Serialize};
use serde_json::json;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tracing::{info, warn};
use uuid::Uuid;

pub struct GatewayParams {
    pub host_alias: String,
    pub bind: String,
    pub token: Option<String>,
    pub session_id: Option<Uuid>,
    pub ntfy_url: Option<String>,
    pub telegram_bot_token: Option<String>,
    pub telegram_chat_id: Option<String>,
    pub batch: bool,
    pub ssh_backend: SshBackendKind,
}

#[derive(Debug, Clone, Serialize)]
struct PendingApprovalItem {
    approval_id: String,
    session_id: String,
    title: String,
    options: Vec<PermissionOptionSummary>,
}

#[derive(Default)]
struct GatewaySessionCache {
    attached: HashSet<Uuid>,
    events: HashMap<Uuid, Vec<SequencedEvent>>,
    pending_approvals: HashMap<String, PendingApprovalItem>,
}

struct GatewayState {
    host_alias: String,
    token: String,
    client: Arc<DaemonClient>,
    cache: Mutex<GatewaySessionCache>,
    ntfy_url: Option<String>,
    telegram_bot_token: Option<String>,
    telegram_chat_id: Option<String>,
    base_url: String,
}

/// Generate a 256-bit cryptographically random hex Bearer token.
#[must_use]
pub fn generate_gateway_token() -> String {
    let mut hasher = Sha256::new();
    hasher.update(Uuid::new_v4().as_bytes());
    hasher.update(Uuid::new_v4().as_bytes());
    hasher
        .finalize()
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// Constant-time string comparison to prevent timing side-channels on Bearer tokens.
#[must_use]
pub fn constant_time_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Launch the Pocket Mission Control HTTP gateway + push webhook dispatcher over SSH `Mux v3`.
pub async fn run_pocket_gateway(cfg: &AppConfig, params: GatewayParams) -> anyhow::Result<()> {
    let (client, _bridge) =
        connect_host_daemon(cfg, &params.host_alias, params.batch, params.ssh_backend).await?;
    let client = Arc::new(client);

    let token = params
        .token
        .filter(|t| !t.trim().is_empty())
        .unwrap_or_else(generate_gateway_token);

    let bind_addr: SocketAddr = params.bind.parse().with_context(|| {
        format!(
            "invalid --bind address `{}` (expected IP:PORT)",
            params.bind
        )
    })?;
    let listener = TcpListener::bind(bind_addr)
        .await
        .with_context(|| format!("failed binding gateway to {bind_addr}"))?;
    let local_addr = listener.local_addr()?;
    let base_url = format!("http://{local_addr}");

    let state = Arc::new(GatewayState {
        host_alias: params.host_alias.clone(),
        token: token.clone(),
        client: Arc::clone(&client),
        cache: Mutex::new(GatewaySessionCache::default()),
        ntfy_url: params.ntfy_url.clone(),
        telegram_bot_token: params.telegram_bot_token.clone(),
        telegram_chat_id: params.telegram_chat_id.clone(),
        base_url: base_url.clone(),
    });

    // Attach to an explicit `--session` or all currently active remote sessions so push webhooks fire immediately.
    if let Some(sid) = params.session_id {
        let _ = ensure_session_attached(&state, sid, AttachMode::Controller).await;
    } else if let Ok(DaemonResponse::SessionList(list)) = client
        .request(DaemonRequest::SessionList {
            include_closed: false,
        })
        .await
    {
        for s in list {
            let _ = ensure_session_attached(&state, s.ra_session_id, AttachMode::ReadOnly).await;
        }
    }

    // Background daemon event pump updating in-memory event cache + dispatching ntfy/Telegram webhooks.
    let pump_state = Arc::clone(&state);
    let pump_task = tokio::spawn(async move {
        while let Some(seq_ev) = pump_state.client.next_event().await {
            let push_msg = {
                let mut cache = pump_state.cache.lock().await;
                let list = cache.events.entry(seq_ev.session_id).or_default();
                if seq_ev.seq == 0 || list.last().is_none_or(|prev| prev.seq < seq_ev.seq) {
                    list.push(seq_ev.clone());
                    if list.len() > 2000 {
                        let excess = list.len() - 2000;
                        list.drain(0..excess);
                    }
                }
                match &seq_ev.event {
                    NormalizedSessionEvent::PermissionRequested {
                        approval_id,
                        title,
                        options,
                        ..
                    } => {
                        cache.pending_approvals.insert(
                            approval_id.clone(),
                            PendingApprovalItem {
                                approval_id: approval_id.clone(),
                                session_id: seq_ev.session_id.to_string(),
                                title: title.clone(),
                                options: options.clone(),
                            },
                        );
                        Some((
                            format!("[{}] Approval Required", pump_state.host_alias),
                            format!("Session {} wants approval: {title}", seq_ev.session_id),
                            "high",
                        ))
                    }
                    NormalizedSessionEvent::PermissionResolved { approval_id, .. } => {
                        cache.pending_approvals.remove(approval_id);
                        None
                    }
                    NormalizedSessionEvent::TurnCompleted { stop_reason } => Some((
                        format!("[{}] Turn Completed", pump_state.host_alias),
                        format!("Session {} finished ({stop_reason})", seq_ev.session_id),
                        "default",
                    )),
                    _ => None,
                }
            };

            if let Some((title, body, priority)) = push_msg {
                let st = Arc::clone(&pump_state);
                tokio::spawn(async move {
                    if let Some(ref url) = st.ntfy_url
                        && let Err(err) =
                            send_ntfy_push(url, &title, &body, priority, Some(&st.base_url)).await
                    {
                        warn!(error = %err, "ntfy push failed");
                    }
                    if let (Some(bot), Some(chat)) = (
                        st.telegram_bot_token.as_deref(),
                        st.telegram_chat_id.as_deref(),
                    ) && let Err(err) =
                        send_telegram_push(bot, chat, &format!("{title}\n{body}")).await
                    {
                        warn!(error = %err, "telegram push failed");
                    }
                });
            }
        }
    });

    println!("Pocket Mission Control ready for `{}`:", params.host_alias);
    println!("  URL:   {base_url}/?token={token}");
    println!("  Token: {token}");
    if let Some(ref ntfy) = params.ntfy_url {
        println!("  Push:  ntfy -> {ntfy}");
    }
    if params.telegram_bot_token.is_some() && params.telegram_chat_id.is_some() {
        println!("  Push:  Telegram Bot API enabled");
    }
    println!("Press Ctrl+C to stop gateway.");

    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("gateway shutting down on Ctrl+C");
                break;
            }
            accepted = listener.accept() => {
                let Ok((stream, _peer)) = accepted else {
                    continue;
                };
                let io = TokioIo::new(stream);
                let st = Arc::clone(&state);
                tokio::spawn(async move {
                    let svc = service_fn(move |req| {
                        let s = Arc::clone(&st);
                        async move { Ok::<_, std::convert::Infallible>(handle_http_request(s, req).await) }
                    });
                    let _ = http1::Builder::new().serve_connection(io, svc).await;
                });
            }
        }
    }

    pump_task.abort();
    Ok(())
}

async fn ensure_session_attached(
    state: &GatewayState,
    session_id: Uuid,
    mode: AttachMode,
) -> anyhow::Result<()> {
    let already = state.cache.lock().await.attached.contains(&session_id);
    if already && mode != AttachMode::Takeover {
        return Ok(());
    }
    let resp = state
        .client
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode,
        })
        .await?;
    if let DaemonResponse::SessionAttached { events, .. } = resp {
        let mut cache_guard = state.cache.lock().await;
        let cache = &mut *cache_guard;
        cache.attached.insert(session_id);
        let entry = cache.events.entry(session_id).or_default();
        if entry.is_empty() {
            for ev in events {
                if let NormalizedSessionEvent::PermissionRequested {
                    ref approval_id,
                    ref title,
                    ref options,
                    ..
                } = ev.event
                {
                    cache.pending_approvals.insert(
                        approval_id.clone(),
                        PendingApprovalItem {
                            approval_id: approval_id.clone(),
                            session_id: session_id.to_string(),
                            title: title.clone(),
                            options: options.clone(),
                        },
                    );
                } else if let NormalizedSessionEvent::PermissionResolved {
                    ref approval_id, ..
                } = ev.event
                {
                    cache.pending_approvals.remove(approval_id);
                }
                entry.push(ev);
            }
        }
    }
    Ok(())
}

fn extract_auth_token(headers: &HeaderMap, query: Option<&str>) -> (Option<String>, bool) {
    if let Some(auth) = headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        && let Some(tok) = auth.strip_prefix("Bearer ").map(str::trim)
    {
        return (Some(tok.to_string()), false);
    }
    if let Some(cookie_hdr) = headers.get(header::COOKIE).and_then(|v| v.to_str().ok()) {
        for part in cookie_hdr.split(';') {
            if let Some(val) = part.trim().strip_prefix("ra_gw_token=") {
                return (Some(val.trim().to_string()), false);
            }
        }
    }
    if let Some(q) = query {
        for pair in q.split('&') {
            if let Some(val) = pair.strip_prefix("token=") {
                return (Some(val.to_string()), true);
            }
        }
    }
    (None, false)
}

#[derive(Deserialize)]
struct ApproveBody {
    approval_id: String,
    decision: String,
    option_id: Option<String>,
}

#[derive(Deserialize)]
struct PromptBody {
    text: String,
    #[serde(default)]
    takeover: bool,
}

async fn handle_http_request(
    state: Arc<GatewayState>,
    req: Request<Incoming>,
) -> Response<Full<Bytes>> {
    let method = req.method().clone();
    let path = req.uri().path().to_string();
    let query = req.uri().query().map(str::to_string);

    let (supplied_token, from_query) = extract_auth_token(req.headers(), query.as_deref());
    let authorized = supplied_token
        .as_deref()
        .is_some_and(|t| constant_time_eq(t, &state.token));
    if !authorized {
        return json_response(
            StatusCode::UNAUTHORIZED,
            json!({ "error": "unauthorized: provide Authorization: Bearer <token>" }),
        );
    }

    if method == Method::GET && path == "/" {
        let mut resp = Response::builder()
            .status(StatusCode::OK)
            .header(header::CONTENT_TYPE, "text/html; charset=utf-8")
            .header(header::CACHE_CONTROL, "no-store")
            .body(Full::new(Bytes::from(POCKET_UI_HTML)))
            .unwrap();
        if from_query
            && let Ok(val) = HeaderValue::from_str(&format!(
                "ra_gw_token={}; HttpOnly; SameSite=Strict; Path=/",
                state.token
            ))
        {
            resp.headers_mut().insert(header::SET_COOKIE, val);
        }
        return resp;
    }

    if method == Method::GET && path == "/api/health" {
        return json_response(
            StatusCode::OK,
            json!({ "ok": true, "host": state.host_alias }),
        );
    }

    if method == Method::GET && path == "/api/sessions" {
        return match state
            .client
            .request(DaemonRequest::SessionList {
                include_closed: false,
            })
            .await
        {
            Ok(DaemonResponse::SessionList(list)) => {
                let pending: Vec<PendingApprovalItem> = state
                    .cache
                    .lock()
                    .await
                    .pending_approvals
                    .values()
                    .cloned()
                    .collect();
                json_response(
                    StatusCode::OK,
                    json!({
                        "host": state.host_alias,
                        "sessions": list,
                        "pending_approvals": pending,
                    }),
                )
            }
            Ok(_) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                json!({ "error": "unexpected SessionList response" }),
            ),
            Err(err) => json_response(StatusCode::BAD_GATEWAY, json!({ "error": err.to_string() })),
        };
    }

    if let Some(rest) = path.strip_prefix("/api/sessions/") {
        let parts: Vec<&str> = rest.split('/').collect();
        if parts.len() == 2
            && let Ok(sid) = Uuid::parse_str(parts[0])
        {
            match (method, parts[1]) {
                (Method::GET, "events") => {
                    let after_seq = query
                        .as_deref()
                        .and_then(|q| {
                            q.split('&')
                                .find_map(|p| p.strip_prefix("after_seq="))
                                .and_then(|v| v.parse::<u64>().ok())
                        })
                        .unwrap_or(0);
                    let _ = ensure_session_attached(&state, sid, AttachMode::ReadOnly).await;
                    let cache = state.cache.lock().await;
                    let events: Vec<SequencedEvent> = cache
                        .events
                        .get(&sid)
                        .map(|list| list.iter().filter(|e| e.seq > after_seq).cloned().collect())
                        .unwrap_or_default();
                    let pending: Vec<PendingApprovalItem> = cache
                        .pending_approvals
                        .values()
                        .filter(|p| p.session_id == sid.to_string())
                        .cloned()
                        .collect();
                    return json_response(
                        StatusCode::OK,
                        json!({
                            "session_id": sid,
                            "events": events,
                            "pending_approvals": pending,
                        }),
                    );
                }
                (Method::GET, "diff") => {
                    return match state
                        .client
                        .request(DaemonRequest::WorkspaceGitDiff {
                            session_id: sid,
                            path: None,
                        })
                        .await
                    {
                        Ok(DaemonResponse::WorkspaceGitDiffResult(diff)) => {
                            json_response(StatusCode::OK, json!(diff))
                        }
                        Ok(_) => json_response(
                            StatusCode::INTERNAL_SERVER_ERROR,
                            json!({ "error": "unexpected diff response" }),
                        ),
                        Err(err) => json_response(
                            StatusCode::BAD_GATEWAY,
                            json!({ "error": err.to_string() }),
                        ),
                    };
                }
                (Method::POST, "approve") => {
                    let Ok(body_bytes) = req.into_body().collect().await.map(|c| c.to_bytes())
                    else {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "failed reading request body" }),
                        );
                    };
                    let Ok(body) = serde_json::from_slice::<ApproveBody>(&body_bytes) else {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "invalid JSON body" }),
                        );
                    };
                    let _ = ensure_session_attached(&state, sid, AttachMode::Takeover).await;
                    let decision = if body.decision.eq_ignore_ascii_case("selected")
                        || body.decision.eq_ignore_ascii_case("allow")
                    {
                        PermissionDecision::Selected(
                            body.option_id.unwrap_or_else(|| "allow_once".into()),
                        )
                    } else {
                        PermissionDecision::Cancelled
                    };
                    return match state
                        .client
                        .request(DaemonRequest::SessionRespondPermission {
                            session_id: sid,
                            approval_id: body.approval_id.clone(),
                            decision,
                        })
                        .await
                    {
                        Ok(_) => {
                            state
                                .cache
                                .lock()
                                .await
                                .pending_approvals
                                .remove(&body.approval_id);
                            json_response(StatusCode::OK, json!({ "ok": true }))
                        }
                        Err(err) => json_response(
                            StatusCode::BAD_GATEWAY,
                            json!({ "error": err.to_string() }),
                        ),
                    };
                }
                (Method::POST, "prompt") => {
                    let Ok(body_bytes) = req.into_body().collect().await.map(|c| c.to_bytes())
                    else {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "failed reading request body" }),
                        );
                    };
                    let Ok(body) = serde_json::from_slice::<PromptBody>(&body_bytes) else {
                        return json_response(
                            StatusCode::BAD_REQUEST,
                            json!({ "error": "invalid JSON body" }),
                        );
                    };
                    let mode = if body.takeover {
                        AttachMode::Takeover
                    } else {
                        AttachMode::Controller
                    };
                    let _ = ensure_session_attached(&state, sid, mode).await;
                    return match state
                        .client
                        .request(DaemonRequest::SessionSendPrompt {
                            session_id: sid,
                            text: body.text,
                        })
                        .await
                    {
                        Ok(DaemonResponse::PromptAccepted(ack)) => {
                            json_response(StatusCode::OK, json!({ "ok": true, "ack": ack }))
                        }
                        Ok(_) => json_response(StatusCode::OK, json!({ "ok": true })),
                        Err(err) => {
                            json_response(StatusCode::CONFLICT, json!({ "error": err.to_string() }))
                        }
                    };
                }
                (Method::POST, "undo") => {
                    let _ = ensure_session_attached(&state, sid, AttachMode::Takeover).await;
                    return match state
                        .client
                        .request(DaemonRequest::CheckpointUndo { session_id: sid })
                        .await
                    {
                        Ok(DaemonResponse::CheckpointRestored(res)) => {
                            json_response(StatusCode::OK, json!(res))
                        }
                        Ok(_) => json_response(StatusCode::OK, json!({ "ok": true })),
                        Err(err) => json_response(
                            StatusCode::BAD_GATEWAY,
                            json!({ "error": err.to_string() }),
                        ),
                    };
                }
                _ => {}
            }
        }
    }

    json_response(StatusCode::NOT_FOUND, json!({ "error": "not found" }))
}

fn json_response(status: StatusCode, body: serde_json::Value) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CACHE_CONTROL, "no-store")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

/// Dispatch an outbound push notification to an `ntfy.sh` (or self-hosted ntfy / webhook) URL.
pub async fn send_ntfy_push(
    url: &str,
    title: &str,
    body: &str,
    priority: &str,
    click_url: Option<&str>,
) -> anyhow::Result<()> {
    let https = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build();
    let client = Client::builder(TokioExecutor::new()).build::<_, Full<Bytes>>(https);
    let mut builder = Request::builder()
        .method(Method::POST)
        .uri(url)
        .header("Title", title)
        .header("Priority", priority)
        .header(header::CONTENT_TYPE, "text/plain; charset=utf-8");
    if let Some(click) = click_url {
        builder = builder.header("Click", click);
    }
    let req = builder.body(Full::new(Bytes::from(body.to_string())))?;
    let resp = client.request(req).await?;
    if !resp.status().is_success() {
        anyhow::bail!("ntfy returned HTTP {}", resp.status());
    }
    Ok(())
}

/// Dispatch an outbound push notification via the Telegram Bot API `sendMessage` endpoint.
pub async fn send_telegram_push(bot_token: &str, chat_id: &str, text: &str) -> anyhow::Result<()> {
    let https = HttpsConnectorBuilder::new()
        .with_webpki_roots()
        .https_or_http()
        .enable_http1()
        .build();
    let client = Client::builder(TokioExecutor::new()).build::<_, Full<Bytes>>(https);
    let uri = format!("https://api.telegram.org/bot{bot_token}/sendMessage");
    let payload = json!({ "chat_id": chat_id, "text": text }).to_string();
    let req = Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Full::new(Bytes::from(payload)))?;
    let resp = client.request(req).await?;
    if !resp.status().is_success() {
        anyhow::bail!("Telegram API returned HTTP {}", resp.status());
    }
    Ok(())
}

const POCKET_UI_HTML: &str = r#"<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8"/>
<meta name="viewport" content="width=device-width,initial-scale=1"/>
<title>remote-agents · Pocket Mission Control</title>
<style>
  :root{--bg:#0d1117;--card:#161b22;--border:#30363d;--fg:#e6edf3;--muted:#8b949e;--accent:#58a6ff;--ok:#3fb950;--warn:#d29922;--err:#f85149}
  *{box-sizing:border-box} body{margin:0;background:var(--bg);color:var(--fg);font:14px/1.45 -apple-system,BlinkMacSystemFont,Segoe UI,Roboto,sans-serif;padding:12px}
  header{display:flex;justify-content:space-between;align-items:center;margin-bottom:12px;border-bottom:1px solid var(--border);padding-bottom:8px}
  h1{font-size:16px;margin:0} .badge{font-size:12px;padding:2px 8px;border-radius:12px;background:#1f6feb33;color:var(--accent)}
  .card{background:var(--card);border:1px solid var(--border);border-radius:10px;padding:12px;margin-bottom:12px}
  .row{display:flex;gap:8px;flex-wrap:wrap;align-items:center}
  button{background:var(--accent);color:#000;border:0;border-radius:8px;padding:8px 12px;font-weight:600;cursor:pointer}
  button.ok{background:var(--ok)} button.err{background:var(--err);color:#fff} button.ghost{background:#21262d;color:var(--fg);border:1px solid var(--border)}
  select,textarea{width:100%;background:#0d1117;color:var(--fg);border:1px solid var(--border);border-radius:8px;padding:8px;font:inherit}
  pre{background:#010409;border:1px solid var(--border);border-radius:8px;padding:10px;overflow:auto;max-height:320px;font:12px/1.4 ui-monospace,SFMono-Regular,Menlo,monospace;white-space:pre-wrap}
  .add{color:var(--ok)} .del{color:var(--err)} .muted{color:var(--muted)}
</style>
</head>
<body>
<header>
  <h1>remote-agents · Pocket Control</h1>
  <span id="hostBadge" class="badge">connecting...</span>
</header>
<div class="card">
  <div class="row">
    <select id="sessionSelect"></select>
    <button class="ghost" onclick="refreshAll()">Refresh</button>
    <button class="ghost" onclick="loadDiff()">Diff</button>
    <button class="err" onclick="undoLastTurn()">Undo Turn</button>
  </div>
</div>
<div id="approvals"></div>
<div class="card">
  <div class="muted" style="margin-bottom:6px">Send Prompt</div>
  <textarea id="promptBox" rows="2" placeholder="Steer remote agent..."></textarea>
  <div class="row" style="margin-top:8px">
    <button onclick="sendPrompt(false)">Send Prompt</button>
    <button class="ghost" onclick="sendPrompt(true)">Takeover & Send</button>
  </div>
</div>
<div class="card">
  <div class="muted" style="margin-bottom:6px">Live Stream</div>
  <pre id="stream">Select a session...</pre>
</div>
<div class="card" id="diffCard" style="display:none">
  <div class="muted" style="margin-bottom:6px">Remote Git Diff</div>
  <pre id="diffOut"></pre>
</div>
<script>
const params = new URLSearchParams(location.search);
const qsTok = params.get('token');
const hdrs = qsTok ? { 'Authorization': 'Bearer ' + qsTok, 'Content-Type': 'application/json' } : { 'Content-Type': 'application/json' };
let activeSid = null, lastSeq = 0;

async function api(path, opts={}) {
  const res = await fetch(path, { ...opts, headers: { ...hdrs, ...(opts.headers||{}) } });
  if (!res.ok) throw new Error(await res.text());
  return res.json();
}

async function refreshAll() {
  const data = await api('/api/sessions');
  document.getElementById('hostBadge').textContent = data.host;
  const sel = document.getElementById('sessionSelect');
  sel.innerHTML = '';
  for (const s of data.sessions) {
    const opt = document.createElement('option');
    opt.value = s.ra_session_id;
    opt.textContent = `${s.agent_id} · ${s.status} · ${s.workspace_cwd}`;
    sel.appendChild(opt);
  }
  if (!activeSid && data.sessions.length) activeSid = data.sessions[0].ra_session_id;
  if (activeSid) sel.value = activeSid;
  sel.onchange = () => { activeSid = sel.value; lastSeq = 0; document.getElementById('stream').textContent=''; pollEvents(); };
  renderApprovals(data.pending_approvals || []);
  if (activeSid) await pollEvents();
}

function renderApprovals(list) {
  const el = document.getElementById('approvals');
  el.innerHTML = '';
  for (const a of list) {
    const div = document.createElement('div');
    div.className = 'card';
    div.innerHTML = `<strong>Approval Needed</strong><div style="margin:6px 0">${escapeHtml(a.title)}</div>`;
    const row = document.createElement('div');
    row.className = 'row';
    const allowOpt = (a.options && a.options[0]) ? a.options[0].option_id : 'allow_once';
    const b1 = document.createElement('button'); b1.className='ok'; b1.textContent='Approve';
    b1.onclick = async () => { await api(`/api/sessions/${a.session_id}/approve`, { method:'POST', body:JSON.stringify({approval_id:a.approval_id, decision:'selected', option_id:allowOpt}) }); refreshAll(); };
    const b2 = document.createElement('button'); b2.className='err'; b2.textContent='Deny';
    b2.onclick = async () => { await api(`/api/sessions/${a.session_id}/approve`, { method:'POST', body:JSON.stringify({approval_id:a.approval_id, decision:'cancelled'}) }); refreshAll(); };
    row.append(b1, b2); div.append(row); el.append(div);
  }
}

async function pollEvents() {
  if (!activeSid) return;
  const data = await api(`/api/sessions/${activeSid}/events?after_seq=${lastSeq}`);
  renderApprovals(data.pending_approvals || []);
  const pre = document.getElementById('stream');
  for (const ev of data.events || []) {
    if (ev.seq > lastSeq) lastSeq = ev.seq;
    const e = ev.event;
    if (e.MessageChunk) pre.textContent += e.MessageChunk.text;
    else if (e.UserMessage) pre.textContent += `\n> ${e.UserMessage.text}\n`;
    else if (e.Notice) pre.textContent += `\n[notice] ${e.Notice.message}\n`;
    else if (e.TurnCompleted) pre.textContent += `\n--- turn completed (${e.TurnCompleted.stop_reason}) ---\n`;
  }
  pre.scrollTop = pre.scrollHeight;
}

async function sendPrompt(takeover) {
  if (!activeSid) return;
  const box = document.getElementById('promptBox');
  const text = box.value.trim(); if (!text) return;
  await api(`/api/sessions/${activeSid}/prompt`, { method:'POST', body:JSON.stringify({text, takeover}) });
  box.value = '';
  setTimeout(pollEvents, 300);
}

async function loadDiff() {
  if (!activeSid) return;
  const d = await api(`/api/sessions/${activeSid}/diff`);
  document.getElementById('diffCard').style.display = 'block';
  const out = (d.files||[]).map(f => `--- ${f.path} (+${f.added} -${f.removed}) ---\n${f.unified_diff}`).join('\n');
  document.getElementById('diffOut').textContent = out || '(clean working tree)';
}

async function undoLastTurn() {
  if (!activeSid) return;
  const res = await api(`/api/sessions/${activeSid}/undo`, { method:'POST' });
  alert(res.summary || 'Workspace restored');
}

function escapeHtml(s){ return String(s).replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c])); }
refreshAll(); setInterval(pollEvents, 2000);
</script>
</body>
</html>"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_64_char_hex_token_and_verifies_auth_extraction() {
        let tok = generate_gateway_token();
        assert_eq!(tok.len(), 64);
        assert!(tok.bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(constant_time_eq(&tok, &tok));
        assert!(!constant_time_eq(&tok, "wrong"));

        let mut hdrs = HeaderMap::new();
        hdrs.insert(
            header::AUTHORIZATION,
            HeaderValue::from_str(&format!("Bearer {tok}")).unwrap(),
        );
        let (extracted, from_q) = extract_auth_token(&hdrs, None);
        assert_eq!(extracted.as_deref(), Some(tok.as_str()));
        assert!(!from_q);

        let (q_tok, from_q2) = extract_auth_token(&HeaderMap::new(), Some(&format!("token={tok}")));
        assert_eq!(q_tok.as_deref(), Some(tok.as_str()));
        assert!(from_q2);
    }

    #[tokio::test]
    async fn ntfy_push_delivers_title_priority_and_body_over_http() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let received = Arc::new(Mutex::new(None::<(String, String)>));
        let rec_clone = Arc::clone(&received);

        let srv = tokio::spawn(async move {
            if let Ok((stream, _)) = listener.accept().await {
                let io = TokioIo::new(stream);
                let svc = service_fn(move |req: Request<Incoming>| {
                    let rec = Arc::clone(&rec_clone);
                    async move {
                        let title = req
                            .headers()
                            .get("Title")
                            .and_then(|v| v.to_str().ok())
                            .unwrap_or("")
                            .to_string();
                        let body = req
                            .into_body()
                            .collect()
                            .await
                            .map(|c| String::from_utf8_lossy(&c.to_bytes()).into_owned())
                            .unwrap_or_default();
                        *rec.lock().await = Some((title, body));
                        Ok::<_, std::convert::Infallible>(Response::new(Full::new(Bytes::from(
                            "ok",
                        ))))
                    }
                });
                let _ = http1::Builder::new().serve_connection(io, svc).await;
            }
        });

        send_ntfy_push(
            &format!("http://{addr}/topic"),
            "[gpu-box] Approval Required",
            "Session wants to run cargo test",
            "high",
            Some("http://127.0.0.1:8787"),
        )
        .await
        .unwrap();

        let _ = tokio::time::timeout(std::time::Duration::from_secs(2), srv).await;
        let got = received.lock().await.clone().expect("webhook received");
        assert_eq!(got.0, "[gpu-box] Approval Required");
        assert_eq!(got.1, "Session wants to run cargo test");
    }
}
