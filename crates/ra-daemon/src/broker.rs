use http::{HeaderName, HeaderValue, StatusCode};
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Bytes, Frame, Incoming};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use ra_proto::{
    BrokerEndpointInfo, BrokerLlmApi, BrokerProviderRequest, FrameType, MAX_STREAM_CHUNK_BYTES,
    MuxFrame, StreamOpenMeta, WireError, WireErrorCode,
};
use std::collections::HashMap;
use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::task::{Context, Poll};
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio::task::JoinHandle;
use uuid::Uuid;

/// Stream messages routed from the mux reader back into an open `BrokerHttp` request task.
#[derive(Debug)]
pub enum BrokerChannelMsg {
    ResponseHead {
        status: u16,
        headers: Vec<(String, String)>,
    },
    Data(Vec<u8>),
    Close,
    Error(String),
}

pub type BrokerChannelTable = Arc<Mutex<HashMap<u32, mpsc::UnboundedSender<BrokerChannelMsg>>>>;

#[derive(Clone)]
pub struct ClientBrokerLink {
    pub client_id: Uuid,
    pub mux_out_tx: mpsc::UnboundedSender<MuxFrame>,
    pub next_even_channel: Arc<AtomicU32>,
    pub channels: BrokerChannelTable,
}

impl ClientBrokerLink {
    pub fn allocate_even_channel(&self) -> u32 {
        self.next_even_channel.fetch_add(2, Ordering::Relaxed)
    }
}

struct RegisteredListener {
    client_id: Uuid,
    endpoint: BrokerEndpointInfo,
    expected_token: String,
    _task: JoinHandle<()>,
}

/// Manages Model B ephemeral loopback HTTP listeners on the remote host.
pub struct BrokerManager {
    sessions: Mutex<HashMap<Uuid, Vec<RegisteredListener>>>,
}

impl Default for BrokerManager {
    fn default() -> Self {
        Self::new()
    }
}

impl BrokerManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            sessions: Mutex::new(HashMap::new()),
        }
    }

    /// Bind ephemeral `127.0.0.1:0` HTTP listeners for `providers` under `session_id`.
    pub async fn register(
        &self,
        session_id: Uuid,
        providers: Vec<BrokerProviderRequest>,
        link: ClientBrokerLink,
    ) -> Result<Vec<BrokerEndpointInfo>, WireError> {
        if providers.is_empty() {
            return Err(WireError::new(
                WireErrorCode::InvalidRequest,
                "at least one broker provider is required",
            ));
        }

        let mut listeners = Vec::with_capacity(providers.len());
        let mut endpoints = Vec::with_capacity(providers.len());

        for prov in providers {
            if prov.ephemeral_token.trim().is_empty() {
                return Err(WireError::new(
                    WireErrorCode::InvalidRequest,
                    format!("empty ephemeral token for provider `{}`", prov.provider_id),
                ));
            }
            let tcp = TcpListener::bind("127.0.0.1:0").await.map_err(|e| {
                WireError::new(
                    WireErrorCode::Internal,
                    format!("failed binding broker loopback listener: {e}"),
                )
            })?;
            let addr = tcp.local_addr().map_err(|e| {
                WireError::new(WireErrorCode::Internal, format!("local_addr failed: {e}"))
            })?;
            let listen_url = match prov.api_type {
                BrokerLlmApi::OpenAi => format!("http://127.0.0.1:{}/v1", addr.port()),
                BrokerLlmApi::Anthropic | BrokerLlmApi::Gemini => {
                    format!("http://127.0.0.1:{}", addr.port())
                }
            };

            let ep_info = BrokerEndpointInfo {
                provider_id: prov.provider_id.clone(),
                api_type: prov.api_type,
                listen_url,
                env_var_name: prov.api_type.api_key_env().to_string(),
                base_url_env_var: prov.api_type.base_url_env().to_string(),
            };

            let expected_tok = prov.ephemeral_token.clone();
            let provider_id = prov.provider_id.clone();
            let link_clone = link.clone();

            let task = tokio::spawn(async move {
                loop {
                    let Ok((stream, _peer)) = tcp.accept().await else {
                        break;
                    };
                    let io = TokioIo::new(stream);
                    let tok = expected_tok.clone();
                    let pid = provider_id.clone();
                    let lnk = link_clone.clone();
                    tokio::spawn(async move {
                        let svc = service_fn(move |req: Request<Incoming>| {
                            let tok = tok.clone();
                            let pid = pid.clone();
                            let lnk = lnk.clone();
                            async move {
                                Ok::<_, Infallible>(
                                    handle_http_request(session_id, &pid, &tok, &lnk, req).await,
                                )
                            }
                        });
                        let _ = http1::Builder::new().serve_connection(io, svc).await;
                    });
                }
            });

            listeners.push(RegisteredListener {
                client_id: link.client_id,
                endpoint: ep_info.clone(),
                expected_token: prov.ephemeral_token,
                _task: task,
            });
            endpoints.push(ep_info);
        }

        let mut guard = self.sessions.lock().await;
        if let Some(old) = guard.insert(session_id, listeners) {
            for item in old {
                item._task.abort();
            }
        }
        Ok(endpoints)
    }

    /// Build child environment variables (`OPENAI_BASE_URL` + ephemeral `OPENAI_API_KEY`, etc.).
    pub async fn env_vars_for_session(&self, session_id: Uuid) -> Vec<(String, String)> {
        let guard = self.sessions.lock().await;
        let Some(list) = guard.get(&session_id) else {
            return Vec::new();
        };
        let mut out = Vec::new();
        for item in list {
            out.push((
                item.endpoint.base_url_env_var.clone(),
                item.endpoint.listen_url.clone(),
            ));
            out.push((
                item.endpoint.env_var_name.clone(),
                item.expected_token.clone(),
            ));
        }
        out
    }

    /// Return bound `BrokerEndpointInfo` list for `session_id` (used for ACP `providers/set`).
    pub async fn endpoints_for_session(&self, session_id: Uuid) -> Vec<BrokerEndpointInfo> {
        let guard = self.sessions.lock().await;
        guard
            .get(&session_id)
            .map(|list| list.iter().map(|l| l.endpoint.clone()).collect())
            .unwrap_or_default()
    }

    /// Stop all broker listeners owned by `session_id`.
    pub async fn remove_session(&self, session_id: Uuid) {
        if let Some(items) = self.sessions.lock().await.remove(&session_id) {
            for item in items {
                item._task.abort();
            }
        }
    }

    /// Clean up all listeners owned by a disconnecting `client_id` and return affected session IDs.
    pub async fn remove_client(&self, client_id: Uuid) -> Vec<Uuid> {
        let mut guard = self.sessions.lock().await;
        let mut affected = Vec::new();
        guard.retain(|sid, items| {
            let has_client = items.iter().any(|l| l.client_id == client_id);
            if has_client {
                affected.push(*sid);
                for item in items.iter() {
                    item._task.abort();
                }
                false
            } else {
                true
            }
        });
        affected
    }
}

type BoxBody = http_body_util::combinators::BoxBody<Bytes, Infallible>;

fn full_error_response(status: StatusCode, msg: &str) -> Response<BoxBody> {
    let body = serde_json::json!({ "error": msg }).to_string();
    Response::builder()
        .status(status)
        .header("content-type", "application/json")
        .body(Full::new(Bytes::from(body)).boxed())
        .expect("valid response")
}

async fn handle_http_request(
    session_id: Uuid,
    provider_id: &str,
    expected_token: &str,
    link: &ClientBrokerLink,
    req: Request<Incoming>,
) -> Response<BoxBody> {
    if !validate_ephemeral_token(&req, expected_token) {
        return full_error_response(
            StatusCode::UNAUTHORIZED,
            "invalid or missing broker ephemeral token",
        );
    }

    let method = req.method().as_str().to_string();
    let path_and_query = strip_query_key_param(
        req.uri()
            .path_and_query()
            .map(|pq| pq.as_str())
            .unwrap_or("/"),
    );

    let mut headers = Vec::new();
    for (name, val) in req.headers() {
        let lower = name.as_str().to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "authorization"
                | "x-api-key"
                | "x-goog-api-key"
                | "host"
                | "content-length"
                | "connection"
                | "transfer-encoding"
        ) {
            continue;
        }
        if let Ok(v) = val.to_str() {
            headers.push((name.as_str().to_string(), v.to_string()));
        }
    }

    let body_bytes = match req.into_body().collect().await {
        Ok(collected) => collected.to_bytes(),
        Err(err) => {
            return full_error_response(
                StatusCode::BAD_REQUEST,
                &format!("failed reading HTTP request body: {err}"),
            );
        }
    };

    let ch = link.allocate_even_channel();
    let (resp_tx, mut resp_rx) = mpsc::unbounded_channel::<BrokerChannelMsg>();
    link.channels.lock().await.insert(ch, resp_tx);

    let open_meta = StreamOpenMeta::BrokerHttpRequest {
        session_id,
        target_provider: provider_id.to_string(),
        method,
        path_and_query,
        headers,
    };
    let Ok(open_frame) = MuxFrame::encode(ch, FrameType::StreamOpen, &open_meta) else {
        link.channels.lock().await.remove(&ch);
        return full_error_response(StatusCode::INTERNAL_SERVER_ERROR, "mux encode error");
    };
    if link.mux_out_tx.send(open_frame).is_err() {
        link.channels.lock().await.remove(&ch);
        return full_error_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "local Model B broker disconnected",
        );
    }

    for chunk in body_bytes.chunks(MAX_STREAM_CHUNK_BYTES) {
        if let Ok(df) = MuxFrame::raw(ch, FrameType::StreamData, chunk.to_vec())
            && link.mux_out_tx.send(df).is_err()
        {
            link.channels.lock().await.remove(&ch);
            return full_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "local Model B broker disconnected mid-request",
            );
        }
    }
    if let Ok(cf) = MuxFrame::raw(ch, FrameType::StreamClose, Vec::new()) {
        let _ = link.mux_out_tx.send(cf);
    }

    // Wait for response head from local workstation broker.
    let (status_u16, resp_headers) = match resp_rx.recv().await {
        Some(BrokerChannelMsg::ResponseHead { status, headers }) => (status, headers),
        Some(BrokerChannelMsg::Error(msg)) => {
            link.channels.lock().await.remove(&ch);
            return full_error_response(StatusCode::BAD_GATEWAY, &msg);
        }
        Some(BrokerChannelMsg::Close) | None => {
            link.channels.lock().await.remove(&ch);
            return full_error_response(
                StatusCode::SERVICE_UNAVAILABLE,
                "local Model B broker closed stream before responding",
            );
        }
        Some(BrokerChannelMsg::Data(_)) => {
            link.channels.lock().await.remove(&ch);
            return full_error_response(
                StatusCode::BAD_GATEWAY,
                "protocol violation: response data before response head",
            );
        }
    };

    let (body_tx, body_rx) = mpsc::unbounded_channel::<Result<Frame<Bytes>, Infallible>>();
    let channels_cleanup = Arc::clone(&link.channels);
    tokio::spawn(async move {
        while let Some(msg) = resp_rx.recv().await {
            match msg {
                BrokerChannelMsg::Data(bytes) => {
                    if !bytes.is_empty()
                        && body_tx.send(Ok(Frame::data(Bytes::from(bytes)))).is_err()
                    {
                        break;
                    }
                }
                BrokerChannelMsg::Close | BrokerChannelMsg::Error(_) => break,
                BrokerChannelMsg::ResponseHead { .. } => {}
            }
        }
        channels_cleanup.lock().await.remove(&ch);
    });

    let status = StatusCode::from_u16(status_u16).unwrap_or(StatusCode::BAD_GATEWAY);
    let mut builder = Response::builder().status(status);
    for (k, v) in resp_headers {
        let lower = k.to_ascii_lowercase();
        if matches!(
            lower.as_str(),
            "transfer-encoding" | "connection" | "content-length"
        ) {
            continue;
        }
        if let (Ok(hn), Ok(hv)) = (
            HeaderName::from_bytes(k.as_bytes()),
            HeaderValue::from_str(&v),
        ) {
            builder = builder.header(hn, hv);
        }
    }

    let stream = ReceiverBodyStream { rx: body_rx };
    builder
        .body(StreamBody::new(stream).boxed())
        .unwrap_or_else(|_| full_error_response(StatusCode::BAD_GATEWAY, "invalid headers"))
}

struct ReceiverBodyStream {
    rx: mpsc::UnboundedReceiver<Result<Frame<Bytes>, Infallible>>,
}

impl futures::Stream for ReceiverBodyStream {
    type Item = Result<Frame<Bytes>, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.rx.poll_recv(cx)
    }
}

fn validate_ephemeral_token(req: &Request<Incoming>, expected: &str) -> bool {
    if let Some(auth) = req
        .headers()
        .get("authorization")
        .and_then(|v| v.to_str().ok())
    {
        let token = auth
            .strip_prefix("Bearer ")
            .or_else(|| auth.strip_prefix("bearer "))
            .unwrap_or(auth);
        if constant_time_eq(token.as_bytes(), expected.as_bytes()) {
            return true;
        }
    }
    for h in ["x-api-key", "x-goog-api-key"] {
        if let Some(val) = req.headers().get(h).and_then(|v| v.to_str().ok())
            && constant_time_eq(val.as_bytes(), expected.as_bytes())
        {
            return true;
        }
    }
    if let Some(query) = req.uri().query() {
        for pair in query.split('&') {
            if let Some(val) = pair.strip_prefix("key=")
                && constant_time_eq(val.as_bytes(), expected.as_bytes())
            {
                return true;
            }
        }
    }
    false
}

fn strip_query_key_param(pq: &str) -> String {
    let Some((path, query)) = pq.split_once('?') else {
        return pq.to_string();
    };
    let kept: Vec<&str> = query
        .split('&')
        .filter(|p| !p.is_empty() && !p.starts_with("key="))
        .collect();
    if kept.is_empty() {
        path.to_string()
    } else {
        format!("{path}?{}", kept.join("&"))
    }
}

/// Constant-time byte slice equality to prevent timing leaks on ephemeral tokens.
#[must_use]
pub fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    let max_len = a.len().max(b.len());
    let mut diff = a.len() ^ b.len();
    for i in 0..max_len {
        let lhs = *a.get(i).unwrap_or(&0);
        let rhs = *b.get(i).unwrap_or(&0);
        diff |= usize::from(lhs ^ rhs);
    }
    diff == 0
}

// Keep unused oneshot import clean if needed, or expose dispatch helper for server.rs:
pub async fn dispatch_broker_frame(
    channels: &BrokerChannelTable,
    frame: &ra_proto::MuxFrame,
) -> bool {
    let tx_opt = channels.lock().await.get(&frame.channel_id).cloned();
    let Some(tx) = tx_opt else {
        return false;
    };
    match frame.frame_type {
        FrameType::StreamOpen => {
            if let Ok(StreamOpenMeta::BrokerHttpResponse { status, headers }) = frame.decode() {
                let _ = tx.send(BrokerChannelMsg::ResponseHead { status, headers });
                return true;
            }
        }
        FrameType::StreamData => {
            let _ = tx.send(BrokerChannelMsg::Data(frame.payload.clone()));
            return true;
        }
        FrameType::StreamClose => {
            let _ = tx.send(BrokerChannelMsg::Close);
            return true;
        }
        FrameType::StreamError => {
            let msg = frame
                .decode::<String>()
                .unwrap_or_else(|_| String::from_utf8_lossy(&frame.payload).into_owned());
            let _ = tx.send(BrokerChannelMsg::Error(msg));
            return true;
        }
        _ => {}
    }
    false
}

#[allow(dead_code)]
fn _use_oneshot(_: oneshot::Sender<()>) {}
