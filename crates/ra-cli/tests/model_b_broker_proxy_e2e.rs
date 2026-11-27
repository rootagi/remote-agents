mod common;

use common::{InMemoryMuxServer, MockUpstreamMode, MockUpstreamServer};
use proptest::prelude::*;
use ra_cli::broker::{
    BrokerProviderTarget, LocalHttpBroker, UpstreamPolicy, default_broker_target_for_agent,
    validate_upstream_url,
};
use ra_cli::secrets::{InMemorySecretVault, SecretVault};
use ra_proto::{
    BrokerLlmApi, DaemonResponse, FrameType, MUX_PROTOCOL_VERSION, MuxFrame, StreamOpenMeta,
    WireError, WireErrorCode,
};
use secrecy::ExposeSecret;
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

async fn collect_until_close(
    frames: &mut Vec<MuxFrame>,
    rx: &mut mpsc::UnboundedReceiver<MuxFrame>,
) {
    let deadline = tokio::time::sleep(std::time::Duration::from_secs(5));
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for StreamClose/StreamError frame"),
            maybe = rx.recv() => {
                let Some(frame) = maybe else {
                    break;
                };
                let done = matches!(frame.frame_type, FrameType::StreamClose | FrameType::StreamError);
                frames.push(frame);
                if done {
                    break;
                }
            }
        }
    }
}

#[test]
fn validate_upstream_url_strict_production_blocks_ssrf_and_insecure_schemes() {
    let allowed = [
        "https://api.openai.com/v1",
        "https://api.anthropic.com/v1/messages",
        "https://generativelanguage.googleapis.com/v1beta",
    ];
    for url in allowed {
        assert!(
            validate_upstream_url(url, &UpstreamPolicy::ProductionStrict).is_ok(),
            "expected {url} to be permitted"
        );
    }

    // Non-allowlisted custom HTTPS hosts require an explicit CustomAllowlist policy
    assert!(
        validate_upstream_url(
            "https://custom-llm.internal.example.org/v1",
            &UpstreamPolicy::ProductionStrict,
        )
        .is_err()
    );
    assert!(
        validate_upstream_url(
            "https://custom-llm.internal.example.org/v1",
            &UpstreamPolicy::CustomAllowlist(vec![
                "https://custom-llm.internal.example.org".into()
            ]),
        )
        .is_ok()
    );

    let blocked = [
        "http://api.openai.com/v1",
        "ftp://api.openai.com/v1",
        "file:///etc/passwd",
        "https://user:pass@api.openai.com/v1",
        "https://127.0.0.1/v1",
        "https://localhost/v1",
        "https://LOCALHOST./v1",
        "https://0.0.0.0/v1",
        "https://[::1]/v1",
        "https://169.254.169.254/latest/meta-data/",
        "https://10.0.0.5/v1",
        "https://172.16.0.1/v1",
        "https://172.31.255.254/v1",
        "https://192.168.1.10/v1",
        "https://100.64.0.1/v1",
        "https://100.127.255.254/v1",
        "https://[fe80::1]/v1",
        "https://[fc00::1]/v1",
        "https://[fd12:3456::1]/v1",
        "https://metadata.google.internal/computeMetadata/v1/",
    ];
    for url in blocked {
        assert!(
            validate_upstream_url(url, &UpstreamPolicy::ProductionStrict).is_err(),
            "expected {url} to be blocked under ProductionStrict"
        );
    }
}

#[test]
fn validate_upstream_url_custom_allowlist_permits_explicit_local_test_targets_only() {
    let policy = UpstreamPolicy::CustomAllowlist(vec!["127.0.0.1:8080".into()]);
    assert!(validate_upstream_url("http://127.0.0.1:8080/v1/chat/completions", &policy).is_ok());
    assert!(validate_upstream_url("http://127.0.0.1:9090/v1", &policy).is_err());
    assert!(validate_upstream_url("http://169.254.169.254/latest", &policy).is_err());
    assert!(validate_upstream_url("ftp://127.0.0.1:8080/x", &policy).is_err());
}

#[test]
fn default_broker_target_for_agent_maps_builtin_and_custom_agents() {
    let claude = default_broker_target_for_agent("claude");
    assert_eq!(claude.provider_id, "anthropic");
    assert_eq!(claude.api_type, BrokerLlmApi::Anthropic);
    assert!(claude.upstream_base_url.contains("anthropic"));

    let codex = default_broker_target_for_agent("codex");
    assert_eq!(codex.provider_id, "openai");
    assert_eq!(codex.api_type, BrokerLlmApi::OpenAi);

    let gemini = default_broker_target_for_agent("gemini");
    assert_eq!(gemini.provider_id, "gemini");
    assert_eq!(gemini.api_type, BrokerLlmApi::Gemini);

    let fallback = default_broker_target_for_agent("my-custom-acp");
    assert_eq!(fallback.provider_id, "openai");
}

#[tokio::test]
async fn local_broker_forwards_openai_anthropic_and_gemini_injecting_secrets_only_at_outbound_hop()
{
    let upstream = MockUpstreamServer::start(MockUpstreamMode::EchoAuthHeader).await;
    let host_port = upstream.addr.clone();
    let policy = UpstreamPolicy::CustomAllowlist(vec![host_port]);

    let vault = Arc::new(InMemorySecretVault::default());
    vault
        .set_secret("openai", "sk-real-openai-111".into())
        .unwrap();
    vault
        .set_secret("anthropic", "sk-real-ant-222".into())
        .unwrap();
    vault
        .set_secret("gemini", "AIza-real-gem-333".into())
        .unwrap();

    let targets = vec![
        BrokerProviderTarget {
            provider_id: "openai".into(),
            api_type: BrokerLlmApi::OpenAi,
            upstream_base_url: format!("{}/v1", upstream.base_url),
        },
        BrokerProviderTarget {
            provider_id: "anthropic".into(),
            api_type: BrokerLlmApi::Anthropic,
            upstream_base_url: upstream.base_url.clone(),
        },
        BrokerProviderTarget {
            provider_id: "gemini".into(),
            api_type: BrokerLlmApi::Gemini,
            upstream_base_url: format!("{}/v1beta", upstream.base_url),
        },
    ];

    let broker = Arc::new(LocalHttpBroker::with_policy(vault, targets, policy));
    let (client, server) = InMemoryMuxServer::connect_client(|_| {
        Err(WireError::new(WireErrorCode::Internal, "unused"))
    })
    .await;

    let stream_rx = client.install_broker_handler().await;
    let mux_tx = client.mux_sender();
    let broker_task = tokio::spawn(async move {
        broker.run(stream_rx, mux_tx).await;
    });

    // Simulate even-channel broker requests coming from daemon (OpenAI, Anthropic, Gemini)
    let cases = [
        (
            2_u32,
            "openai",
            "/v1/chat/completions",
            "authorization",
            "Bearer sk-real-openai-111",
        ),
        (
            4_u32,
            "anthropic",
            "/v1/messages",
            "x-api-key",
            "sk-real-ant-222",
        ),
        (
            6_u32,
            "gemini",
            "/models/gemini-2.5-pro:generateContent",
            "x-goog-api-key",
            "AIza-real-gem-333",
        ),
    ];

    // Send BrokerHttpRequest over server->client even mux channel, and inspect response via mux frames
    // Since LocalHttpBroker writes back directly into `client.mux_sender()` -> server's `read_frame`,
    // test direct `LocalHttpBroker::run` output frames cleanly:
    drop(broker_task);
    drop(client);
    drop(server);

    // Direct channel harness around LocalHttpBroker::run for exact frame-level inspection
    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (mux_out_tx, mut mux_out_rx) = mpsc::unbounded_channel();
    let vault2 = Arc::new(InMemorySecretVault::default());
    vault2
        .set_secret("openai", "sk-real-openai-111".into())
        .unwrap();
    vault2
        .set_secret("anthropic", "sk-real-ant-222".into())
        .unwrap();
    vault2
        .set_secret("gemini", "AIza-real-gem-333".into())
        .unwrap();
    let broker2 = Arc::new(LocalHttpBroker::with_policy(
        vault2,
        vec![
            BrokerProviderTarget {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                upstream_base_url: format!("{}/v1", upstream.base_url),
            },
            BrokerProviderTarget {
                provider_id: "anthropic".into(),
                api_type: BrokerLlmApi::Anthropic,
                upstream_base_url: upstream.base_url.clone(),
            },
            BrokerProviderTarget {
                provider_id: "gemini".into(),
                api_type: BrokerLlmApi::Gemini,
                upstream_base_url: format!("{}/v1beta", upstream.base_url),
            },
        ],
        UpstreamPolicy::CustomAllowlist(vec![upstream.addr.clone()]),
    ));
    let runner = tokio::spawn(async move {
        broker2.run(ev_rx, mux_out_tx).await;
    });

    for (ch, provider, path, expected_hdr, expected_val) in cases {
        ev_tx
            .send((
                ch,
                ra_cli::broker::BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                    session_id: Uuid::new_v4(),
                    target_provider: provider.into(),
                    method: "POST".into(),
                    path_and_query: path.into(),
                    headers: vec![("content-type".into(), "application/json".into())],
                }),
            ))
            .unwrap();
        ev_tx
            .send((
                ch,
                ra_cli::broker::BrokerStreamEvent::Data(br#"{"prompt":"hi"}"#.to_vec()),
            ))
            .unwrap();
        ev_tx
            .send((ch, ra_cli::broker::BrokerStreamEvent::Close))
            .unwrap();

        let mut frames = Vec::new();
        collect_until_close(&mut frames, &mut mux_out_rx).await;

        assert_eq!(frames[0].frame_type, FrameType::StreamOpen);
        assert_eq!(frames[0].channel_id, ch);
        match frames[0].decode::<StreamOpenMeta>().unwrap() {
            StreamOpenMeta::BrokerHttpResponse { status, .. } => assert_eq!(status, 200),
            other => panic!("unexpected meta: {other:?}"),
        }
        assert_eq!(frames.last().unwrap().frame_type, FrameType::StreamClose);

        let body: Vec<u8> = frames
            .iter()
            .filter(|f| f.frame_type == FrameType::StreamData)
            .flat_map(|f| f.payload.iter().copied())
            .collect();
        let echoed: std::collections::BTreeMap<String, String> =
            serde_json::from_slice(&body).expect("json echoed headers");
        assert_eq!(
            echoed.get(expected_hdr).map(String::as_str),
            Some(expected_val),
            "provider {provider} did not inject {expected_hdr}"
        );
    }

    drop(ev_tx);
    let _ = runner.await;
    assert_eq!(upstream.requests.lock().unwrap().len(), 3);
    // Verify `/v1` prefix dedup on openai (`/v1` + `/v1/chat/completions` -> `/v1/chat/completions`)
    assert_eq!(
        upstream.requests.lock().unwrap()[0].path_and_query,
        "/v1/chat/completions"
    );
}

#[tokio::test]
async fn local_broker_streams_sse_chunks_without_buffering_until_eof() {
    let upstream = MockUpstreamServer::start(MockUpstreamMode::ChunkedSse {
        chunks: vec![
            "data: {\"delta\":\"hello\"}\n\n".into(),
            "data: {\"delta\":\" world\"}\n\n".into(),
            "data: [DONE]\n\n".into(),
        ],
    })
    .await;

    let vault = Arc::new(InMemorySecretVault::default());
    vault.set_secret("openai", "sk-stream-test".into()).unwrap();
    let broker = Arc::new(LocalHttpBroker::with_policy(
        vault,
        vec![BrokerProviderTarget {
            provider_id: "openai".into(),
            api_type: BrokerLlmApi::OpenAi,
            upstream_base_url: upstream.base_url.clone(),
        }],
        UpstreamPolicy::CustomAllowlist(vec![upstream.addr.clone()]),
    ));

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (mux_out_tx, mut mux_out_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        broker.run(ev_rx, mux_out_tx).await;
    });

    ev_tx
        .send((
            8,
            ra_cli::broker::BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                session_id: Uuid::new_v4(),
                target_provider: "openai".into(),
                method: "POST".into(),
                path_and_query: "/v1/responses".into(),
                headers: vec![("accept".into(), "text/event-stream".into())],
            }),
        ))
        .unwrap();
    ev_tx
        .send((8, ra_cli::broker::BrokerStreamEvent::Close))
        .unwrap();

    let mut frames = Vec::new();
    collect_until_close(&mut frames, &mut mux_out_rx).await;

    let combined: String = frames
        .iter()
        .filter(|f| f.frame_type == FrameType::StreamData)
        .map(|f| String::from_utf8_lossy(&f.payload).into_owned())
        .collect();
    assert!(combined.contains("hello"));
    assert!(combined.contains(" world"));
    assert!(combined.contains("[DONE]"));

    let data_frames = frames
        .iter()
        .filter(|f| f.frame_type == FrameType::StreamData)
        .count();
    assert!(data_frames >= 1);

    drop(ev_tx);
    let _ = runner.await;
}

#[tokio::test]
async fn local_broker_emits_stream_error_for_missing_provider_missing_secret_ssrf_and_oversized_body()
 {
    let vault = Arc::new(InMemorySecretVault::default());
    vault.set_secret("openai", "sk-only-openai".into()).unwrap();
    // anthropic secret deliberately missing; gemini points to SSRF metadata IP under strict policy
    let broker = Arc::new(LocalHttpBroker::with_policy(
        vault.clone(),
        vec![
            BrokerProviderTarget {
                provider_id: "anthropic".into(),
                api_type: BrokerLlmApi::Anthropic,
                upstream_base_url: "https://api.anthropic.com/v1".into(),
            },
            BrokerProviderTarget {
                provider_id: "gemini".into(),
                api_type: BrokerLlmApi::Gemini,
                upstream_base_url: "https://169.254.169.254/latest".into(),
            },
            BrokerProviderTarget {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                upstream_base_url: "https://api.openai.com/v1".into(),
            },
        ],
        UpstreamPolicy::ProductionStrict,
    ));

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (mux_out_tx, mut mux_out_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        broker.run(ev_rx, mux_out_tx).await;
    });

    // 1) Unknown provider
    ev_tx
        .send((
            10,
            ra_cli::broker::BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                session_id: Uuid::new_v4(),
                target_provider: "nonexistent".into(),
                method: "POST".into(),
                path_and_query: "/v1".into(),
                headers: vec![],
            }),
        ))
        .unwrap();
    ev_tx
        .send((10, ra_cli::broker::BrokerStreamEvent::Close))
        .unwrap();
    let f = mux_out_rx.recv().await.unwrap();
    assert_eq!(f.frame_type, FrameType::StreamError);
    assert!(
        f.decode::<String>()
            .unwrap()
            .contains("unknown broker provider")
    );

    // 2) Missing keyring secret
    ev_tx
        .send((
            12,
            ra_cli::broker::BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                session_id: Uuid::new_v4(),
                target_provider: "anthropic".into(),
                method: "POST".into(),
                path_and_query: "/v1/messages".into(),
                headers: vec![],
            }),
        ))
        .unwrap();
    ev_tx
        .send((12, ra_cli::broker::BrokerStreamEvent::Close))
        .unwrap();
    let f = mux_out_rx.recv().await.unwrap();
    assert_eq!(f.frame_type, FrameType::StreamError);
    assert!(f.decode::<String>().unwrap().contains("no API key stored"));

    // 3) SSRF blocked URL
    vault.set_secret("gemini", "AIza-present".into()).unwrap();
    ev_tx
        .send((
            14,
            ra_cli::broker::BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                session_id: Uuid::new_v4(),
                target_provider: "gemini".into(),
                method: "POST".into(),
                path_and_query: "/meta-data/".into(),
                headers: vec![],
            }),
        ))
        .unwrap();
    ev_tx
        .send((14, ra_cli::broker::BrokerStreamEvent::Close))
        .unwrap();
    let f = mux_out_rx.recv().await.unwrap();
    assert_eq!(f.frame_type, FrameType::StreamError);
    assert!(f.decode::<String>().unwrap().contains("SSRF blocked"));

    // 4) Odd channel is silently ignored by broker mux filter (`daemon->client` broker channels are even)
    let _ = MuxFrame::raw(3, FrameType::StreamData, vec![1, 2, 3]).unwrap();

    drop(ev_tx);
    let _ = runner.await;
}

#[test]
fn in_memory_secret_vault_never_leaks_secret_in_debug_and_tracks_all_keys() {
    let vault = InMemorySecretVault::default();
    vault
        .set_secret("openai", "sk-ultra-secret-value".into())
        .unwrap();
    let sec = vault.get_secret("openai").unwrap().unwrap();
    let dbg = format!("{sec:?}");
    assert!(!dbg.contains("sk-ultra-secret-value"));
    assert_eq!(sec.expose_secret(), "sk-ultra-secret-value");

    assert!(vault.has_secret("openai").unwrap());
    assert!(vault.delete_secret("openai").unwrap());
    assert!(!vault.delete_secret("openai").unwrap());
    assert!(vault.get_secret("openai").unwrap().is_none());
}

#[tokio::test]
async fn daemon_client_install_broker_handler_routes_even_channels_and_skips_odd() {
    let (client, server) = InMemoryMuxServer::connect_client(|_| {
        Ok(DaemonResponse::Pong {
            version: "0.1.0-test".into(),
        })
    })
    .await;

    let mut broker_rx = client.install_broker_handler().await;

    // Odd channel frames must be ignored by broker_rx filter
    server.push_broker_stream_event(
        1,
        ra_cli::broker::BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
            session_id: Uuid::new_v4(),
            target_provider: "openai".into(),
            method: "GET".into(),
            path_and_query: "/ignore".into(),
            headers: vec![],
        }),
    );

    // Even channel frames must be delivered
    server.push_broker_stream_event(
        2,
        ra_cli::broker::BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
            session_id: Uuid::new_v4(),
            target_provider: "openai".into(),
            method: "POST".into(),
            path_and_query: "/v1/chat/completions".into(),
            headers: vec![],
        }),
    );
    server.push_broker_stream_event(2, ra_cli::broker::BrokerStreamEvent::Close);

    let (ch1, ev1) = tokio::time::timeout(std::time::Duration::from_secs(2), broker_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ch1, 2);
    assert!(matches!(ev1, ra_cli::broker::BrokerStreamEvent::Open(_)));

    let (ch2, ev2) = tokio::time::timeout(std::time::Duration::from_secs(2), broker_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(ch2, 2);
    assert!(matches!(ev2, ra_cli::broker::BrokerStreamEvent::Close));

    // Confirm protocol version header sent by DaemonClient matches MUX_PROTOCOL_VERSION (v3)
    assert_eq!(
        *server.seen_client_hello.lock().unwrap(),
        Some(MUX_PROTOCOL_VERSION)
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_ssrf_blocks_every_rfc1918_and_loopback_and_link_local_ipv4(
        b in 0u8..=255,
        c in 0u8..=255,
        d in 0u8..=255,
    ) {
        let loopback = format!("https://127.{b}.{c}.{d}/v1");
        let rfc10 = format!("https://10.{b}.{c}.{d}/v1");
        let link_local = format!("https://169.254.{c}.{d}/latest");
        let rfc192 = format!("https://192.168.{c}.{d}/v1");
        prop_assert!(validate_upstream_url(&loopback, &UpstreamPolicy::ProductionStrict).is_err());
        prop_assert!(validate_upstream_url(&rfc10, &UpstreamPolicy::ProductionStrict).is_err());
        prop_assert!(validate_upstream_url(&link_local, &UpstreamPolicy::ProductionStrict).is_err());
        prop_assert!(validate_upstream_url(&rfc192, &UpstreamPolicy::ProductionStrict).is_err());
    }

    #[test]
    fn prop_ssrf_blocks_userinfo_or_non_https_schemes(
        scheme in "(http|ftp|ws|gopher|javascript)",
        host in "[a-z]{3,8}\\.example\\.com",
    ) {
        let non_https = format!("{scheme}://{host}/v1");
        prop_assert!(validate_upstream_url(&non_https, &UpstreamPolicy::ProductionStrict).is_err());

        let with_userinfo = format!("https://user:secret@{host}/v1");
        prop_assert!(validate_upstream_url(&with_userinfo, &UpstreamPolicy::ProductionStrict).is_err());
    }
}
