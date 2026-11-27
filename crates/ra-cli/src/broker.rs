use http::{HeaderName, HeaderValue, Method, Uri};
use http_body_util::{BodyExt, Full};
use hyper::body::Bytes;
use hyper_rustls::HttpsConnectorBuilder;
use hyper_util::client::legacy::Client;
use hyper_util::rt::TokioExecutor;
use ra_config::{SecretVault, resolve_provider_spec};
use ra_proto::{
    BrokerLlmApi, FrameType, MAX_FRAME_LEN, MAX_STREAM_CHUNK_BYTES, MuxFrame, StreamOpenMeta,
};
use secrecy::ExposeSecret;
use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::Arc;
use tokio::sync::mpsc;

/// Inbound `BrokerHttp` mux events pushed from `remote-agentsd` to `ra-cli`.
#[derive(Debug)]
pub enum BrokerStreamEvent {
    Open(StreamOpenMeta),
    Data(Vec<u8>),
    Close,
    Error(String),
}

/// SSRF allowlist policy enforced before `LocalHttpBroker` makes any outbound network call.
#[derive(Debug, Clone)]
pub enum UpstreamPolicy {
    /// Production default: strict HTTPS allowlist (`api.openai.com`, `api.anthropic.com`, `generativelanguage.googleapis.com`).
    ProductionStrict,
    /// Explicit base URL allowlist (used in tests for local loopback HTTP mock servers).
    CustomAllowlist(Vec<String>),
}

/// Per-provider target mapping held by `LocalHttpBroker`.
#[derive(Debug, Clone)]
pub struct BrokerProviderTarget {
    pub provider_id: String,
    pub api_type: BrokerLlmApi,
    pub upstream_base_url: String,
}

/// Validate that a candidate upstream URL is safe against SSRF / metadata / localhost hijacking.
pub fn validate_upstream_url(raw: &str, policy: &UpstreamPolicy) -> Result<Uri, String> {
    let uri: Uri = raw
        .parse()
        .map_err(|e| format!("invalid upstream URI `{raw}`: {e}"))?;
    let scheme = uri
        .scheme_str()
        .ok_or_else(|| "upstream URI missing scheme".to_string())?;
    let authority = uri
        .authority()
        .ok_or_else(|| "upstream URI missing authority".to_string())?;
    if authority.as_str().contains('@') {
        return Err("userinfo (`user:pass@`) is forbidden in upstream URI".into());
    }
    let host = authority.host();

    match policy {
        UpstreamPolicy::ProductionStrict => {
            if !scheme.eq_ignore_ascii_case("https") {
                return Err(format!("non-HTTPS upstream scheme `{scheme}` rejected"));
            }
            if is_forbidden_host(host) {
                return Err(format!("forbidden private/loopback/metadata host `{host}`"));
            }
            let allowed_hosts = [
                "api.openai.com",
                "api.anthropic.com",
                "generativelanguage.googleapis.com",
            ];
            if !allowed_hosts
                .iter()
                .any(|allowed| host.eq_ignore_ascii_case(allowed))
            {
                return Err(format!(
                    "upstream host `{host}` is not in the Model B provider allowlist"
                ));
            }
        }
        UpstreamPolicy::CustomAllowlist(allowed_prefixes) => {
            if !scheme.eq_ignore_ascii_case("https") && !scheme.eq_ignore_ascii_case("http") {
                return Err(format!("unsupported scheme `{scheme}`"));
            }
            let normalized = raw.trim_end_matches('/');
            let auth = authority.as_str();
            let matched = allowed_prefixes.iter().any(|p| {
                let pt = p.trim_end_matches('/');
                if pt.contains("://") {
                    normalized == pt || normalized.starts_with(&format!("{pt}/"))
                } else {
                    auth.eq_ignore_ascii_case(pt)
                }
            });
            if !matched {
                return Err(format!("upstream URI `{raw}` is not in custom allowlist"));
            }
        }
    }

    Ok(uri)
}

fn is_forbidden_host(host: &str) -> bool {
    let clean = host.trim_start_matches('[').trim_end_matches(']');
    if clean.eq_ignore_ascii_case("localhost") || clean.ends_with(".local") {
        return true;
    }
    if let Ok(ip) = clean.parse::<IpAddr>() {
        return match ip {
            IpAddr::V4(v4) => {
                v4.is_loopback()
                    || v4.is_private()
                    || v4.is_link_local()
                    || v4.is_unspecified()
                    || v4.is_multicast()
            }
            IpAddr::V6(v6) => {
                v6.is_loopback()
                    || v6.is_unspecified()
                    || v6.is_multicast()
                    || v6.is_unique_local()
                    || v6.is_unicast_link_local()
            }
        };
    }
    false
}

/// Local workstation reverse proxy bridging `BrokerHttp` mux streams to upstream LLM APIs
/// while keeping real API keys strictly in local `SecretVault` memory.
pub struct LocalHttpBroker {
    vault: Arc<dyn SecretVault>,
    targets: HashMap<String, BrokerProviderTarget>,
    policy: UpstreamPolicy,
}

impl LocalHttpBroker {
    /// Construct a production Model B broker with strict SSRF upstream allowlisting.
    #[must_use]
    pub fn new(vault: Arc<dyn SecretVault>, targets: Vec<BrokerProviderTarget>) -> Self {
        let mut map = HashMap::new();
        for t in targets {
            map.insert(t.provider_id.clone(), t);
        }
        Self {
            vault,
            targets: map,
            policy: UpstreamPolicy::ProductionStrict,
        }
    }

    /// Construct a test-scoped broker with an explicit upstream allowlist (e.g., mock HTTP servers).
    #[must_use]
    pub fn with_policy(
        vault: Arc<dyn SecretVault>,
        targets: Vec<BrokerProviderTarget>,
        policy: UpstreamPolicy,
    ) -> Self {
        let mut map = HashMap::new();
        for t in targets {
            map.insert(t.provider_id.clone(), t);
        }
        Self {
            vault,
            targets: map,
            policy,
        }
    }

    /// Run the broker loop forwarding incoming `BrokerHttp` mux requests until `rx` closes.
    pub async fn run(
        self: Arc<Self>,
        mut rx: mpsc::UnboundedReceiver<(u32, BrokerStreamEvent)>,
        mux_out_tx: mpsc::UnboundedSender<MuxFrame>,
    ) {
        struct PendingReq {
            target_provider: String,
            method: String,
            path_and_query: String,
            headers: Vec<(String, String)>,
            body: Vec<u8>,
        }

        let mut inflight: HashMap<u32, PendingReq> = HashMap::new();
        while let Some((ch, ev)) = rx.recv().await {
            match ev {
                BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                    target_provider,
                    method,
                    path_and_query,
                    headers,
                    ..
                }) => {
                    inflight.insert(
                        ch,
                        PendingReq {
                            target_provider,
                            method,
                            path_and_query,
                            headers,
                            body: Vec::new(),
                        },
                    );
                }
                BrokerStreamEvent::Data(bytes) => {
                    if let Some(req) = inflight.get_mut(&ch) {
                        if req.body.len() + bytes.len() > MAX_FRAME_LEN {
                            inflight.remove(&ch);
                            send_stream_error(
                                &mux_out_tx,
                                ch,
                                "request body exceeds max frame len",
                            );
                        } else {
                            req.body.extend_from_slice(&bytes);
                        }
                    }
                }
                BrokerStreamEvent::Close => {
                    if let Some(req) = inflight.remove(&ch) {
                        let broker = Arc::clone(&self);
                        let out = mux_out_tx.clone();
                        tokio::spawn(async move {
                            broker
                                .forward_request(
                                    ch,
                                    &req.target_provider,
                                    &req.method,
                                    &req.path_and_query,
                                    req.headers,
                                    req.body,
                                    out,
                                )
                                .await;
                        });
                    }
                }
                BrokerStreamEvent::Error(_) => {
                    inflight.remove(&ch);
                }
                BrokerStreamEvent::Open(_) => {}
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn forward_request(
        &self,
        channel_id: u32,
        target_provider: &str,
        method_str: &str,
        path_and_query: &str,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        mux_out_tx: mpsc::UnboundedSender<MuxFrame>,
    ) {
        let Some(target) = self.targets.get(target_provider) else {
            send_stream_error(
                &mux_out_tx,
                channel_id,
                &format!("unknown broker provider `{target_provider}`"),
            );
            return;
        };

        let secret_opt = match self.vault.get_secret(&target.provider_id) {
            Ok(s) => s,
            Err(err) => {
                send_stream_error(&mux_out_tx, channel_id, &format!("vault error: {err}"));
                return;
            }
        };
        let Some(secret) = secret_opt else {
            send_stream_error(
                &mux_out_tx,
                channel_id,
                &format!(
                    "no API key stored in keyring for `{}` (run `remote-agents secret set {}`)",
                    target.provider_id, target.provider_id
                ),
            );
            return;
        };

        let full_url = join_upstream_url(&target.upstream_base_url, path_and_query);
        let uri = match validate_upstream_url(&full_url, &self.policy) {
            Ok(u) => u,
            Err(reason) => {
                send_stream_error(&mux_out_tx, channel_id, &format!("SSRF blocked: {reason}"));
                return;
            }
        };

        let method = match Method::from_bytes(method_str.as_bytes()) {
            Ok(m) => m,
            Err(_) => {
                send_stream_error(&mux_out_tx, channel_id, "invalid HTTP method");
                return;
            }
        };

        let mut builder = hyper::Request::builder().method(method).uri(uri);
        for (k, v) in headers {
            if let (Ok(hn), Ok(hv)) = (
                HeaderName::from_bytes(k.as_bytes()),
                HeaderValue::from_str(&v),
            ) {
                builder = builder.header(hn, hv);
            }
        }

        // Inject real credential from local keyring only at the final outbound hop.
        match target.api_type {
            BrokerLlmApi::OpenAi => {
                if let Ok(hv) = HeaderValue::from_str(&format!("Bearer {}", secret.expose_secret()))
                {
                    builder = builder.header("authorization", hv);
                }
            }
            BrokerLlmApi::Anthropic => {
                if let Ok(hv) = HeaderValue::from_str(secret.expose_secret()) {
                    builder = builder.header("x-api-key", hv);
                }
            }
            BrokerLlmApi::Gemini => {
                if let Ok(hv) = HeaderValue::from_str(secret.expose_secret()) {
                    builder = builder.header("x-goog-api-key", hv);
                }
            }
        }

        let req = match builder.body(Full::new(Bytes::from(body))) {
            Ok(r) => r,
            Err(err) => {
                send_stream_error(
                    &mux_out_tx,
                    channel_id,
                    &format!("request build error: {err}"),
                );
                return;
            }
        };

        let https = HttpsConnectorBuilder::new()
            .with_webpki_roots()
            .https_or_http()
            .enable_http1()
            .build();
        let client: Client<_, Full<Bytes>> = Client::builder(TokioExecutor::new()).build(https);

        let mut resp = match client.request(req).await {
            Ok(r) => r,
            Err(err) => {
                send_stream_error(
                    &mux_out_tx,
                    channel_id,
                    &format!("upstream HTTP error: {err}"),
                );
                return;
            }
        };

        let status = resp.status().as_u16();
        let resp_headers: Vec<(String, String)> = resp
            .headers()
            .iter()
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_string(), val.to_string()))
            })
            .collect();

        let head_meta = StreamOpenMeta::BrokerHttpResponse {
            status,
            headers: resp_headers,
        };
        let Ok(head_frame) = MuxFrame::encode(channel_id, FrameType::StreamOpen, &head_meta) else {
            return;
        };
        if mux_out_tx.send(head_frame).is_err() {
            return;
        }

        while let Some(frame_res) = resp.body_mut().frame().await {
            match frame_res {
                Ok(frame) => {
                    if let Some(data) = frame.data_ref() {
                        for chunk in data.chunks(MAX_STREAM_CHUNK_BYTES) {
                            if let Ok(df) =
                                MuxFrame::raw(channel_id, FrameType::StreamData, chunk.to_vec())
                                && mux_out_tx.send(df).is_err()
                            {
                                return;
                            }
                        }
                    }
                }
                Err(err) => {
                    send_stream_error(
                        &mux_out_tx,
                        channel_id,
                        &format!("stream read error: {err}"),
                    );
                    return;
                }
            }
        }

        if let Ok(close_frame) = MuxFrame::raw(channel_id, FrameType::StreamClose, Vec::new()) {
            let _ = mux_out_tx.send(close_frame);
        }
    }
}

/// Derive Model B `BrokerProviderTarget` for an agent ID (falls back to OpenAI if custom).
#[must_use]
pub fn default_broker_target_for_agent(agent_id: &str) -> BrokerProviderTarget {
    let spec = resolve_provider_spec(agent_id).unwrap_or(ra_config::known_providers()[0]);
    BrokerProviderTarget {
        provider_id: spec.id.to_string(),
        api_type: spec.api_type,
        upstream_base_url: spec.default_upstream_url.to_string(),
    }
}

fn join_upstream_url(base: &str, path_and_query: &str) -> String {
    let base_trim = base.trim_end_matches('/');
    let rel = if path_and_query.starts_with('/') {
        path_and_query.to_string()
    } else {
        format!("/{path_and_query}")
    };
    if base_trim.ends_with("/v1") && (rel == "/v1" || rel.starts_with("/v1/")) {
        format!("{base_trim}{}", &rel[3..])
    } else {
        format!("{base_trim}{rel}")
    }
}

fn send_stream_error(out_tx: &mpsc::UnboundedSender<MuxFrame>, channel_id: u32, msg: &str) {
    if let Ok(frame) = MuxFrame::encode(channel_id, FrameType::StreamError, &msg.to_string()) {
        let _ = out_tx.send(frame);
    }
}
