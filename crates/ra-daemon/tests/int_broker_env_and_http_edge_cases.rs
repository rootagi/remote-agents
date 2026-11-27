use ra_daemon::broker::{
    BrokerChannelMsg, BrokerChannelTable, BrokerManager, ClientBrokerLink, dispatch_broker_frame,
};
use ra_proto::{
    BrokerLlmApi, BrokerProviderRequest, FrameType, MuxFrame, StreamOpenMeta, WireErrorCode,
};
use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

fn make_link() -> (
    ClientBrokerLink,
    mpsc::UnboundedReceiver<MuxFrame>,
    BrokerChannelTable,
) {
    let (mux_out_tx, mux_out_rx) = mpsc::unbounded_channel();
    let channels: BrokerChannelTable = Arc::new(Mutex::new(HashMap::new()));
    let link = ClientBrokerLink {
        client_id: Uuid::new_v4(),
        mux_out_tx,
        next_even_channel: Arc::new(AtomicU32::new(2)),
        channels: Arc::clone(&channels),
    };
    (link, mux_out_rx, channels)
}

async fn recv_frame_within(rx: &mut mpsc::UnboundedReceiver<MuxFrame>) -> MuxFrame {
    tokio::time::timeout(std::time::Duration::from_secs(5), rx.recv())
        .await
        .expect("timed out waiting for BrokerHttp mux frame")
        .expect("mux channel closed")
}

async fn raw_http_call(addr: &str, req: &str) -> String {
    let mut sock = TcpStream::connect(addr).await.expect("connect broker addr");
    sock.write_all(req.as_bytes()).await.unwrap();
    sock.flush().await.unwrap();
    let mut buf = Vec::new();
    let _ = tokio::time::timeout(
        std::time::Duration::from_secs(5),
        sock.read_to_end(&mut buf),
    )
    .await
    .expect("read broker response");
    String::from_utf8_lossy(&buf).into_owned()
}

#[tokio::test]
async fn broker_manager_registers_all_three_providers_and_cleans_up_per_session_or_client() {
    let mgr = BrokerManager::new();
    let sid1 = Uuid::new_v4();
    let sid2 = Uuid::new_v4();
    let (link1, _rx1, _) = make_link();
    let (link2, _rx2, _) = make_link();

    let eps1 = mgr
        .register(
            sid1,
            vec![
                BrokerProviderRequest {
                    provider_id: "openai".into(),
                    api_type: BrokerLlmApi::OpenAi,
                    ephemeral_token: "ephem-oai".into(),
                    upstream_base_url: None,
                },
                BrokerProviderRequest {
                    provider_id: "anthropic".into(),
                    api_type: BrokerLlmApi::Anthropic,
                    ephemeral_token: "ephem-ant".into(),
                    upstream_base_url: None,
                },
                BrokerProviderRequest {
                    provider_id: "gemini".into(),
                    api_type: BrokerLlmApi::Gemini,
                    ephemeral_token: "ephem-gem".into(),
                    upstream_base_url: None,
                },
            ],
            link1.clone(),
        )
        .await
        .unwrap();
    assert_eq!(eps1.len(), 3);
    assert_eq!(mgr.endpoints_for_session(sid1).await.len(), 3);

    let envs = mgr.env_vars_for_session(sid1).await;
    assert!(envs.contains(&("OPENAI_API_KEY".into(), "ephem-oai".into())));
    assert!(envs.contains(&("ANTHROPIC_API_KEY".into(), "ephem-ant".into())));
    assert!(envs.contains(&("GEMINI_API_KEY".into(), "ephem-gem".into())));
    assert!(
        envs.iter()
            .any(|(k, v)| k == "OPENAI_BASE_URL" && v.starts_with("http://127.0.0.1:"))
    );
    assert!(
        envs.iter()
            .any(|(k, v)| k == "ANTHROPIC_BASE_URL" && v.starts_with("http://127.0.0.1:"))
    );
    assert!(
        envs.iter()
            .any(|(k, v)| k == "GOOGLE_GEMINI_BASE_URL" && v.starts_with("http://127.0.0.1:"))
    );

    // Register sid2 on link2 so remove_client(link1.client_id) only removes sid1
    mgr.register(
        sid2,
        vec![BrokerProviderRequest {
            provider_id: "openai".into(),
            api_type: BrokerLlmApi::OpenAi,
            ephemeral_token: "ephem-2".into(),
            upstream_base_url: None,
        }],
        link2.clone(),
    )
    .await
    .unwrap();

    let affected = mgr.remove_client(link1.client_id).await;
    assert_eq!(affected, vec![sid1]);
    assert!(mgr.endpoints_for_session(sid1).await.is_empty());
    assert_eq!(mgr.endpoints_for_session(sid2).await.len(), 1);

    mgr.remove_session(sid2).await;
    assert!(mgr.endpoints_for_session(sid2).await.is_empty());
}

#[tokio::test]
async fn broker_empty_provider_list_is_rejected_with_invalid_request() {
    let mgr = BrokerManager::new();
    let (link, _rx, _) = make_link();
    let err = mgr
        .register(Uuid::new_v4(), vec![], link)
        .await
        .unwrap_err();
    assert_eq!(err.code, WireErrorCode::InvalidRequest);
}

#[tokio::test]
async fn broker_accepts_query_key_auth_strips_secret_headers_and_streams_sse_chunks() {
    let mgr = BrokerManager::new();
    let sid = Uuid::new_v4();
    let (link, mut mux_rx, channels) = make_link();
    let endpoints = mgr
        .register(
            sid,
            vec![BrokerProviderRequest {
                provider_id: "gemini".into(),
                api_type: BrokerLlmApi::Gemini,
                ephemeral_token: "tok-gem-xyz".into(),
                upstream_base_url: None,
            }],
            link,
        )
        .await
        .unwrap();
    let addr = endpoints[0]
        .listen_url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_string();

    let srv_addr = addr.clone();
    let client_fut = tokio::spawn(async move {
        raw_http_call(
            &srv_addr,
            "POST /v1beta/models/gemini:streamGenerateContent?alt=sse&key=tok-gem-xyz HTTP/1.1\r\n\
             Host: 127.0.0.1\r\n\
             x-goog-api-key: tok-gem-xyz\r\n\
             Authorization: Bearer wrong-place\r\n\
             X-Custom-Header: keep-me\r\n\
             Content-Length: 11\r\n\
             Connection: close\r\n\r\n\
             hello-world",
        )
        .await
    });

    // Receive BrokerHttpRequest mux frames emitted by BrokerManager
    let open_frame = recv_frame_within(&mut mux_rx).await;
    assert_eq!(open_frame.channel_id, 2);
    match open_frame.decode::<StreamOpenMeta>().unwrap() {
        StreamOpenMeta::BrokerHttpRequest {
            path_and_query,
            headers,
            target_provider,
            ..
        } => {
            assert_eq!(target_provider, "gemini");
            // `key=` query param and auth headers must all be stripped before crossing mux wire!
            assert_eq!(
                path_and_query,
                "/v1beta/models/gemini:streamGenerateContent?alt=sse"
            );
            assert!(!headers.iter().any(|(k, _)| {
                let l = k.to_ascii_lowercase();
                l == "authorization" || l == "x-api-key" || l == "x-goog-api-key"
            }));
            assert!(
                headers
                    .iter()
                    .any(|(k, v)| k == "x-custom-header" && v == "keep-me")
            );
        }
        other => panic!("unexpected open frame: {other:?}"),
    }

    let data_frame = recv_frame_within(&mut mux_rx).await;
    assert_eq!(data_frame.frame_type, FrameType::StreamData);
    assert_eq!(data_frame.payload, b"hello-world");
    let close_frame = recv_frame_within(&mut mux_rx).await;
    assert_eq!(close_frame.frame_type, FrameType::StreamClose);

    // Send response head + multi-chunk SSE + close back via dispatch_broker_frame
    assert!(
        dispatch_broker_frame(
            &channels,
            &MuxFrame::encode(
                2,
                FrameType::StreamOpen,
                &StreamOpenMeta::BrokerHttpResponse {
                    status: 200,
                    headers: vec![("content-type".into(), "text/event-stream".into())],
                },
            )
            .unwrap()
        )
        .await
    );
    assert!(
        dispatch_broker_frame(
            &channels,
            &MuxFrame::raw(2, FrameType::StreamData, b"data: chunk1\n\n".to_vec()).unwrap()
        )
        .await
    );
    assert!(
        dispatch_broker_frame(
            &channels,
            &MuxFrame::raw(2, FrameType::StreamData, b"data: chunk2\n\n".to_vec()).unwrap()
        )
        .await
    );
    assert!(
        dispatch_broker_frame(
            &channels,
            &MuxFrame::raw(2, FrameType::StreamClose, vec![]).unwrap()
        )
        .await
    );

    let http_resp = client_fut.await.unwrap();
    assert!(http_resp.starts_with("HTTP/1.1 200 OK"));
    assert!(http_resp.contains("data: chunk1"));
    assert!(http_resp.contains("data: chunk2"));
}

#[tokio::test]
async fn broker_maps_stream_error_and_early_close_to_502_and_503_responses() {
    let mgr = BrokerManager::new();
    let sid = Uuid::new_v4();
    let (link, mut mux_rx, channels) = make_link();
    let endpoints = mgr
        .register(
            sid,
            vec![BrokerProviderRequest {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                ephemeral_token: "ephem-err-test".into(),
                upstream_base_url: None,
            }],
            link,
        )
        .await
        .unwrap();
    let addr = endpoints[0]
        .listen_url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_string();

    // Case 1: StreamError -> 502 Bad Gateway
    let addr1 = addr.clone();
    let fut1 = tokio::spawn(async move {
        raw_http_call(
            &addr1,
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: bearer ephem-err-test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await
    });
    let _open = recv_frame_within(&mut mux_rx).await;
    let _data = recv_frame_within(&mut mux_rx).await;
    let _close = recv_frame_within(&mut mux_rx).await;
    dispatch_broker_frame(
        &channels,
        &MuxFrame::encode(
            2,
            FrameType::StreamError,
            &"upstream TLS failure".to_string(),
        )
        .unwrap(),
    )
    .await;
    let resp1 = fut1.await.unwrap();
    assert!(resp1.contains("502 Bad Gateway"));
    assert!(resp1.contains("upstream TLS failure"));

    // Case 2: StreamClose before ResponseHead -> 503 Service Unavailable
    let addr2 = addr.clone();
    let fut2 = tokio::spawn(async move {
        raw_http_call(
            &addr2,
            "POST /v1/responses HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer ephem-err-test\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
        )
        .await
    });
    let open2 = recv_frame_within(&mut mux_rx).await;
    let ch2 = open2.channel_id;
    assert_eq!(ch2, 4);
    let _data2 = recv_frame_within(&mut mux_rx).await;
    let _close2 = recv_frame_within(&mut mux_rx).await;
    dispatch_broker_frame(
        &channels,
        &MuxFrame::raw(ch2, FrameType::StreamClose, vec![]).unwrap(),
    )
    .await;
    let resp2 = fut2.await.unwrap();
    assert!(resp2.contains("503 Service Unavailable"));

    // Case 3: Unknown channel ID returns false cleanly
    assert!(
        !dispatch_broker_frame(
            &channels,
            &MuxFrame::raw(999, FrameType::StreamClose, vec![]).unwrap()
        )
        .await
    );

    // Reference BrokerChannelMsg variant to guarantee exhaustive coverage
    let _ = BrokerChannelMsg::Error("coverage".into());
}
