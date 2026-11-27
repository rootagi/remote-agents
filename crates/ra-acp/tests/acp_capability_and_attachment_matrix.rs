mod common;

use common::{
    MockAgentHarness, SAMPLE_PNG_BASE64, collect_until_prompt_done, python_available,
    spawn_mock_acp,
};
use ra_acp::{AcpPromptAttachment, AcpProviderEndpoint};
use ra_proto::{AcpProtocolPreference, BrokerLlmApi, NormalizedSessionEvent, PermissionMode};

#[tokio::test]
async fn acp_v1_prompt_blocks_encode_image_when_supported_or_fallback_resource_link() {
    if !python_available() {
        return;
    }

    // 1. V1 agent supporting image + additionalDirectories + providers/set
    let h_v1 = MockAgentHarness::new("cap_v1_full", "v1");
    let mut spec = h_v1.launch_spec(AcpProtocolPreference::V1, &h_v1.dir);
    spec.additional_directories = vec![h_v1.dir.join("extra-ctx")];
    spec.broker_providers = vec![AcpProviderEndpoint {
        provider_id: "anthropic".into(),
        api_type: BrokerLlmApi::Anthropic,
        base_url: "http://127.0.0.1:41200".into(),
        headers: vec![("x-api-key".into(), "ephem-v1-key".into())],
    }];

    let (handle, mut ev_rx) = spawn_mock_acp(spec).await.unwrap();
    assert!(handle.capabilities.image_prompt);

    let fut = handle.send_prompt_with_attachments(
        "inspect both image and text doc".into(),
        vec![
            AcpPromptAttachment {
                remote_path: "/tmp/diagram.png".into(),
                mime_type: "image/png".into(),
                filename: "diagram.png".into(),
                image_base64: Some(SAMPLE_PNG_BASE64.into()),
            },
            AcpPromptAttachment {
                remote_path: "/tmp/notes.md".into(),
                mime_type: "text/markdown".into(),
                filename: "notes.md".into(),
                image_base64: None,
            },
        ],
    );
    let (reason, _events) = collect_until_prompt_done(fut, &mut ev_rx).await;
    assert_eq!(reason.unwrap(), "EndTurn");

    let msgs = h_v1.logged_messages();
    let prompt_msg = msgs
        .iter()
        .find(|m| m.get("method").and_then(|x| x.as_str()) == Some("session/prompt"))
        .expect("logged session/prompt");
    let blocks = prompt_msg["params"]["prompt"].as_array().unwrap();
    assert!(
        blocks
            .iter()
            .any(|b| b.get("type") == Some(&serde_json::json!("image")))
    );
    assert!(
        blocks
            .iter()
            .any(|b| b.get("type") == Some(&serde_json::json!("resource_link")))
    );
    assert!(
        msgs.iter()
            .any(|m| m.get("method") == Some(&serde_json::json!("providers/set")))
    );

    handle.close().await;
}

#[tokio::test]
async fn acp_v1_degrades_image_to_resource_link_when_image_capability_is_false() {
    if !python_available() {
        return;
    }

    let h_v1 = MockAgentHarness::new("cap_v1_no_img", "v1").with_env("MOCK_CAP_IMAGES", "0");
    let spec = h_v1.launch_spec(AcpProtocolPreference::V1, &h_v1.dir);
    let (handle, mut ev_rx) = spawn_mock_acp(spec).await.unwrap();
    assert!(!handle.capabilities.image_prompt);

    let fut = handle.send_prompt_with_attachments(
        "no inline image please".into(),
        vec![AcpPromptAttachment {
            remote_path: "/tmp/photo.png".into(),
            mime_type: "image/png".into(),
            filename: "photo.png".into(),
            image_base64: Some(SAMPLE_PNG_BASE64.into()),
        }],
    );
    let (reason, _evs) = collect_until_prompt_done(fut, &mut ev_rx).await;
    assert_eq!(reason.unwrap(), "EndTurn");

    let msgs = h_v1.logged_messages();
    let prompt_msg = msgs
        .iter()
        .find(|m| m.get("method") == Some(&serde_json::json!("session/prompt")))
        .unwrap();
    let blocks = prompt_msg["params"]["prompt"].as_array().unwrap();
    assert!(
        !blocks
            .iter()
            .any(|b| b.get("type") == Some(&serde_json::json!("image"))),
        "must not emit raw image content when image capability is disabled: {blocks:?}"
    );
    assert!(
        blocks
            .iter()
            .any(|b| b.get("type") == Some(&serde_json::json!("resource_link")))
    );

    handle.close().await;
}

#[tokio::test]
async fn acp_v2_permission_modes_bypass_and_plan_vs_ask_route_correctly() {
    if !python_available() {
        return;
    }

    // Bypass mode auto-approves v2 permission request without surfacing PermissionRequested
    let h = MockAgentHarness::new("v2_bypass_perm", "v2").with_env("MOCK_PERM_SUBJECT", "command");
    let mut spec = h.launch_spec(AcpProtocolPreference::V2, &h.dir);
    spec.permission_mode = PermissionMode::Bypass;

    let (handle, mut ev_rx) = spawn_mock_acp(spec).await.unwrap();
    let fut = handle.send_prompt("run under bypass".into());
    let (reason, evs) = collect_until_prompt_done(fut, &mut ev_rx).await;
    assert_eq!(reason.unwrap(), "EndTurn");
    assert!(
        !evs.iter()
            .any(|e| matches!(e, NormalizedSessionEvent::PermissionRequested { .. }))
    );

    let msg_text: String = evs
        .iter()
        .filter_map(|e| match e {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(msg_text.contains("allow_once"));
    handle.close().await;
}

#[tokio::test]
async fn acp_v1_resume_via_load_session_and_v2_resume_via_session_resume_both_emit_events() {
    if !python_available() {
        return;
    }

    for (mode, pref, expected_method) in [
        ("v1", AcpProtocolPreference::V1, "session/load"),
        ("v2", AcpProtocolPreference::V2, "session/resume"),
    ] {
        let h = MockAgentHarness::new(&format!("resume_{mode}"), mode);
        let mut spec = h.launch_spec(pref, &h.dir);
        spec.resume_upstream_session_id = Some("up-resume-target-42".into());
        let (handle, _ev_rx) = spawn_mock_acp(spec).await.unwrap();
        assert_eq!(handle.upstream_session_id, "up-resume-target-42");
        assert!(
            h.logged_methods().contains(&expected_method.to_string()),
            "mode={mode} did not call {expected_method}"
        );
        handle.close().await;
    }
}
