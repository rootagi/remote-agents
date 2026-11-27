mod common;

use common::{BrokerHandlerFn, TestDaemonHarness, TestMuxClient, python_available};
use ra_daemon::broker::constant_time_eq;
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuthMode, BrokerLlmApi, BrokerProviderRequest, ChannelKind,
    DaemonRequest, DaemonResponse, NormalizedSessionEvent, PermissionMode, StreamOpenMeta,
    WireErrorCode,
};
use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use uuid::Uuid;

fn broker_create_req(
    harness: &TestDaemonHarness,
    workspace: &std::path::Path,
    auth_mode: AuthMode,
    extra_env: Vec<(String, String)>,
) -> DaemonRequest {
    DaemonRequest::SessionCreate {
        agent_id: "mock-agent".into(),
        command: "python3".into(),
        args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
        cwd: workspace.display().to_string(),
        additional_directories: Vec::new(),
        permission_mode: PermissionMode::Ask,
        extra_env,
        protocol_preference: AcpProtocolPreference::Auto,
        requested_session_id: None,
        auth_mode,
        native_codex: false,
    }
}

async fn spawn_mock_upstream_http(
    expected_api_key: String,
    response_body: String,
) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let hits_bg = Arc::clone(&hits);

    let handle = tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            hits_bg.fetch_add(1, Ordering::Relaxed);
            let key = expected_api_key.clone();
            let body = response_body.clone();
            tokio::spawn(async move {
                let mut raw = Vec::new();
                let mut tmp = [0u8; 4096];
                let mut header_end = None;
                let mut content_len = 0usize;
                loop {
                    let n = sock.read(&mut tmp).await.unwrap_or(0);
                    if n == 0 {
                        break;
                    }
                    raw.extend_from_slice(&tmp[..n]);
                    if header_end.is_none()
                        && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let end = pos + 4;
                        header_end = Some(end);
                        let head_str = String::from_utf8_lossy(&raw[..pos]);
                        for line in head_str.lines() {
                            if let Some((k, v)) = line.split_once(':')
                                && k.trim().eq_ignore_ascii_case("content-length")
                            {
                                content_len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    if let Some(end) = header_end
                        && raw.len() >= end + content_len
                    {
                        break;
                    }
                }
                let req_str = String::from_utf8_lossy(&raw);
                let auth_ok = req_str.contains(&key);
                let (status, payload) = if auth_ok {
                    ("200 OK", body)
                } else {
                    ("401 Unauthorized", r#"{"error":"invalid key"}"#.to_string())
                };
                let resp = format!(
                    "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
                    payload.len()
                );
                let _ = sock.write_all(resp.as_bytes()).await;
                let _ = sock.flush().await;
                let _ = sock.shutdown().await;
            });
        }
    });

    (format!("http://{addr}"), hits, handle)
}

#[test]
fn constant_time_equality_handles_lengths_matches_and_mismatches() {
    assert!(constant_time_eq(b"", b""));
    assert!(constant_time_eq(b"ra-ephemeral-1234", b"ra-ephemeral-1234"));
    assert!(!constant_time_eq(
        b"ra-ephemeral-1234",
        b"ra-ephemeral-1235"
    ));
    assert!(!constant_time_eq(b"ra-short", b"ra-short-extra"));
    assert!(!constant_time_eq(b"ra-short-extra", b"ra-short"));
    assert!(!constant_time_eq(b"\x00", b"\x01"));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn model_b_end_to_end_forwards_agent_http_over_even_mux_channel_to_mock_upstream() {
    if !python_available() {
        return;
    }
    let real_secret = "sk-real-super-secret-workstation-key-9999";
    let (upstream_url, upstream_hits, upstream_task) = spawn_mock_upstream_http(
        real_secret.to_string(),
        r#"{"id":"chatcmpl-1","choices":[{"message":{"content":"model-b-reply-ok"}}]}"#.into(),
    )
    .await;

    let harness = TestDaemonHarness::start("model_b_e2e").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    // Capture incoming BrokerHttpRequest metadata inside our local workstation mux handler
    type ObservedRequests = Arc<Mutex<Vec<(u32, String, Vec<(String, String)>, Vec<u8>)>>>;
    let observed_requests: ObservedRequests = Arc::new(Mutex::new(Vec::new()));
    let observed_ref = Arc::clone(&observed_requests);
    let upstream_for_handler = upstream_url.clone();
    let secret_for_handler = real_secret.to_string();

    let handler: BrokerHandlerFn = Arc::new(move |ch, meta, body| {
        match meta {
            StreamOpenMeta::BrokerHttpRequest {
                method,
                path_and_query,
                headers,
                ..
            } => {
                // Verify even channel ID parity
                assert_eq!(ChannelKind::classify(ch), ChannelKind::DaemonBroker);
                // Verify real secret was NOT sent inside incoming daemon->workstation request!
                for (_, val) in &headers {
                    assert!(
                        !val.contains(&secret_for_handler),
                        "real key must NEVER traverse mux wire!"
                    );
                }
                observed_ref.lock().unwrap().push((
                    ch,
                    format!("{method} {path_and_query}"),
                    headers,
                    body.clone(),
                ));

                // Execute real HTTP forwarding to local mock upstream with real secret injected locally
                let target = upstream_for_handler.clone();
                let sk = secret_for_handler.clone();
                let url_parsed = target.strip_prefix("http://").unwrap().to_string();
                let path_str = path_and_query.clone();
                use std::io::{Read, Write};
                let mut stream = std::net::TcpStream::connect(&url_parsed).unwrap();
                let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
                let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
                let mut wire = format!(
                    "POST {path_str} HTTP/1.1\r\nHost: {url_parsed}\r\nAuthorization: Bearer {sk}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                )
                .into_bytes();
                wire.extend_from_slice(&body);
                stream.write_all(&wire).unwrap();
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
                let mut raw = Vec::new();
                stream.read_to_end(&mut raw).unwrap();
                if let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n") {
                    raw[pos + 4..].to_vec()
                } else {
                    raw
                }
            }
            other => panic!("unexpected stream open meta on broker handler: {other:?}"),
        }
    });

    let client =
        TestMuxClient::connect_with_broker_handler(&harness.socket_path, Some(handler)).await;

    let session_id = match client
        .request(broker_create_req(
            &harness,
            &workspace,
            AuthMode::LocalBroker,
            vec![("MOCK_CALL_BROKER_ON_PROMPT".into(), "1".into())],
        ))
        .await
        .expect("create Model B session")
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    // Register Model B broker endpoint carrying ONLY an opaque ephemeral token.
    let ephemeral_token = format!("ephem-{}", Uuid::new_v4().simple());
    let endpoints = match client
        .request(DaemonRequest::BrokerRegister {
            session_id,
            providers: vec![BrokerProviderRequest {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                ephemeral_token: ephemeral_token.clone(),
                upstream_base_url: None,
            }],
        })
        .await
        .expect("register broker")
    {
        DaemonResponse::BrokerReady { endpoints, .. } => endpoints,
        other => panic!("unexpected broker reply: {other:?}"),
    };
    assert_eq!(endpoints.len(), 1);
    assert!(endpoints[0].listen_url.starts_with("http://127.0.0.1:"));

    client
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();

    client
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "hello through broker".into(),
        })
        .await
        .unwrap();

    let events = client
        .collect_events_until(15, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;

    let combined: String = events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        combined.contains("broker_status=200") && combined.contains("model-b-reply-ok"),
        "agent should have received 200 OK via broker tunnel; got: {combined}"
    );
    assert_eq!(upstream_hits.load(Ordering::Relaxed), 1);
    assert_eq!(observed_requests.lock().unwrap().len(), 1);

    // Verify real secret never landed in SQLite database or audit log!
    let audit_raw = std::fs::read_to_string(&harness.audit_log_path).unwrap_or_default();
    assert!(
        !audit_raw.contains(real_secret),
        "secret leaked into audit.jsonl!"
    );
    let db_bytes = std::fs::read(&harness.db_path).unwrap_or_default();
    let db_lossy = String::from_utf8_lossy(&db_bytes);
    assert!(
        !db_lossy.contains(real_secret),
        "secret leaked into state.db!"
    );

    let _ = client
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    upstream_task.abort();
    harness.shutdown().await;
}

#[tokio::test]
async fn model_b_rejects_invalid_ephemeral_token_with_401_without_forwarding() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("model_b_401").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let forwarded_count = Arc::new(AtomicUsize::new(0));
    let count_ref = Arc::clone(&forwarded_count);
    let handler: BrokerHandlerFn = Arc::new(move |_, _, _| {
        count_ref.fetch_add(1, Ordering::Relaxed);
        b"should_not_forward".to_vec()
    });

    let client =
        TestMuxClient::connect_with_broker_handler(&harness.socket_path, Some(handler)).await;

    let session_id = match client
        .request(broker_create_req(
            &harness,
            &workspace,
            AuthMode::LocalBroker,
            vec![
                ("MOCK_CALL_BROKER_ON_PROMPT".into(), "1".into()),
                ("MOCK_BAD_BROKER_TOKEN".into(), "1".into()),
            ],
        ))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    client
        .request(DaemonRequest::BrokerRegister {
            session_id,
            providers: vec![BrokerProviderRequest {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                ephemeral_token: "valid-secret-token-only".into(),
                upstream_base_url: None,
            }],
        })
        .await
        .unwrap();

    client
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();

    client
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "bad token test".into(),
        })
        .await
        .unwrap();

    let events = client
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let combined: String = events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        combined.contains("broker_status=401"),
        "expected remote broker 401 on wrong token; got {combined}"
    );
    assert_eq!(forwarded_count.load(Ordering::Relaxed), 0);

    let _ = client
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
async fn model_b_broker_disconnect_returns_503_and_emits_broker_disconnected_event() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("model_b_503").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let client_ctrl = harness.connect_client().await;
    let client_obs = harness.connect_client().await;

    let session_id = match client_ctrl
        .request(broker_create_req(
            &harness,
            &workspace,
            AuthMode::LocalBroker,
            vec![("MOCK_CALL_BROKER_ON_PROMPT".into(), "1".into())],
        ))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    let endpoints = match client_ctrl
        .request(DaemonRequest::BrokerRegister {
            session_id,
            providers: vec![BrokerProviderRequest {
                provider_id: "anthropic".into(),
                api_type: BrokerLlmApi::Anthropic,
                ephemeral_token: "ephem-drop-test".into(),
                upstream_base_url: None,
            }],
        })
        .await
        .unwrap()
    {
        DaemonResponse::BrokerReady { endpoints, .. } => endpoints,
        other => panic!("unexpected broker: {other:?}"),
    };
    let listen_url = endpoints[0].listen_url.clone();

    client_ctrl
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();
    client_obs
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::ReadOnly,
        })
        .await
        .unwrap();

    // Workstation registering client abruptly disconnects!
    drop(client_ctrl);

    // Observer should observe BrokerDisconnected notice or 503 if hitting local proxy URL.
    let mut saw_disconnect_event = false;
    let deadline = tokio::time::sleep(Duration::from_secs(3));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => break,
            maybe = client_obs.next_event(250) => {
                if let Some(ev) = maybe
                    && matches!(ev.event, NormalizedSessionEvent::BrokerDisconnected { .. })
                {
                    saw_disconnect_event = true;
                    break;
                }
            }
        }
    }
    assert!(
        saw_disconnect_event,
        "expected BrokerDisconnected event on broker client drop"
    );

    // Connecting to remote broker listen URL while broker client is gone must either fail fast (ConnectionRefused) or return 503!
    let addr = listen_url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap();
    if let Ok(mut sock) = tokio::net::TcpStream::connect(addr).await {
        let _ = sock
            .write_all(
                b"POST /v1/messages HTTP/1.1\r\nHost: 127.0.0.1\r\nx-api-key: ephem-drop-test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
            )
            .await;
        let mut resp = Vec::new();
        let _ = sock.read_to_end(&mut resp).await;
        let resp_str = String::from_utf8_lossy(&resp);
        assert!(
            resp_str.is_empty() || resp_str.contains("503"),
            "unexpected non-503 response after broker disconnect: {resp_str}"
        );
    }

    let _ = listen_url;
    harness.shutdown().await;
}

#[tokio::test]
async fn non_controller_cannot_register_broker_and_requires_controller_lock() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("broker_lock").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();

    let ctrl = harness.connect_client().await;
    let obs = harness.connect_client().await;

    let session_id = match ctrl
        .request(broker_create_req(
            &harness,
            &workspace,
            AuthMode::LocalBroker,
            vec![],
        ))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    ctrl.request(DaemonRequest::SessionAttach {
        session_id,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();
    obs.request(DaemonRequest::SessionAttach {
        session_id,
        after_seq: 0,
        mode: AttachMode::ReadOnly,
    })
    .await
    .unwrap();

    let err = obs
        .request(DaemonRequest::BrokerRegister {
            session_id,
            providers: vec![BrokerProviderRequest {
                provider_id: "gemini".into(),
                api_type: BrokerLlmApi::Gemini,
                ephemeral_token: "bad-obs".into(),
                upstream_base_url: None,
            }],
        })
        .await
        .unwrap_err();
    assert_eq!(err.code, WireErrorCode::Conflict);

    // Controller registering multiple providers exposes distinct endpoints.
    let eps = match ctrl
        .request(DaemonRequest::BrokerRegister {
            session_id,
            providers: vec![
                BrokerProviderRequest {
                    provider_id: "openai".into(),
                    api_type: BrokerLlmApi::OpenAi,
                    ephemeral_token: "tok-1".into(),
                    upstream_base_url: None,
                },
                BrokerProviderRequest {
                    provider_id: "anthropic".into(),
                    api_type: BrokerLlmApi::Anthropic,
                    ephemeral_token: "tok-2".into(),
                    upstream_base_url: None,
                },
                BrokerProviderRequest {
                    provider_id: "gemini".into(),
                    api_type: BrokerLlmApi::Gemini,
                    ephemeral_token: "tok-3".into(),
                    upstream_base_url: None,
                },
            ],
        })
        .await
        .expect("register 3 providers")
    {
        DaemonResponse::BrokerReady { endpoints, .. } => endpoints,
        other => panic!("unexpected response: {other:?}"),
    };
    assert_eq!(eps.len(), 3);
    let urls: BTreeMap<_, _> = eps
        .iter()
        .map(|e| (e.provider_id.as_str(), e.listen_url.as_str()))
        .collect();
    assert_eq!(urls.len(), 3);

    let _ = ctrl
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    harness.shutdown().await;
}
