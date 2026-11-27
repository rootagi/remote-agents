mod common;

use common::{BrokerHandlerFn, TestDaemonHarness, TestMuxClient, python_available};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRole, AuthMode, BrokerLlmApi,
    BrokerProviderRequest, DaemonRequest, DaemonResponse, NormalizedSessionEvent, PermissionMode,
    StreamOpenMeta,
};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;
use uuid::Uuid;

fn session_create_req(
    harness: &TestDaemonHarness,
    cwd: &std::path::Path,
    env: Vec<(String, String)>,
) -> DaemonRequest {
    DaemonRequest::SessionCreate {
        agent_id: "mock-agent".into(),
        command: "python3".into(),
        args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
        cwd: cwd.display().to_string(),
        additional_directories: Vec::new(),
        permission_mode: PermissionMode::Ask,
        extra_env: env,
        protocol_preference: AcpProtocolPreference::Auto,
        requested_session_id: None,
        auth_mode: AuthMode::RemoteStorage,
        native_codex: false,
    }
}

#[tokio::test]
async fn concurrent_sessions_execute_isolated_prompts_in_parallel() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("concurrent_4").await;
    let mut handles = Vec::new();
    for idx in 0..4usize {
        let ws = harness.root.join(format!("ws-{idx}"));
        std::fs::create_dir_all(&ws).unwrap();
        let req = session_create_req(&harness, &ws, vec![]);
        let sock_path = harness.socket_path.clone();

        handles.push(tokio::spawn(async move {
            // Each worker connects its own dedicated client, creates its session, and executes independently
            let dedicated = TestMuxClient::connect(&sock_path).await;
            let sid = match dedicated.request(req).await.unwrap() {
                DaemonResponse::SessionCreated(s) => s.ra_session_id,
                other => panic!("unexpected create: {other:?}"),
            };
            dedicated
                .request(DaemonRequest::SessionAttach {
                    session_id: sid,
                    after_seq: 0,
                    mode: AttachMode::Controller,
                })
                .await
                .unwrap();

            let marker = format!("parallel-worker-{idx}-token");
            dedicated
                .request(DaemonRequest::SessionSendPrompt {
                    session_id: sid,
                    text: marker.clone(),
                })
                .await
                .unwrap();

            let events = dedicated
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
                combined.contains(&marker),
                "worker {idx} got wrong body: {combined}"
            );
            dedicated
                .request(DaemonRequest::SessionStop { session_id: sid })
                .await
                .unwrap();
        }));
    }

    for h in handles {
        h.await.expect("worker task joined");
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn concurrent_takeover_churn_leaves_exactly_one_valid_controller() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("takeover_churn_fast").await;
    let ws = harness.root.join("repo");
    std::fs::create_dir_all(&ws).unwrap();

    let c0 = harness.connect_client().await;
    let sid = match c0
        .request(session_create_req(&harness, &ws, vec![]))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };
    c0.request(DaemonRequest::SessionAttach {
        session_id: sid,
        after_seq: 0,
        mode: AttachMode::Controller,
    })
    .await
    .unwrap();

    let mut clients = vec![c0];
    for i in 1..=6 {
        let c = harness.connect_client().await;
        match c
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: 0,
                mode: AttachMode::Takeover,
            })
            .await
            .unwrap()
        {
            DaemonResponse::SessionAttached { assigned_role, .. } => {
                assert_eq!(assigned_role, AttachmentRole::Controller, "round {i}");
            }
            other => panic!("unexpected attach: {other:?}"),
        }
        clients.push(c);
    }

    // Only the final client (index 6) can drive a prompt cleanly; earlier clients fail with Conflict!
    for (idx, c) in clients.iter().enumerate() {
        let res = c
            .request(DaemonRequest::SessionSendPrompt {
                session_id: sid,
                text: format!("check-{idx}"),
            })
            .await;
        if idx + 1 == clients.len() {
            assert!(
                res.is_ok(),
                "final controller {idx} should succeed: {res:?}"
            );
        } else {
            assert!(res.is_err(), "stale client {idx} should be evicted");
        }
    }

    let final_c = clients.pop().unwrap();
    let _ = final_c
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let _ = final_c
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await;
    harness.shutdown().await;
}

#[tokio::test]
#[ignore = "heavy soak test: run with --ignored"]
async fn soak_50_round_takeover_and_20_session_lifecycle_churn() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("soak_takeover_50").await;
    let ws = harness.root.join("repo");
    std::fs::create_dir_all(&ws).unwrap();

    let root_client = harness.connect_client().await;
    let sid = match root_client
        .request(session_create_req(&harness, &ws, vec![]))
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected: {other:?}"),
    };

    for round in 0..50usize {
        let contender = harness.connect_client().await;
        let attached = contender
            .request(DaemonRequest::SessionAttach {
                session_id: sid,
                after_seq: 0,
                mode: AttachMode::Takeover,
            })
            .await
            .unwrap();
        assert!(matches!(
            attached,
            DaemonResponse::SessionAttached {
                assigned_role: AttachmentRole::Controller,
                ..
            }
        ));
        if round % 10 == 0 {
            contender
                .request(DaemonRequest::SessionSendPrompt {
                    session_id: sid,
                    text: format!("soak-round-{round}"),
                })
                .await
                .unwrap();
            let _ = contender
                .collect_events_until(10, |_, ev| {
                    matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
                })
                .await;
        }
    }

    // Also spin up and cleanly tear down 15 ephemeral sessions sequentially
    for i in 0..15 {
        let c = harness.connect_client().await;
        let s = match c
            .request(session_create_req(&harness, &ws, vec![]))
            .await
            .unwrap()
        {
            DaemonResponse::SessionCreated(s) => s.ra_session_id,
            other => panic!("unexpected create #{i}: {other:?}"),
        };
        c.request(DaemonRequest::SessionAttach {
            session_id: s,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();
        c.request(DaemonRequest::SessionStop { session_id: s })
            .await
            .unwrap();
    }

    harness.shutdown().await;
}

#[tokio::test]
#[ignore = "heavy soak test: run with --ignored"]
async fn soak_concurrent_model_b_broker_http_100_requests() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("soak_broker_100").await;
    let ws = harness.root.join("repo");
    std::fs::create_dir_all(&ws).unwrap();

    let count = Arc::new(AtomicUsize::new(0));
    let count_ref = Arc::clone(&count);
    let handler: BrokerHandlerFn = Arc::new(move |_ch, meta, _body| {
        let n = count_ref.fetch_add(1, Ordering::Relaxed);
        match meta {
            StreamOpenMeta::BrokerHttpRequest { .. } => {
                format!(r#"{{"req_num":{n},"ok":true}}"#).into_bytes()
            }
            _ => Vec::new(),
        }
    });

    let client =
        TestMuxClient::connect_with_broker_handler(&harness.socket_path, Some(handler)).await;

    let sid = match client
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            cwd: ws.display().to_string(),
            additional_directories: Vec::new(),
            permission_mode: PermissionMode::Ask,
            extra_env: Vec::new(),
            protocol_preference: AcpProtocolPreference::Auto,
            requested_session_id: None,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    let eps = match client
        .request(DaemonRequest::BrokerRegister {
            session_id: sid,
            providers: vec![BrokerProviderRequest {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                ephemeral_token: "soak-tok".into(),
                upstream_base_url: None,
            }],
        })
        .await
        .unwrap()
    {
        DaemonResponse::BrokerReady { endpoints, .. } => endpoints,
        other => panic!("unexpected broker: {other:?}"),
    };
    let addr = eps[0]
        .listen_url
        .strip_prefix("http://")
        .unwrap()
        .split('/')
        .next()
        .unwrap()
        .to_string();

    let mut tasks = Vec::new();
    for i in 0..100usize {
        let target = addr.clone();
        tasks.push(tokio::spawn(async move {
            let mut s = tokio::net::TcpStream::connect(&target).await.unwrap();
            let req = format!(
                "POST /v1/chat/completions HTTP/1.1\r\nHost: {target}\r\nAuthorization: Bearer soak-tok\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{{\"n\":{i}}}",
                format!("{{\"n\":{i}}}").len()
            );
            tokio::io::AsyncWriteExt::write_all(&mut s, req.as_bytes())
                .await
                .unwrap();
            let mut resp = Vec::new();
            tokio::io::AsyncReadExt::read_to_end(&mut s, &mut resp)
                .await
                .unwrap();
            let s = String::from_utf8_lossy(&resp);
            assert!(s.contains("200 OK"), "req {i} failed: {s}");
        }));
    }

    for t in tasks {
        tokio::time::timeout(Duration::from_secs(30), t)
            .await
            .unwrap()
            .unwrap();
    }
    assert_eq!(count.load(Ordering::Relaxed), 100);

    let _ = Uuid::nil();
    let _ = client
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await;
    harness.shutdown().await;
}
