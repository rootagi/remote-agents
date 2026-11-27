use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{v1, v2};
use proptest::prelude::*;
use ra_acp::{
    normalize_v1_permission_request, normalize_v1_session_update, normalize_v2_permission_request,
    normalize_v2_session_update, summarize_v1_capabilities, summarize_v2_capabilities,
};
use ra_proto::{
    NormalizedSessionEvent, PermissionOptionKindLite, SessionStatus, ToolCallKindLite,
    ToolCallStatusLite,
};

#[test]
fn v1_initialize_session_update_and_permission_json_wire_roundtrips() {
    let init_json = r#"{
        "protocolVersion": 1,
        "agentInfo": { "name": "claude-agent-acp", "version": "0.18.0", "title": "Claude Code" },
        "agentCapabilities": {
            "loadSession": true,
            "promptCapabilities": { "image": true, "audio": false, "embeddedContext": true },
            "mcpCapabilities": { "http": true, "sse": true },
            "sessionCapabilities": { "resume": {} },
            "providers": {}
        },
        "authMethods": [
            { "type": "agent", "id": "oauth", "name": "Login with Anthropic" }
        ]
    }"#;

    let init_resp: v1::schema::InitializeResponse =
        serde_json::from_str(init_json).expect("deserialize v1 InitializeResponse JSON");
    assert_eq!(init_resp.protocol_version, ProtocolVersion::V1);
    let summary = summarize_v1_capabilities(&init_resp);
    assert_eq!(summary.protocol_version, 1);
    assert_eq!(summary.agent_name.as_deref(), Some("Claude Code"));
    assert!(summary.load_session);
    assert!(summary.resume_session);
    assert!(summary.image_prompt);
    assert!(summary.embedded_context);
    assert!(summary.llm_providers);
    assert_eq!(summary.auth_methods, vec!["oauth"]);

    let msg_upd: v1::schema::SessionUpdate = serde_json::from_str(
        r#"{
            "sessionUpdate": "agent_message_chunk",
            "content": { "type": "text", "text": "Wire JSON ok" }
        }"#,
    )
    .unwrap();
    assert_eq!(
        normalize_v1_session_update(&msg_upd),
        Some(NormalizedSessionEvent::MessageChunk {
            text: "Wire JSON ok".into()
        })
    );

    let perm_req: v1::schema::RequestPermissionRequest = serde_json::from_str(
        r#"{
            "sessionId": "s-wire-1",
            "toolCall": {
                "toolCallId": "tc-wire-1",
                "title": "Edit README",
                "kind": "edit",
                "status": "pending",
                "locations": [{"path": "/srv/README.md", "line": 12}]
            },
            "options": [
                {"optionId": "allow_once", "name": "Allow Once", "kind": "allow_once"},
                {"optionId": "reject_once", "name": "Reject Once", "kind": "reject_once"}
            ]
        }"#,
    )
    .unwrap();
    match normalize_v1_permission_request("apr-wire-1".into(), &perm_req) {
        NormalizedSessionEvent::PermissionRequested {
            approval_id,
            tool_call_id,
            title,
            kind,
            locations,
            options,
        } => {
            assert_eq!(approval_id, "apr-wire-1");
            assert_eq!(tool_call_id, "tc-wire-1");
            assert_eq!(title, "Edit README");
            assert_eq!(kind, ToolCallKindLite::Edit);
            assert_eq!(locations, vec!["/srv/README.md"]);
            assert_eq!(options[0].kind, PermissionOptionKindLite::AllowOnce);
            assert_eq!(options[1].kind, PermissionOptionKindLite::RejectOnce);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn v2_initialize_session_update_and_permission_json_wire_roundtrips() {
    let init_json = r#"{
        "protocolVersion": 2,
        "info": { "name": "codex-acp", "version": "2.1.0", "title": "Codex v2" },
        "capabilities": {
            "providers": {},
            "session": {
                "list": {},
                "prompt": { "image": {}, "embeddedContext": {} },
                "additionalDirectories": {}
            }
        },
        "authMethods": [
            { "type": "agent", "methodId": "openai-key", "name": "OpenAI API Key" }
        ]
    }"#;

    let init_resp: v2::schema::InitializeResponse =
        serde_json::from_str(init_json).expect("deserialize v2 InitializeResponse JSON");
    let summary = summarize_v2_capabilities(&init_resp);
    assert_eq!(summary.protocol_version, 2);
    assert_eq!(summary.agent_name.as_deref(), Some("Codex v2"));
    assert!(summary.load_session);
    assert!(summary.resume_session);
    assert!(summary.image_prompt);
    assert!(summary.embedded_context);
    assert!(summary.llm_providers);
    assert_eq!(summary.auth_methods, vec!["openai-key"]);

    let tc_upd: v2::schema::SessionUpdate = serde_json::from_str(
        r#"{
            "sessionUpdate": "tool_call_update",
            "toolCallId": "tc-v2-1",
            "title": "Run clippy",
            "kind": "execute",
            "status": "completed",
            "locations": [{"path": "/srv/Cargo.toml"}]
        }"#,
    )
    .unwrap();
    assert_eq!(
        normalize_v2_session_update(&tc_upd),
        Some(NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc-v2-1".into(),
            title: Some("Run clippy".into()),
            kind: Some(ToolCallKindLite::Execute),
            status: Some(ToolCallStatusLite::Completed),
            detail: None,
            locations: vec!["/srv/Cargo.toml".into()],
        })
    );

    let state_upd: v2::schema::SessionUpdate =
        serde_json::from_str(r#"{ "sessionUpdate": "state_update", "state": "running" }"#).unwrap();
    assert_eq!(
        normalize_v2_session_update(&state_upd),
        Some(NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: None
        })
    );

    let perm_req: v2::schema::RequestPermissionRequest = serde_json::from_str(
        r#"{
            "sessionId": "s-v2",
            "title": "Run git status",
            "subject": {
                "type": "command",
                "toolCallId": "tc-cmd-1",
                "command": "git status",
                "cwd": "/srv/repo"
            },
            "options": [
                { "optionId": "allow_always", "name": "Always", "kind": "allow_always" }
            ]
        }"#,
    )
    .unwrap();
    match normalize_v2_permission_request("apr-v2-cmd".into(), &perm_req) {
        NormalizedSessionEvent::PermissionRequested {
            approval_id,
            tool_call_id,
            kind,
            locations,
            options,
            ..
        } => {
            assert_eq!(approval_id, "apr-v2-cmd");
            assert_eq!(tool_call_id, "tc-cmd-1");
            assert_eq!(kind, ToolCallKindLite::Execute);
            assert_eq!(locations, vec!["/srv/repo"]);
            assert_eq!(options[0].kind, PermissionOptionKindLite::AllowAlways);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn set_provider_request_serializes_cleanly_for_openai_anthropic_gemini_and_custom() {
    for proto in [
        v2::schema::LlmProtocol::OpenAi,
        v2::schema::LlmProtocol::Anthropic,
        v2::schema::LlmProtocol::Other("gemini".into()),
    ] {
        let req =
            v2::schema::SetProviderRequest::new("custom-prov", proto, "http://127.0.0.1:42000");
        let serialized = serde_json::to_string(&req).unwrap();
        assert!(serialized.contains("127.0.0.1:42000"));
        let decoded: v2::schema::SetProviderRequest = serde_json::from_str(&serialized).unwrap();
        assert_eq!(decoded.base_url, "http://127.0.0.1:42000");
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_v1_and_v2_text_chunks_roundtrip_via_json_without_loss(
        text in ".{0,64}",
        chunk_kind in 0u8..3,
    ) {
        let content = v1::schema::ContentChunk::new(v1::schema::ContentBlock::Text(
            v1::schema::TextContent::new(text.clone()),
        ));
        let upd = match chunk_kind {
            0 => v1::schema::SessionUpdate::UserMessageChunk(content),
            1 => v1::schema::SessionUpdate::AgentMessageChunk(content),
            _ => v1::schema::SessionUpdate::AgentThoughtChunk(content),
        };
        let wire = serde_json::to_string(&upd).unwrap();
        let back: v1::schema::SessionUpdate = serde_json::from_str(&wire).unwrap();
        let ev = normalize_v1_session_update(&back).unwrap();
        match (chunk_kind, ev) {
            (0, NormalizedSessionEvent::UserMessage { text: got }) => prop_assert_eq!(got, text),
            (1, NormalizedSessionEvent::MessageChunk { text: got }) => prop_assert_eq!(got, text),
            (_, NormalizedSessionEvent::ThoughtChunk { text: got }) => prop_assert_eq!(got, text),
            _ => prop_assert!(false, "unexpected event variant"),
        }
    }
}
