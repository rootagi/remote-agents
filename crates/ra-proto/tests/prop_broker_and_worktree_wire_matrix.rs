use proptest::prelude::*;
use ra_proto::{
    AttachmentRef, BrokerEndpointInfo, BrokerLlmApi, BrokerProviderRequest, ChannelKind,
    DaemonRequest, DaemonResponse, FrameType, MuxFrame, StreamOpenMeta, WorktreeEntry,
    WorktreeSpec, sanitize_terminal_text,
};
use uuid::Uuid;

fn arb_worktree_spec() -> impl Strategy<Value = WorktreeSpec> {
    (
        proptest::option::of("[a-zA-Z0-9._-]{1,20}"),
        proptest::option::of("[a-zA-Z0-9/_-]{1,24}"),
        any::<bool>(),
    )
        .prop_map(|(name, branch, create_branch)| WorktreeSpec {
            name,
            branch,
            create_branch,
        })
}

fn arb_broker_provider_req() -> impl Strategy<Value = BrokerProviderRequest> {
    (
        prop_oneof![Just("openai"), Just("anthropic"), Just("gemini")],
        prop_oneof![
            Just(BrokerLlmApi::OpenAi),
            Just(BrokerLlmApi::Anthropic),
            Just(BrokerLlmApi::Gemini),
        ],
        "[a-zA-Z0-9_-]{8,32}",
        proptest::option::of("https://[a-z0-9.]{3,16}/v1"),
    )
        .prop_map(
            |(provider_id, api_type, ephemeral_token, upstream_base_url)| BrokerProviderRequest {
                provider_id: provider_id.into(),
                api_type,
                ephemeral_token,
                upstream_base_url,
            },
        )
}

#[test]
fn broker_endpoint_info_and_worktree_entry_json_and_postcard_symmetry() {
    let sid = Uuid::new_v4();
    let resp = DaemonResponse::BrokerReady {
        session_id: sid,
        endpoints: vec![
            BrokerEndpointInfo {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                listen_url: "http://127.0.0.1:45123".into(),
                env_var_name: "OPENAI_API_KEY".into(),
                base_url_env_var: "OPENAI_BASE_URL".into(),
            },
            BrokerEndpointInfo {
                provider_id: "anthropic".into(),
                api_type: BrokerLlmApi::Anthropic,
                listen_url: "http://127.0.0.1:45124".into(),
                env_var_name: "ANTHROPIC_API_KEY".into(),
                base_url_env_var: "ANTHROPIC_BASE_URL".into(),
            },
        ],
    };

    let frame = MuxFrame::encode(0, FrameType::ControlResponse, &resp).unwrap();
    let decoded: DaemonResponse = frame.decode().unwrap();
    assert_eq!(decoded, resp);

    let wt_resp = DaemonResponse::WorktreeList(vec![
        WorktreeEntry {
            path: "/srv/repo".into(),
            branch: Some("main".into()),
            head: "0123456789abcdef".into(),
            locked: false,
        },
        WorktreeEntry {
            path: "/tmp/wt-locked".into(),
            branch: None,
            head: "fedcba9876543210".into(),
            locked: true,
        },
    ]);
    let f2 = MuxFrame::encode(0, FrameType::ControlResponse, &wt_resp).unwrap();
    let dec2: DaemonResponse = f2.decode().unwrap();
    assert_eq!(dec2, wt_resp);
}

#[test]
fn attachment_ref_and_stream_open_meta_preserve_arbitrary_filenames_and_mime_types() {
    let sid = Uuid::new_v4();
    let aid = Uuid::new_v4();
    let att = AttachmentRef {
        remote_path: "/home/user/.local/share/remote-agents/att/1/architecture.png".into(),
        mime_type: "image/png".into(),
        filename: "architecture.png".into(),
    };
    let req = DaemonRequest::SessionSendPromptWithAttachments {
        session_id: sid,
        text: "inspect screenshot".into(),
        attachments: vec![att.clone()],
    };
    let frame = MuxFrame::encode(0, FrameType::ControlRequest, &req).unwrap();
    let back: DaemonRequest = frame.decode().unwrap();
    assert_eq!(back, req);

    let open = StreamOpenMeta::AttachmentUpload {
        session_id: sid,
        attachment_id: aid,
        filename: att.filename,
        mime_type: att.mime_type,
        size_bytes: 1_048_576,
    };
    let oframe = MuxFrame::encode(5, FrameType::StreamOpen, &open).unwrap();
    assert_eq!(
        ChannelKind::classify(oframe.channel_id),
        ChannelKind::ClientData
    );
    assert_eq!(oframe.decode::<StreamOpenMeta>().unwrap(), open);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_worktree_create_and_broker_register_roundtrip_both_encodings(
        repo_path in "/[a-z0-9/_-]{2,24}",
        spec in arb_worktree_spec(),
        sid_bytes in any::<[u8; 16]>(),
        providers in proptest::collection::vec(arb_broker_provider_req(), 1..4),
    ) {
        let sid = Uuid::from_bytes(sid_bytes);
        let wt_req = DaemonRequest::WorktreeCreate {
            repo_path: repo_path.clone(),
            spec,
        };
        let f1 = MuxFrame::encode(0, FrameType::ControlRequest, &wt_req).unwrap();
        let d1: DaemonRequest = f1.decode().unwrap();
        prop_assert_eq!(d1.clone(), wt_req.clone());
        let json1 = serde_json::to_string(&wt_req).unwrap();
        let jdec1: DaemonRequest = serde_json::from_str(&json1).unwrap();
        prop_assert_eq!(jdec1, d1);

        let br_req = DaemonRequest::BrokerRegister {
            session_id: sid,
            providers,
        };
        let f2 = MuxFrame::encode(0, FrameType::ControlRequest, &br_req).unwrap();
        let d2: DaemonRequest = f2.decode().unwrap();
        prop_assert_eq!(d2.clone(), br_req.clone());
        let json2 = serde_json::to_string(&br_req).unwrap();
        let jdec2: DaemonRequest = serde_json::from_str(&json2).unwrap();
        prop_assert_eq!(jdec2, d2);
    }

    #[test]
    fn prop_sanitizer_neutralizes_nested_csi_osc_sequences_and_preserves_utf8(
        safe_left in "([a-zA-Z0-9_., -]|café|日本語){0,16}",
        safe_right in "([a-zA-Z0-9_., -]|🚀|αβ){0,16}",
        csi_param in "[0-9;]{1,8}",
        osc_payload in "[a-zA-Z0-9=/:.-]{1,16}",
    ) {
        let payload = format!(
            "{safe_left}\x1b[{csi_param}m\x1b]8;;{osc_payload}\x07{safe_right}\x1b]8;;\x1b\\"
        );
        let clean = sanitize_terminal_text(&payload);
        let expected = format!("{safe_left}{safe_right}");
        prop_assert_eq!(clean, expected);
    }
}
