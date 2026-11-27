mod common;

use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{v1, v2};
use common::{MockAgentHarness, collect_until_prompt_done, python_available, spawn_mock_acp};
use proptest::prelude::*;
use ra_acp::{
    AcpPromptAttachment, AcpProviderEndpoint, normalize_v1_permission_request,
    normalize_v1_session_update, normalize_v2_permission_request, normalize_v2_session_update,
    probe_agent_capabilities, summarize_v1_capabilities, summarize_v2_capabilities,
};
use ra_proto::{
    AcpProtocolPreference, BrokerLlmApi, NormalizedSessionEvent, PermissionDecision,
    PermissionOptionKindLite, SessionStatus, ToolCallKindLite,
};
use std::path::PathBuf;
use std::time::Duration;

fn arb_v1_tool_kind() -> impl Strategy<Value = v1::schema::ToolKind> {
    prop_oneof![
        Just(v1::schema::ToolKind::Read),
        Just(v1::schema::ToolKind::Edit),
        Just(v1::schema::ToolKind::Delete),
        Just(v1::schema::ToolKind::Move),
        Just(v1::schema::ToolKind::Search),
        Just(v1::schema::ToolKind::Execute),
        Just(v1::schema::ToolKind::Think),
        Just(v1::schema::ToolKind::Fetch),
        Just(v1::schema::ToolKind::Other),
    ]
}

fn arb_v1_tool_status() -> impl Strategy<Value = v1::schema::ToolCallStatus> {
    prop_oneof![
        Just(v1::schema::ToolCallStatus::Pending),
        Just(v1::schema::ToolCallStatus::InProgress),
        Just(v1::schema::ToolCallStatus::Completed),
        Just(v1::schema::ToolCallStatus::Failed),
    ]
}

fn arb_v1_perm_kind() -> impl Strategy<Value = v1::schema::PermissionOptionKind> {
    prop_oneof![
        Just(v1::schema::PermissionOptionKind::AllowOnce),
        Just(v1::schema::PermissionOptionKind::AllowAlways),
        Just(v1::schema::PermissionOptionKind::RejectOnce),
        Just(v1::schema::PermissionOptionKind::RejectAlways),
    ]
}

#[test]
fn summarize_v1_and_v2_capabilities_handle_empty_minimal_and_rich_responses() {
    let min_v1 = v1::schema::InitializeResponse::new(ProtocolVersion::V1);
    let s1 = summarize_v1_capabilities(&min_v1);
    assert_eq!(s1.protocol_version, 1);
    assert!(!s1.load_session);
    assert!(!s1.image_prompt);
    assert!(!s1.llm_providers);
    assert!(s1.auth_methods.is_empty());

    let min_v2: v2::schema::InitializeResponse = serde_json::from_str(
        r#"{ "protocolVersion": 2, "info": { "name": "min-agent", "version": "0.1.0" } }"#,
    )
    .unwrap();
    let s2 = summarize_v2_capabilities(&min_v2);
    assert_eq!(s2.protocol_version, 2);
    assert!(!s2.load_session);
    assert!(!s2.resume_session);
    assert!(!s2.llm_providers);

    let rich_v2: v2::schema::InitializeResponse = serde_json::from_str(
        r#"{
            "protocolVersion": 2,
            "info": { "name": "gemini-acp", "version": "2.5.0", "title": "Gemini CLI" },
            "capabilities": {
                "providers": {},
                "session": {
                    "list": {},
                    "prompt": { "image": {}, "embeddedContext": {} }
                }
            },
            "authMethods": [
                { "type": "agent", "methodId": "gemini-key", "name": "Gemini API Key" }
            ]
        }"#,
    )
    .unwrap();
    let rs2 = summarize_v2_capabilities(&rich_v2);
    assert_eq!(rs2.protocol_version, 2);
    assert_eq!(rs2.agent_name.as_deref(), Some("Gemini CLI"));
    assert_eq!(rs2.agent_version.as_deref(), Some("2.5.0"));
    assert!(rs2.image_prompt);
    assert!(rs2.embedded_context);
    assert!(rs2.llm_providers);
    assert_eq!(rs2.auth_methods, vec!["gemini-key"]);
}

#[test]
fn normalize_v2_permission_subject_command_maps_execute_and_cwd() {
    let req: v2::schema::RequestPermissionRequest = serde_json::from_str(
        r#"{
            "sessionId": "sess-1",
            "title": "Run command",
            "subject": {
                "type": "command",
                "toolCallId": "tc-cmd",
                "command": "cargo check",
                "cwd": "/srv/repo"
            },
            "options": [
                { "optionId": "opt-1", "name": "Allow", "kind": "allow_once" }
            ]
        }"#,
    )
    .unwrap();

    let ev = normalize_v2_permission_request("apr-cmd".into(), &req);
    match ev {
        NormalizedSessionEvent::PermissionRequested {
            approval_id,
            tool_call_id,
            kind,
            locations,
            options,
            ..
        } => {
            assert_eq!(approval_id, "apr-cmd");
            assert_eq!(tool_call_id, "tc-cmd");
            assert_eq!(kind, ToolCallKindLite::Execute);
            assert_eq!(locations, vec!["/srv/repo"]);
            assert_eq!(options[0].kind, PermissionOptionKindLite::AllowOnce);
        }
        other => panic!("unexpected event: {other:?}"),
    }
}

#[tokio::test]
async fn live_acp_probe_auto_fallback_to_v1_and_v2_direct_negotiation() {
    if !python_available() {
        return;
    }

    // V1-only mock agent probed under Auto falls back cleanly to protocolVersion = 1
    let harness_v1 = MockAgentHarness::new("probe_v1_only", "v1");
    let spec_v1 = harness_v1.launch_spec(AcpProtocolPreference::Auto, &harness_v1.dir);
    let caps_v1 = probe_agent_capabilities(
        &spec_v1.command,
        &spec_v1.args,
        &spec_v1.env,
        AcpProtocolPreference::Auto,
    )
    .await
    .expect("probe v1");
    assert_eq!(caps_v1.protocol_version, 1);
    assert!(caps_v1.load_session);

    // V2 mock agent probed under Auto negotiates protocolVersion = 2
    let harness_v2 = MockAgentHarness::new("probe_v2", "v2");
    let spec_v2 = harness_v2.launch_spec(AcpProtocolPreference::Auto, &harness_v2.dir);
    let caps_v2 = probe_agent_capabilities(
        &spec_v2.command,
        &spec_v2.args,
        &spec_v2.env,
        AcpProtocolPreference::Auto,
    )
    .await
    .expect("probe v2");
    assert_eq!(caps_v2.protocol_version, 2);
    assert!(caps_v2.llm_providers);
}

#[tokio::test]
async fn live_acp_v2_dynamic_set_provider_and_attachment_prompt_delivery() {
    if !python_available() {
        return;
    }

    let harness = MockAgentHarness::new("v2_set_prov_att", "v2");
    let spec = harness.launch_spec(AcpProtocolPreference::V2, &harness.dir);
    let (handle, mut ev_rx) = spawn_mock_acp(spec).await.unwrap();

    // Configure multiple providers dynamically before sending prompt
    for (pid, api, url) in [
        ("openai", BrokerLlmApi::OpenAi, "http://127.0.0.1:41001"),
        (
            "anthropic",
            BrokerLlmApi::Anthropic,
            "http://127.0.0.1:41002",
        ),
        ("gemini", BrokerLlmApi::Gemini, "http://127.0.0.1:41003"),
    ] {
        handle
            .set_provider(AcpProviderEndpoint {
                provider_id: pid.into(),
                api_type: api,
                base_url: url.into(),
                headers: vec![("x-ephemeral".into(), "tok".into())],
            })
            .await
            .expect("set_provider");
    }

    // Send prompt with both image_base64 and resource_link fallback attachments
    let attachments = vec![AcpPromptAttachment {
        remote_path: "/tmp/screen.png".into(),
        mime_type: "image/png".into(),
        filename: "screen.png".into(),
        image_base64: Some(common::SAMPLE_PNG_BASE64.into()),
    }];

    let fut = handle.send_prompt_with_attachments("describe screenshot".into(), attachments);
    let (stop_res, events) = collect_until_prompt_done(fut, &mut ev_rx).await;
    assert_eq!(stop_res.unwrap(), "EndTurn");
    assert!(!events.is_empty());

    let methods = harness.logged_methods();
    assert!(methods.contains(&"providers/set".to_string()));
    assert!(methods.contains(&"session/prompt".to_string()));

    handle.close().await;
}

#[tokio::test]
async fn live_acp_v1_and_v2_permission_deny_and_concurrent_cancel_race() {
    if !python_available() {
        return;
    }

    for mode in ["v1", "v2"] {
        let harness = MockAgentHarness::new(&format!("perm_cancel_{mode}"), mode)
            .with_env("MOCK_PERM_MODE", "reject")
            .with_env("MOCK_PROMPT_DELAY_MS", "400");
        let pref = if mode == "v1" {
            AcpProtocolPreference::V1
        } else {
            AcpProtocolPreference::V2
        };
        let spec = harness.launch_spec(pref, &harness.dir);
        let (handle, mut ev_rx) = spawn_mock_acp(spec).await.unwrap();

        let reason = {
            let prompt_fut = handle.send_prompt("slow prompt to cancel".into());
            tokio::pin!(prompt_fut);

            tokio::time::sleep(Duration::from_millis(80)).await;
            handle.cancel();

            tokio::time::timeout(Duration::from_secs(6), &mut prompt_fut)
                .await
                .expect("cancel finishes within 6s")
                .expect("prompt cancel result")
        };
        assert!(
            reason.to_ascii_lowercase().contains("cancel") || reason == "EndTurn",
            "unexpected stop reason on {mode}: {reason}"
        );

        let _ = ev_rx.try_recv();
        assert!(!handle.respond_permission("missing", PermissionDecision::Cancelled));
        handle.close().await;
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_v1_tool_call_and_permission_normalization_preserves_metadata(
        tc_id in "[a-z0-9_-]{1,16}",
        title in ".{1,32}",
        kind in arb_v1_tool_kind(),
        status in arb_v1_tool_status(),
        perm_kind in arb_v1_perm_kind(),
        opt_id in "[a-z0-9_-]{1,12}",
    ) {
        let tcu = v1::schema::ToolCallUpdate::new(
            tc_id.clone(),
            v1::schema::ToolCallUpdateFields::new()
                .title(title.clone())
                .kind(kind)
                .status(status)
                .locations(vec![v1::schema::ToolCallLocation::new(PathBuf::from(
                    "src/lib.rs",
                ))]),
        );
        let upd = v1::schema::SessionUpdate::ToolCallUpdate(tcu);
        let ev = normalize_v1_session_update(&upd).expect("normalized");
        match ev {
            NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id,
                title: got_title,
                kind: got_kind,
                status: got_status,
                locations,
                ..
            } => {
                prop_assert_eq!(tool_call_id, tc_id.clone());
                prop_assert_eq!(got_title.as_deref(), Some(title.as_str()));
                prop_assert!(got_kind.is_some());
                prop_assert!(got_status.is_some());
                prop_assert_eq!(locations, vec!["src/lib.rs"]);
            }
            _ => prop_assert!(false, "expected ToolCallUpdate"),
        }

        let perm_req = v1::schema::RequestPermissionRequest::new(
            "s-1",
            v1::schema::ToolCallUpdate::new(
                tc_id.clone(),
                v1::schema::ToolCallUpdateFields::new().title(title.clone()),
            ),
            vec![v1::schema::PermissionOption::new(
                opt_id.clone(),
                "Option",
                perm_kind,
            )],
        );
        let pev = normalize_v1_permission_request("apr-prop".into(), &perm_req);
        match pev {
            NormalizedSessionEvent::PermissionRequested {
                approval_id,
                tool_call_id,
                title: pt,
                options,
                ..
            } => {
                prop_assert_eq!(approval_id, "apr-prop");
                prop_assert_eq!(tool_call_id, tc_id);
                prop_assert_eq!(pt, title);
                prop_assert_eq!(options.len(), 1);
                prop_assert_eq!(options[0].option_id.as_str(), opt_id.as_str());
            }
            _ => prop_assert!(false, "expected PermissionRequested"),
        }
    }

    #[test]
    fn prop_v2_state_and_notice_normalization_preserves_semantics(
        sev_kind in 0u8..3,
        title in ".{1,24}",
        state_kind in 0u8..3,
    ) {
        let state = match state_kind {
            0 => v2::schema::StateUpdate::Running(v2::schema::RunningStateUpdate::new()),
            1 => v2::schema::StateUpdate::Idle(v2::schema::IdleStateUpdate::new()),
            _ => v2::schema::StateUpdate::RequiresAction(
                v2::schema::RequiresActionStateUpdate::new(),
            ),
        };
        let state_ev =
            normalize_v2_session_update(&v2::schema::SessionUpdate::StateUpdate(state)).unwrap();
        match (state_kind, state_ev) {
            (0, NormalizedSessionEvent::StateChanged { status, .. }) => {
                prop_assert_eq!(status, SessionStatus::Running);
            }
            (1, NormalizedSessionEvent::StateChanged { status, .. }) => {
                prop_assert_eq!(status, SessionStatus::Idle);
            }
            (2, NormalizedSessionEvent::StateChanged { status, .. }) => {
                prop_assert_eq!(status, SessionStatus::WaitingApproval);
            }
            _ => prop_assert!(false, "mismatch state variant"),
        }

        let severity = match sev_kind {
            0 => v2::schema::NoticeSeverity::Info,
            1 => v2::schema::NoticeSeverity::Warning,
            _ => v2::schema::NoticeSeverity::Error,
        };
        let notice = v2::schema::SessionUpdate::Notice(
            v2::schema::Notice::new(severity, title.clone()),
        );
        let nev = normalize_v2_session_update(&notice).unwrap();
        match nev {
            NormalizedSessionEvent::Notice { message, .. } => {
                prop_assert_eq!(message, title);
            }
            _ => prop_assert!(false, "expected Notice"),
        }
    }
}
