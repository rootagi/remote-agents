use proptest::prelude::*;
use ra_proto::{
    AcpProtocolPreference, AgentCapabilitiesSummary, AttachMode, AuthMode, BrokerLlmApi,
    ChannelKind, DaemonRequest, FrameType, MUX_PROTOCOL_VERSION, MuxFrame, NormalizedSessionEvent,
    PermissionMode, read_frame, write_frame,
};
use uuid::Uuid;

#[test]
fn serde_default_fields_preserve_stage1_and_stage2_json_backward_compatibility() {
    // Stage 1/2 SessionCreate JSON omitted `requested_session_id`, `auth_mode`, and `native_codex`
    let legacy_create_json = r#"{
        "SessionCreate": {
            "agent_id": "claude",
            "command": "claude-agent-acp",
            "args": [],
            "cwd": "/srv/repo",
            "additional_directories": [],
            "permission_mode": "ask",
            "extra_env": [],
            "protocol_preference": "auto"
        }
    }"#;
    let req: DaemonRequest =
        serde_json::from_str(legacy_create_json).expect("deserialize legacy SessionCreate");
    match req {
        DaemonRequest::SessionCreate {
            requested_session_id,
            auth_mode,
            native_codex,
            protocol_preference,
            permission_mode,
            ..
        } => {
            assert_eq!(requested_session_id, None);
            assert_eq!(auth_mode, AuthMode::RemoteStorage);
            assert!(!native_codex);
            assert_eq!(protocol_preference, AcpProtocolPreference::Auto);
            assert_eq!(permission_mode, PermissionMode::Ask);
        }
        other => panic!("unexpected req: {other:?}"),
    }

    // Legacy SessionAttach JSON omitted `mode` -> defaults to `AttachMode::ReadOnly`
    let sid = Uuid::new_v4();
    let legacy_attach_json =
        format!(r#"{{ "SessionAttach": {{ "session_id": "{sid}", "after_seq": 42 }} }}"#);
    let attach: DaemonRequest =
        serde_json::from_str(&legacy_attach_json).expect("deserialize legacy SessionAttach");
    assert_eq!(
        attach,
        DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 42,
            mode: AttachMode::ReadOnly,
        }
    );

    // Legacy SessionResume JSON omitted `auth_mode` and `native_codex`
    let legacy_resume_json = format!(
        r#"{{
            "SessionResume": {{
                "session_id": "{sid}",
                "command": "codex-acp",
                "args": [],
                "additional_directories": [],
                "permission_mode": "plan",
                "extra_env": [],
                "protocol_preference": "v1"
            }}
        }}"#
    );
    let resume: DaemonRequest =
        serde_json::from_str(&legacy_resume_json).expect("deserialize legacy SessionResume");
    match resume {
        DaemonRequest::SessionResume {
            auth_mode,
            native_codex,
            permission_mode,
            protocol_preference,
            ..
        } => {
            assert_eq!(auth_mode, AuthMode::RemoteStorage);
            assert!(!native_codex);
            assert_eq!(permission_mode, PermissionMode::Plan);
            assert_eq!(protocol_preference, AcpProtocolPreference::V1);
        }
        other => panic!("unexpected resume: {other:?}"),
    }

    // Legacy AgentCapabilitiesSummary omitted `llm_providers` -> defaults false
    let legacy_caps_json = r#"{
        "protocol_version": 1,
        "agent_name": "gemini",
        "agent_version": "1.0.0",
        "load_session": true,
        "resume_session": false,
        "image_prompt": true,
        "embedded_context": false,
        "auth_methods": ["oauth"]
    }"#;
    let caps: AgentCapabilitiesSummary =
        serde_json::from_str(legacy_caps_json).expect("deserialize legacy capabilities");
    assert!(!caps.llm_providers);
}

#[test]
fn broker_llm_api_env_var_and_url_mappings_are_unique_and_https() {
    let apis = [
        BrokerLlmApi::OpenAi,
        BrokerLlmApi::Anthropic,
        BrokerLlmApi::Gemini,
    ];
    let mut keys = std::collections::HashSet::new();
    let mut bases = std::collections::HashSet::new();
    for api in apis {
        assert!(keys.insert(api.api_key_env()));
        assert!(bases.insert(api.base_url_env()));
        assert!(api.default_upstream_url().starts_with("https://"));
    }
    assert_eq!(BrokerLlmApi::OpenAi.api_key_env(), "OPENAI_API_KEY");
    assert_eq!(BrokerLlmApi::Anthropic.api_key_env(), "ANTHROPIC_API_KEY");
    assert_eq!(BrokerLlmApi::Gemini.api_key_env(), "GEMINI_API_KEY");
    assert_eq!(BrokerLlmApi::OpenAi.base_url_env(), "OPENAI_BASE_URL");
    assert_eq!(BrokerLlmApi::Anthropic.base_url_env(), "ANTHROPIC_BASE_URL");
    assert_eq!(
        BrokerLlmApi::Gemini.base_url_env(),
        "GOOGLE_GEMINI_BASE_URL"
    );
}

#[tokio::test]
async fn fragmented_one_byte_trickle_stream_decodes_multiplexed_frames_identically() {
    let frames = vec![
        MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION).unwrap(),
        MuxFrame::encode(0, FrameType::Ping, &12345_u64).unwrap(),
        MuxFrame::encode(
            0,
            FrameType::SessionEvent,
            &NormalizedSessionEvent::TurnCompleted {
                stop_reason: "EndTurn".into(),
            },
        )
        .unwrap(),
        MuxFrame::raw(1, FrameType::StreamData, vec![9, 8, 7, 6]).unwrap(),
        MuxFrame::raw(2, FrameType::StreamClose, vec![]).unwrap(),
    ];

    let mut wire = Vec::new();
    for f in &frames {
        write_frame(&mut wire, f).await.unwrap();
    }

    // Feed 1 byte at a time via async duplex pipe to simulate worst-case TCP segmentation
    let (mut writer, mut reader) = tokio::io::duplex(256);
    tokio::spawn(async move {
        use tokio::io::AsyncWriteExt;
        for byte in wire {
            writer.write_all(&[byte]).await.unwrap();
        }
    });

    for expected in frames {
        let got = read_frame(&mut reader).await.unwrap().unwrap();
        assert_eq!(got, expected);
    }
    assert!(read_frame(&mut reader).await.unwrap().is_none());
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_channel_kind_parity_is_exhaustive_and_consistent(ch in any::<u32>()) {
        let kind = ChannelKind::classify(ch);
        if ch == 0 {
            prop_assert_eq!(kind, ChannelKind::Control);
        } else if ch % 2 == 1 {
            prop_assert_eq!(kind, ChannelKind::ClientData);
        } else {
            prop_assert_eq!(kind, ChannelKind::DaemonBroker);
        }
    }
}
