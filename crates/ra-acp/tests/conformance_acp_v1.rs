mod common;

use common::{
    MockAgentHarness, collect_until_prompt_done, drain_rx_briefly, python_available,
    sample_provider_endpoint, spawn_mock_acp,
};
use ra_acp::probe_agent_capabilities;
use ra_proto::{
    AcpProtocolPreference, NormalizedSessionEvent, PermissionDecision, sanitize_terminal_text,
};
use std::time::Duration;
use tokio::sync::mpsc;

#[tokio::test]
async fn v1_handshake_prompt_streaming_and_close_round_trip() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v1_basic", "v1");
    let spec = harness.launch_spec(AcpProtocolPreference::V1, &harness.dir);

    let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn v1 agent");
    assert_eq!(handle.capabilities.protocol_version, 1);
    assert_eq!(handle.upstream_session_id, "upstream-sess-1");
    assert_eq!(
        handle.capabilities.agent_name.as_deref(),
        Some("Mock ACP v1")
    );
    assert!(handle.capabilities.load_session);
    assert!(handle.capabilities.llm_providers);

    let (res, events) = collect_until_prompt_done(
        handle.send_prompt("implement healthcheck endpoint".into()),
        &mut rx,
    )
    .await;
    let stop_reason = res.expect("send prompt v1");
    assert_eq!(stop_reason, "EndTurn");

    assert!(events.iter().any(|e| matches!(e, NormalizedSessionEvent::ThoughtChunk { text } if text.contains("planning v1"))));
    assert!(events.iter().any(|e| matches!(e, NormalizedSessionEvent::ToolCallUpdate { tool_call_id, .. } if tool_call_id == "tc-v1-1")));
    assert!(events.iter().any(|e| matches!(e, NormalizedSessionEvent::MessageChunk { text } if text.contains("implement healthcheck endpoint"))));

    handle.close().await;

    let methods = harness.logged_methods();
    assert_eq!(methods[0], "initialize");
    assert!(methods.contains(&"session/new".to_string()));
    assert!(methods.contains(&"session/prompt".to_string()));
}

#[tokio::test]
async fn auto_preference_negotiates_down_to_v1_when_agent_returns_version_1() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("auto_fallback", "fallback_v1");
    let spec = harness.launch_spec(AcpProtocolPreference::Auto, &harness.dir);

    let (handle, mut rx) = spawn_mock_acp(spec).await.expect("auto fallback succeeds");
    assert_eq!(handle.capabilities.protocol_version, 1);
    assert_eq!(
        handle.capabilities.agent_name.as_deref(),
        Some("Mock ACP v1")
    );

    let (res, events) =
        collect_until_prompt_done(handle.send_prompt("after fallback".into()), &mut rx).await;
    assert_eq!(res.expect("prompt works"), "EndTurn");
    assert!(events.iter().any(|e| matches!(e, NormalizedSessionEvent::MessageChunk { text } if text.contains("after fallback"))));

    handle.close().await;
    let init = harness
        .logged_messages()
        .into_iter()
        .find(|m| m.get("method").and_then(|x| x.as_str()) == Some("initialize"))
        .expect("logged initialize");
    assert_eq!(init["params"]["protocolVersion"], 2);
}

#[tokio::test]
async fn probe_agent_capabilities_succeeds_and_reports_errors_cleanly() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v1_probe", "v1").with_env("MOCK_CAP_PROVIDERS", "0");
    let env_vec: Vec<(String, String)> = harness
        .env
        .iter()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    let caps = probe_agent_capabilities(
        "python3",
        &["-u".into(), harness.script_path.display().to_string()],
        &env_vec,
        AcpProtocolPreference::V1,
    )
    .await
    .expect("probe capabilities");
    assert_eq!(caps.protocol_version, 1);
    assert!(!caps.llm_providers);
    assert!(caps.image_prompt);

    let missing_err = probe_agent_capabilities(
        "definitely-not-a-real-acp-binary-xyz123",
        &[],
        &[],
        AcpProtocolPreference::Auto,
    )
    .await
    .expect_err("missing binary must fail");
    assert!(!missing_err.to_string().is_empty());
}

#[tokio::test]
async fn v1_session_load_restores_previous_upstream_session_id() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v1_load", "v1");
    let mut spec = harness.launch_spec(AcpProtocolPreference::V1, &harness.dir);
    spec.resume_upstream_session_id = Some("prev-v1-session-77".into());

    let (handle, _rx) = spawn_mock_acp(spec).await.expect("load v1 session");
    assert_eq!(handle.upstream_session_id, "prev-v1-session-77");
    handle.close().await;

    let methods = harness.logged_methods();
    assert!(methods.contains(&"session/load".to_string()));
    assert!(!methods.contains(&"session/new".to_string()));
}

#[tokio::test]
async fn v1_permission_request_round_trips_select_option_and_cancel() {
    if !python_available() {
        return;
    }
    for decision in [
        PermissionDecision::Selected("allow_once".into()),
        PermissionDecision::Selected("allow_always".into()),
        PermissionDecision::Selected("reject_once".into()),
        PermissionDecision::Cancelled,
    ] {
        let harness =
            MockAgentHarness::new("v1_perm", "v1").with_env("MOCK_PERM_SUBJECT", "tool_call");
        let spec = harness.launch_spec(AcpProtocolPreference::V1, &harness.dir);
        let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn");

        let mut saw_perm_req = false;
        let mut collected = Vec::new();
        let prompt_res = {
            let prompt_fut = handle.send_prompt("run dangerous action".into());
            tokio::pin!(prompt_fut);
            let deadline = tokio::time::sleep(Duration::from_secs(10));
            tokio::pin!(deadline);

            loop {
                tokio::select! {
                    _ = &mut deadline => panic!("timeout in permission test; collected={collected:?}"),
                    res = &mut prompt_fut => break res,
                    maybe = rx.recv() => {
                        let Some(ev) = maybe else { continue; };
                        if let NormalizedSessionEvent::PermissionRequested { approval_id, options, .. } = &ev {
                            saw_perm_req = true;
                            assert_eq!(options.len(), 3);
                            assert!(handle.respond_permission(approval_id, decision.clone()));
                        }
                        collected.push(ev);
                    }
                }
            }
        };
        assert_eq!(
            prompt_res.expect("prompt succeeds after permission"),
            "EndTurn"
        );
        collected.extend(drain_rx_briefly(&mut rx, 80).await);

        assert!(saw_perm_req);
        let perm_msg = collected
            .iter()
            .filter_map(|e| match e {
                NormalizedSessionEvent::MessageChunk { text } if text.contains("perm_outcome=") => {
                    Some(text.clone())
                }
                _ => None,
            })
            .collect::<Vec<_>>()
            .join("");
        match &decision {
            PermissionDecision::Selected(option_id) => {
                assert!(
                    perm_msg.contains(option_id),
                    "missing {option_id} in {perm_msg}"
                );
            }
            PermissionDecision::Cancelled => {
                assert!(
                    perm_msg.contains("cancelled"),
                    "missing cancelled in {perm_msg}"
                );
            }
        }
        handle.close().await;
    }
}

#[tokio::test]
async fn v1_cancel_interrupts_slow_prompt_cleanly() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v1_cancel", "v1").with_env("MOCK_PROMPT_DELAY_MS", "3000");
    let spec = harness.launch_spec(AcpProtocolPreference::V1, &harness.dir);
    let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn");

    let stop_reason = {
        let prompt_fut = handle.send_prompt("slow task".into());
        tokio::pin!(prompt_fut);
        let mut cancelled = false;
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timed out waiting for cancelled prompt"),
                res = &mut prompt_fut => break res.expect("cancelled turn resolves"),
                _ = tokio::time::sleep(Duration::from_millis(80)), if !cancelled => {
                    handle.cancel();
                    cancelled = true;
                }
                maybe = rx.recv() => {
                    let _ = maybe;
                }
            }
        }
    };
    assert_eq!(stop_reason, "Cancelled");
    handle.close().await;
}

#[tokio::test]
async fn v1_model_b_providers_set_on_startup_and_runtime_update() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v1_providers", "v1");
    let mut spec = harness.launch_spec(AcpProtocolPreference::V1, &harness.dir);
    spec.broker_providers = vec![sample_provider_endpoint()];

    let (handle, _rx) = spawn_mock_acp(spec)
        .await
        .expect("spawn with broker provider");
    handle
        .set_provider(ra_acp::AcpProviderEndpoint {
            provider_id: "anthropic".into(),
            api_type: ra_proto::BrokerLlmApi::Anthropic,
            base_url: "http://127.0.0.1:49999".into(),
            headers: vec![("x-api-key".into(), "ra-rotated-ephemeral".into())],
        })
        .await
        .expect("dynamic providers/set");
    handle.close().await;

    let set_calls: Vec<_> = harness
        .logged_messages()
        .into_iter()
        .filter(|m| m.get("method").and_then(|x| x.as_str()) == Some("providers/set"))
        .collect();
    assert_eq!(set_calls.len(), 2);
}

#[tokio::test]
async fn v1_stderr_flood_over_100kb_never_deadlocks_and_sanitizes_hostile_ansi() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v1_stderr_flood", "v1")
        .with_env("MOCK_STDERR_FLOOD_BYTES", "131072")
        .with_env("MOCK_HOSTILE_ANSI", "1");
    let spec = harness.launch_spec(AcpProtocolPreference::V1, &harness.dir);

    let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn with stderr flood");
    let (res, events) = collect_until_prompt_done(handle.send_prompt("hi".into()), &mut rx).await;
    assert_eq!(res.expect("prompt succeeds under stderr load"), "EndTurn");

    let raw_combined: String = events
        .iter()
        .filter_map(|e| match e {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    let sanitized = sanitize_terminal_text(&raw_combined);
    assert!(sanitized.contains("helloworld"), "got {sanitized:?}");
    assert!(!sanitized.contains('\x1b'));
    assert!(!sanitized.contains('\u{202E}'));
    handle.close().await;
}

#[tokio::test]
async fn v1_jsonrpc_error_codes_and_process_failures_propagate_cleanly() {
    if !python_available() {
        return;
    }
    for (mode, err_method, err_code) in [
        ("crash_on_init", "", "0"),
        ("invalid_json", "", "0"),
        ("v1", "session/new", "-32000"),
        ("v1", "session/load", "-32002"),
        ("v1", "initialize", "-32600"),
        ("v1", "initialize", "-32022"),
    ] {
        let mut harness = MockAgentHarness::new("v1_err", mode);
        if !err_method.is_empty() {
            harness = harness
                .with_env("MOCK_ERROR_METHOD", err_method)
                .with_env("MOCK_ERROR_CODE", err_code);
        }
        let mut spec = harness.launch_spec(AcpProtocolPreference::V1, &harness.dir);
        if err_method == "session/load" {
            spec.resume_upstream_session_id = Some("missing-sess".into());
        }
        let (tx, _rx) = mpsc::unbounded_channel();
        let err = ra_acp::AcpAgentHandle::spawn_and_start(spec, tx)
            .await
            .err()
            .expect("error scenario must fail cleanly");
        assert!(!err.to_string().is_empty());
    }
}
