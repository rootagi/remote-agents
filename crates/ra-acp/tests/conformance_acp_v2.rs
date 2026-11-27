mod common;

use common::{
    MockAgentHarness, SAMPLE_PNG_BASE64, collect_until_prompt_done, drain_rx_briefly,
    python_available, sample_provider_endpoint, spawn_mock_acp,
};
use ra_acp::AcpPromptAttachment;
use ra_proto::{AcpProtocolPreference, NormalizedSessionEvent, PermissionDecision};
use std::time::Duration;

#[tokio::test]
async fn v2_auto_handshake_prompt_and_notices_round_trip() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v2_auto", "v2");
    let mut spec = harness.launch_spec(AcpProtocolPreference::Auto, &harness.dir);
    spec.additional_directories = vec![harness.dir.clone()];

    let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn v2 agent");
    assert_eq!(handle.capabilities.protocol_version, 2);
    assert_eq!(
        handle.capabilities.agent_name.as_deref(),
        Some("Mock ACP v2")
    );
    assert!(handle.capabilities.resume_session);
    assert!(handle.capabilities.image_prompt);
    assert!(handle.capabilities.embedded_context);
    assert!(handle.capabilities.llm_providers);

    let (res, mut events) =
        collect_until_prompt_done(handle.send_prompt("audit auth module".into()), &mut rx).await;
    let _stop = res.expect("prompt v2");
    // Give v2 state_update(idle) a moment if emitted concurrently
    if !events
        .iter()
        .any(|e| matches!(e, NormalizedSessionEvent::TurnCompleted { .. }))
    {
        events.extend(drain_rx_briefly(&mut rx, 150).await);
    }

    assert!(
        events
            .iter()
            .any(|e| matches!(e, NormalizedSessionEvent::ThoughtChunk { .. }))
    );
    assert!(events.iter().any(|e| matches!(e, NormalizedSessionEvent::ToolCallUpdate { tool_call_id, .. } if tool_call_id == "tc-v2-1")));
    assert!(events.iter().any(|e| matches!(e, NormalizedSessionEvent::Notice { message, .. } if message.contains("v2 notice"))));
    assert!(events.iter().any(|e| matches!(e, NormalizedSessionEvent::MessageChunk { text } if text.contains("audit auth module"))));

    handle.close().await;
}

#[tokio::test]
async fn v2_session_resume_uses_session_resume_and_preserves_id() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v2_resume", "v2");
    let mut spec = harness.launch_spec(AcpProtocolPreference::V2, &harness.dir);
    spec.resume_upstream_session_id = Some("v2-upstream-991".into());

    let (handle, _rx) = spawn_mock_acp(spec).await.expect("resume v2");
    assert_eq!(handle.capabilities.protocol_version, 2);
    assert_eq!(handle.upstream_session_id, "v2-upstream-991");
    handle.close().await;

    let methods = harness.logged_methods();
    assert!(methods.contains(&"session/resume".to_string()));
    assert!(!methods.contains(&"session/new".to_string()));
}

#[tokio::test]
async fn v2_send_prompt_with_image_and_resource_link_attachments() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("v2_attachments", "v2");
    let spec = harness.launch_spec(AcpProtocolPreference::V2, &harness.dir);
    let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn v2");

    let remote_txt = harness.dir.join("notes.md");
    std::fs::write(&remote_txt, "# Release notes\n").unwrap();
    let remote_png = harness.dir.join("screen.png");
    std::fs::write(&remote_png, b"fake-png-placeholder").unwrap();

    let attachments = vec![
        AcpPromptAttachment {
            remote_path: remote_png.display().to_string(),
            mime_type: "image/png".into(),
            filename: "screen.png".into(),
            image_base64: Some(SAMPLE_PNG_BASE64.into()),
        },
        AcpPromptAttachment {
            remote_path: remote_txt.display().to_string(),
            mime_type: "text/markdown".into(),
            filename: "notes.md".into(),
            image_base64: None,
        },
    ];

    let (res, events) = collect_until_prompt_done(
        handle.send_prompt_with_attachments("inspect screenshot and notes".into(), attachments),
        &mut rx,
    )
    .await;
    res.expect("send prompt with attachments");

    let reply_text: String = events
        .iter()
        .filter_map(|e| match e {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        reply_text.contains("image"),
        "expected image block in {reply_text}"
    );
    assert!(
        reply_text.contains("resource_link"),
        "expected resource_link in {reply_text}"
    );
    assert!(reply_text.contains("inspect screenshot and notes"));

    handle.close().await;

    let prompt_req = harness
        .logged_messages()
        .into_iter()
        .find(|m| m.get("method").and_then(|x| x.as_str()) == Some("session/prompt"))
        .expect("logged session/prompt");
    let blocks = prompt_req["params"]["prompt"]
        .as_array()
        .expect("prompt array");
    assert_eq!(blocks.len(), 3);
    assert!(
        blocks
            .iter()
            .any(|b| b["type"] == "image" && b["data"] == SAMPLE_PNG_BASE64)
    );
    assert!(
        blocks
            .iter()
            .any(|b| b["type"] == "resource_link" && b["name"] == "notes.md")
    );
}

#[tokio::test]
async fn v2_command_and_tool_call_permission_subjects_round_trip() {
    if !python_available() {
        return;
    }
    for subject_kind in ["command", "tool_call"] {
        let harness =
            MockAgentHarness::new("v2_perm", "v2").with_env("MOCK_PERM_SUBJECT", subject_kind);
        let spec = harness.launch_spec(AcpProtocolPreference::V2, &harness.dir);
        let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn v2");

        let mut saw_perm = false;
        let res = {
            let prompt_fut = handle.send_prompt("run gated step".into());
            tokio::pin!(prompt_fut);
            let deadline = tokio::time::sleep(Duration::from_secs(10));
            tokio::pin!(deadline);

            loop {
                tokio::select! {
                    _ = &mut deadline => panic!("timed out on v2 permission"),
                    res = &mut prompt_fut => break res,
                    maybe = rx.recv() => {
                        let Some(ev) = maybe else { continue; };
                        if let NormalizedSessionEvent::PermissionRequested { approval_id, title, .. } = &ev {
                            saw_perm = true;
                            assert_eq!(title, "Allow dangerous action?");
                            assert!(handle.respond_permission(
                                approval_id,
                                PermissionDecision::Selected("allow_once".into()),
                            ));
                        }
                    }
                }
            }
        };
        res.expect("v2 prompt completed");
        assert!(saw_perm);
        handle.close().await;
    }
}

#[tokio::test]
async fn v2_model_b_providers_set_and_error_when_unsupported() {
    if !python_available() {
        return;
    }
    let harness_ok = MockAgentHarness::new("v2_prov_ok", "v2");
    let mut spec = harness_ok.launch_spec(AcpProtocolPreference::V2, &harness_ok.dir);
    spec.broker_providers = vec![sample_provider_endpoint()];
    let (handle, _rx) = spawn_mock_acp(spec).await.expect("spawn with providers");
    handle.close().await;
    assert!(
        harness_ok
            .logged_methods()
            .contains(&"providers/set".to_string())
    );

    let harness_nosupp =
        MockAgentHarness::new("v2_prov_no", "v2").with_env("MOCK_CAP_PROVIDERS", "0");
    let spec2 = harness_nosupp.launch_spec(AcpProtocolPreference::V2, &harness_nosupp.dir);
    let (handle2, _rx2) = spawn_mock_acp(spec2)
        .await
        .expect("spawn without provider cap");
    assert!(!handle2.capabilities.llm_providers);
    let err = handle2
        .set_provider(sample_provider_endpoint())
        .await
        .unwrap_err();
    assert!(!err.to_string().is_empty());
    handle2.close().await;
}

#[tokio::test]
async fn v2_prompt_method_error_codes_propagate_cleanly() {
    if !python_available() {
        return;
    }
    for code in ["-32800", "-32601", "-32000"] {
        let harness = MockAgentHarness::new("v2_prompt_err", "v2")
            .with_env("MOCK_ERROR_METHOD", "session/prompt")
            .with_env("MOCK_ERROR_CODE", code);
        let spec = harness.launch_spec(AcpProtocolPreference::V2, &harness.dir);
        let (handle, _rx) = spawn_mock_acp(spec).await.expect("spawn v2");
        let err = handle
            .send_prompt("trigger error".into())
            .await
            .unwrap_err();
        assert!(!err.to_string().is_empty());
        handle.close().await;
    }
}

#[cfg(feature = "native-codex")]
#[tokio::test]
async fn native_codex_app_server_handshake_turn_and_approval_round_trip() {
    if !python_available() {
        return;
    }
    let harness = MockAgentHarness::new("native_codex", "native_codex")
        .with_env("MOCK_PERM_SUBJECT", "command");
    let mut spec = harness.launch_spec(AcpProtocolPreference::Auto, &harness.dir);
    spec.agent_id = "codex".into();
    spec.native_codex = true;

    let (handle, mut rx) = spawn_mock_acp(spec).await.expect("spawn native codex");
    assert_eq!(handle.upstream_session_id, "thread-codex-1");

    let mut events = Vec::new();
    let res = {
        let prompt_fut = handle.send_prompt("check Cargo workspace".into());
        tokio::pin!(prompt_fut);
        let deadline = tokio::time::sleep(Duration::from_secs(10));
        tokio::pin!(deadline);

        loop {
            tokio::select! {
                _ = &mut deadline => panic!("timeout waiting for native codex turn; events={events:?}"),
                res = &mut prompt_fut => break res,
                maybe = rx.recv() => {
                    let Some(ev) = maybe else { continue; };
                    if let NormalizedSessionEvent::PermissionRequested { approval_id, .. } = &ev {
                        assert!(handle.respond_permission(
                            approval_id,
                            PermissionDecision::Selected("accept".into()),
                        ));
                    }
                    events.push(ev);
                }
            }
        }
    };
    res.expect("native codex turn completes");
    events.extend(drain_rx_briefly(&mut rx, 100).await);

    let full_text: String = events
        .iter()
        .filter_map(|e| match e {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        full_text.contains("codex_ok:check Cargo workspace"),
        "got {full_text}"
    );
    assert!(full_text.contains("approval=accept"), "got {full_text}");
    handle.close().await;

    let methods = harness.logged_methods();
    assert!(methods.contains(&"initialize".to_string()));
    assert!(methods.contains(&"thread/start".to_string()));
    assert!(methods.contains(&"turn/start".to_string()));
}
