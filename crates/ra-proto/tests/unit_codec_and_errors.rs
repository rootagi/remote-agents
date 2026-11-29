use ra_proto::{
    AcpProtocolPreference, AgentCapabilitiesSummary, AgentInstallResult, AgentPreflightStatus,
    AttachMode, AttachmentInput, AttachmentRef, AttachmentRole, AuditAction, AuditEntry, AuthMode,
    AuthProbeResult, BrokerEndpointInfo, BrokerLlmApi, BrokerProviderRequest, ChannelKind,
    DaemonRequest, DaemonResponse, DaemonStatusInfo, FrameType, HostEnvStatus,
    MAX_ATTACHMENT_BYTES, MAX_FRAME_LEN, MAX_STREAM_CHUNK_BYTES, MUX_PROTOCOL_VERSION, MuxFrame,
    NormalizedSessionEvent, PermissionDecision, PermissionMode, PermissionOptionKindLite,
    PermissionOptionSummary, PromptAck, ProtoError, RpcEnvelope, RpcReply, SequencedEvent,
    SessionStatus, SessionSummary, SshBackendKind, StreamOpenMeta, ToolCallKindLite,
    ToolCallStatusLite, WireError, WireErrorCode, WorkspaceInfo, WorktreeSpec, read_frame,
    write_frame,
};
use std::io::Cursor;
use tokio::io::{AsyncWriteExt, duplex};
use uuid::Uuid;

#[test]
fn mux_protocol_constants_match_stage3_spec() {
    assert_eq!(MUX_PROTOCOL_VERSION, 3);
    assert_eq!(MAX_FRAME_LEN, 16 * 1024 * 1024);
    assert_eq!(MAX_ATTACHMENT_BYTES, 10 * 1024 * 1024);
    assert_eq!(MAX_STREAM_CHUNK_BYTES, 256 * 1024);
}

#[test]
fn frame_type_try_from_exhaustive_byte_table() {
    for b in 0u8..=255 {
        let parsed = FrameType::try_from(b);
        match b {
            1 => assert_eq!(parsed.unwrap(), FrameType::Hello),
            2 => assert_eq!(parsed.unwrap(), FrameType::ControlRequest),
            3 => assert_eq!(parsed.unwrap(), FrameType::ControlResponse),
            4 => assert_eq!(parsed.unwrap(), FrameType::SessionEvent),
            5 => assert_eq!(parsed.unwrap(), FrameType::Ping),
            6 => assert_eq!(parsed.unwrap(), FrameType::Pong),
            7 => assert_eq!(parsed.unwrap(), FrameType::StreamOpen),
            8 => assert_eq!(parsed.unwrap(), FrameType::StreamData),
            9 => assert_eq!(parsed.unwrap(), FrameType::StreamClose),
            10 => assert_eq!(parsed.unwrap(), FrameType::StreamError),
            other => {
                let err = parsed.unwrap_err();
                assert!(matches!(err, ProtoError::UnknownFrameType(v) if v == other));
            }
        }
    }
}

#[test]
fn channel_kind_parity_across_range_and_boundaries() {
    assert_eq!(ChannelKind::classify(0), ChannelKind::Control);
    for ch in 1u32..=500 {
        let expected = if ch % 2 == 1 {
            ChannelKind::ClientData
        } else {
            ChannelKind::DaemonBroker
        };
        assert_eq!(ChannelKind::classify(ch), expected, "channel {ch}");
    }
    assert_eq!(ChannelKind::classify(u32::MAX), ChannelKind::ClientData);
    assert_eq!(
        ChannelKind::classify(u32::MAX - 1),
        ChannelKind::DaemonBroker
    );
}

#[test]
fn wire_error_code_exit_codes_match_spec() {
    let table = [
        (WireErrorCode::InvalidRequest, 2),
        (WireErrorCode::Unauthorized, 10),
        (WireErrorCode::AuthRequired, 12),
        (WireErrorCode::WorkspaceMissing, 13),
        (WireErrorCode::WorkspaceBoundaryViolation, 13),
        (WireErrorCode::AgentUnavailable, 14),
        (WireErrorCode::ProtocolMismatch, 14),
        (WireErrorCode::NotFound, 15),
        (WireErrorCode::AgentExited, 15),
        (WireErrorCode::Conflict, 15),
        (WireErrorCode::Internal, 1),
    ];
    for (code, expected) in table {
        assert_eq!(code.exit_code(), expected, "code={code:?}");
    }
}

#[test]
fn wire_error_display_and_detail_formatting() {
    let err = WireError::new(WireErrorCode::Conflict, "session locked");
    assert_eq!(err.to_string(), "Conflict: session locked");
    assert!(err.detail.is_none());

    let detailed = err.with_detail("held by client 123");
    assert_eq!(
        detailed.to_string(),
        "Conflict: session locked (held by client 123)"
    );
    let _: &dyn std::error::Error = &detailed;
}

#[test]
fn mux_frame_rejects_oversized_payload_on_encode_and_raw() {
    let oversized = vec![0xABu8; MAX_FRAME_LEN + 1];
    let raw_err = MuxFrame::raw(1, FrameType::StreamData, oversized.clone()).unwrap_err();
    assert!(matches!(
        raw_err,
        ProtoError::FrameTooLarge {
            size,
            max
        } if size == MAX_FRAME_LEN + 1 && max == MAX_FRAME_LEN
    ));

    let enc_err = MuxFrame::encode(1, FrameType::ControlRequest, &oversized).unwrap_err();
    assert!(matches!(enc_err, ProtoError::FrameTooLarge { .. }));

    let boundary = vec![0x55u8; MAX_FRAME_LEN];
    let ok = MuxFrame::raw(2, FrameType::StreamData, boundary).unwrap();
    assert_eq!(ok.payload.len(), MAX_FRAME_LEN);
}

#[tokio::test]
async fn write_frame_rejects_oversized_frame_without_writing_corrupt_header() {
    let (mut tx, mut rx) = duplex(128);
    let huge = MuxFrame {
        channel_id: 2,
        frame_type: FrameType::StreamData,
        payload: vec![0u8; MAX_FRAME_LEN + 1],
    };
    let err = write_frame(&mut tx, &huge).await.unwrap_err();
    assert!(matches!(err, ProtoError::FrameTooLarge { .. }));
    drop(tx);
    assert!(read_frame(&mut rx).await.unwrap().is_none());
}

#[tokio::test]
async fn read_frame_returns_unexpected_eof_for_every_truncated_header_length() {
    for prefix_len in 1usize..=8 {
        let bytes = vec![0u8; prefix_len];
        let mut cursor = Cursor::new(bytes);
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(
            matches!(err, ProtoError::UnexpectedEof),
            "prefix_len={prefix_len} gave {err:?}"
        );
    }
}

#[tokio::test]
async fn read_frame_returns_unexpected_eof_when_payload_is_truncated() {
    let frame = MuxFrame::raw(5, FrameType::StreamData, vec![1, 2, 3, 4, 5, 6, 7, 8]).unwrap();
    let mut raw = Vec::new();
    write_frame(&mut raw, &frame).await.unwrap();
    for cut in 9..raw.len() {
        let mut cursor = Cursor::new(&raw[..cut]);
        let err = read_frame(&mut cursor).await.unwrap_err();
        assert!(matches!(err, ProtoError::UnexpectedEof), "cut={cut}");
    }
}

#[tokio::test]
async fn read_frame_handles_zero_length_frames_and_back_to_back_streams() {
    let frames = vec![
        MuxFrame::raw(0, FrameType::Ping, Vec::new()).unwrap(),
        MuxFrame::raw(0, FrameType::Pong, Vec::new()).unwrap(),
        MuxFrame::raw(1, FrameType::StreamClose, Vec::new()).unwrap(),
        MuxFrame::raw(2, FrameType::StreamData, b"sse: data".to_vec()).unwrap(),
        MuxFrame::raw(2, FrameType::StreamClose, Vec::new()).unwrap(),
    ];

    let mut wire = Vec::new();
    for f in &frames {
        write_frame(&mut wire, f).await.unwrap();
    }

    let mut cursor = Cursor::new(wire);
    for expected in &frames {
        let got = read_frame(&mut cursor).await.unwrap().unwrap();
        assert_eq!(&got, expected);
    }
    assert!(read_frame(&mut cursor).await.unwrap().is_none());
}

#[tokio::test]
async fn read_frame_rejects_unknown_frame_type_byte_on_wire() {
    let (mut tx, mut rx) = duplex(64);
    tx.write_all(&0u32.to_be_bytes()).await.unwrap();
    tx.write_all(&0u32.to_be_bytes()).await.unwrap();
    tx.write_all(&[0x7Fu8]).await.unwrap();
    let err = read_frame(&mut rx).await.unwrap_err();
    assert!(matches!(err, ProtoError::UnknownFrameType(0x7F)));
}

#[test]
fn stream_open_meta_all_variants_postcard_and_json_round_trip() {
    let sid = Uuid::now_v7();
    let aid = Uuid::new_v4();
    let metas = vec![
        StreamOpenMeta::BrokerHttpRequest {
            session_id: sid,
            target_provider: "openai".into(),
            method: "POST".into(),
            path_and_query: "/v1/responses?stream=true".into(),
            headers: vec![
                ("content-type".into(), "application/json".into()),
                ("accept".into(), "text/event-stream".into()),
            ],
        },
        StreamOpenMeta::BrokerHttpResponse {
            status: 200,
            headers: vec![("content-type".into(), "text/event-stream".into())],
        },
        StreamOpenMeta::AttachmentUpload {
            session_id: sid,
            attachment_id: aid,
            filename: "diagram.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 123_456,
        },
    ];

    for meta in metas {
        let frame = MuxFrame::encode(2, FrameType::StreamOpen, &meta).unwrap();
        let decoded: StreamOpenMeta = frame.decode().unwrap();
        assert_eq!(decoded, meta);
        let json = serde_json::to_string(&meta).unwrap();
        let from_json: StreamOpenMeta = serde_json::from_str(&json).unwrap();
        assert_eq!(from_json, meta);
    }
}

#[test]
fn broker_llm_api_env_and_upstream_mappings() {
    assert_eq!(BrokerLlmApi::OpenAi.api_key_env(), "OPENAI_API_KEY");
    assert_eq!(BrokerLlmApi::OpenAi.base_url_env(), "OPENAI_BASE_URL");
    assert_eq!(
        BrokerLlmApi::OpenAi.default_upstream_url(),
        "https://api.openai.com"
    );

    assert_eq!(BrokerLlmApi::Anthropic.api_key_env(), "ANTHROPIC_API_KEY");
    assert_eq!(BrokerLlmApi::Anthropic.base_url_env(), "ANTHROPIC_BASE_URL");
    assert_eq!(
        BrokerLlmApi::Anthropic.default_upstream_url(),
        "https://api.anthropic.com"
    );

    assert_eq!(BrokerLlmApi::Gemini.api_key_env(), "GEMINI_API_KEY");
    assert_eq!(
        BrokerLlmApi::Gemini.base_url_env(),
        "GOOGLE_GEMINI_BASE_URL"
    );
    assert_eq!(
        BrokerLlmApi::Gemini.default_upstream_url(),
        "https://generativelanguage.googleapis.com"
    );
}

#[test]
fn all_daemon_request_variants_round_trip_postcard_and_json() {
    let sid = Uuid::now_v7();
    let aid = Uuid::new_v4();
    let requests = vec![
        DaemonRequest::Ping,
        DaemonRequest::Status,
        DaemonRequest::Shutdown,
        DaemonRequest::WorkspaceInspect {
            path: "~/repo".into(),
        },
        DaemonRequest::AgentPreflight {
            agent_id: "codex".into(),
            command: "npx".into(),
            args: vec!["-y".into(), "@agentclientprotocol/codex-acp".into()],
            env_allowlist: vec!["OPENAI_API_KEY".into()],
            protocol_preference: AcpProtocolPreference::Auto,
        },
        DaemonRequest::AgentInstall {
            agent_id: "claude".into(),
            command: "claude-agent-acp".into(),
            npm_package: Some("@agentclientprotocol/claude-agent-acp".into()),
            binary_url: Some("https://example.invalid/bin".into()),
            sha256: Some("deadbeef".into()),
        },
        DaemonRequest::AuthStatus {
            agent_id: "antigravity".into(),
            command: "agy".into(),
            args: vec!["acp".into()],
            env_allowlist: vec!["GEMINI_API_KEY".into()],
        },
        DaemonRequest::AuthLogout {
            agent_id: "codex".into(),
        },
        DaemonRequest::SessionCreate {
            agent_id: "codex".into(),
            command: "codex".into(),
            args: vec!["app-server".into()],
            cwd: "/home/alice/repo".into(),
            additional_directories: vec!["../shared".into()],
            permission_mode: PermissionMode::AcceptEdits,
            extra_env: vec![("NO_BROWSER".into(), "1".into())],
            protocol_preference: AcpProtocolPreference::V2,
            requested_session_id: Some(sid),
            auth_mode: AuthMode::LocalBroker,
            native_codex: true,
        },
        DaemonRequest::SessionResume {
            session_id: sid,
            command: "claude-agent-acp".into(),
            args: vec![],
            additional_directories: vec![],
            permission_mode: PermissionMode::Plan,
            extra_env: vec![],
            protocol_preference: AcpProtocolPreference::V1,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        },
        DaemonRequest::SessionList {
            include_closed: true,
        },
        DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 42,
            mode: AttachMode::Takeover,
        },
        DaemonRequest::SessionTakeover { session_id: sid },
        DaemonRequest::SessionDetach { session_id: sid },
        DaemonRequest::SessionSendPrompt {
            session_id: sid,
            text: "fix tests".into(),
        },
        DaemonRequest::SessionSendPromptWithAttachments {
            session_id: sid,
            text: "inspect screenshot".into(),
            attachments: vec![AttachmentRef {
                remote_path: "/tmp/shot.png".into(),
                mime_type: "image/png".into(),
                filename: "shot.png".into(),
            }],
        },
        DaemonRequest::SessionCancel { session_id: sid },
        DaemonRequest::SessionStop { session_id: sid },
        DaemonRequest::SessionRespondPermission {
            session_id: sid,
            approval_id: "apr_1".into(),
            decision: PermissionDecision::Selected("allow_once".into()),
        },
        DaemonRequest::WorktreeCreate {
            repo_path: "/srv/repo".into(),
            spec: WorktreeSpec {
                name: Some("feat-a".into()),
                branch: Some("feat/a".into()),
                create_branch: true,
            },
        },
        DaemonRequest::WorktreeRemove {
            worktree_path: "/tmp/wt/feat-a".into(),
            force: true,
        },
        DaemonRequest::WorktreeList {
            repo_path: "/srv/repo".into(),
        },
        DaemonRequest::AttachmentCommit {
            session_id: sid,
            attachment_id: aid,
        },
        DaemonRequest::BrokerRegister {
            session_id: sid,
            providers: vec![BrokerProviderRequest {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                ephemeral_token: "tok_ephemeral".into(),
                upstream_base_url: None,
            }],
        },
    ];

    for (idx, req) in requests.into_iter().enumerate() {
        let env = RpcEnvelope {
            request_id: idx as u64 + 1,
            request: req.clone(),
        };
        let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
        let decoded: RpcEnvelope = frame.decode().unwrap();
        assert_eq!(decoded, env);
        let json = serde_json::to_string(&req).unwrap();
        let back: DaemonRequest = serde_json::from_str(&json).unwrap();
        assert_eq!(back, req);
    }
}

#[test]
fn all_daemon_response_and_event_variants_round_trip() {
    let sid = Uuid::now_v7();
    let summary = SessionSummary {
        ra_session_id: sid,
        agent_id: "claude".into(),
        upstream_session_id: Some("up_1".into()),
        workspace_cwd: "/repo".into(),
        title: Some("Fix bug".into()),
        status: SessionStatus::WaitingApproval,
        permission_mode: PermissionMode::Ask,
        created_at_ms: 1000,
        updated_at_ms: 2000,
        last_seq: 9,
    };
    let events = vec![
        NormalizedSessionEvent::SessionCreated {
            agent_id: "claude".into(),
            upstream_session_id: "up_1".into(),
            cwd: "/repo".into(),
        },
        NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: Some("running".into()),
        },
        NormalizedSessionEvent::UserMessage {
            text: "hello".into(),
        },
        NormalizedSessionEvent::MessageChunk {
            text: "world".into(),
        },
        NormalizedSessionEvent::ThoughtChunk {
            text: "thinking".into(),
        },
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc1".into(),
            title: Some("cargo test".into()),
            kind: Some(ToolCallKindLite::Execute),
            status: Some(ToolCallStatusLite::Completed),
            detail: Some("ok".into()),
            locations: vec!["src/lib.rs".into()],
        },
        NormalizedSessionEvent::PlanUpdate {
            entries: vec!["step 1".into(), "step 2".into()],
        },
        NormalizedSessionEvent::PermissionRequested {
            approval_id: "apr_1".into(),
            tool_call_id: "tc2".into(),
            title: "Run rm".into(),
            kind: ToolCallKindLite::Delete,
            locations: vec!["tmp.txt".into()],
            options: vec![PermissionOptionSummary {
                option_id: "allow".into(),
                name: "Allow once".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            }],
        },
        NormalizedSessionEvent::PermissionResolved {
            approval_id: "apr_1".into(),
            decision: PermissionDecision::Cancelled,
        },
        NormalizedSessionEvent::TurnCompleted {
            stop_reason: "end_turn".into(),
        },
        NormalizedSessionEvent::Notice {
            level: "warn".into(),
            message: "high memory".into(),
        },
        NormalizedSessionEvent::AuthRequired {
            message: "login expired".into(),
        },
        NormalizedSessionEvent::AgentExited {
            exit_code: Some(1),
            stderr_tail: "boom".into(),
        },
        NormalizedSessionEvent::ControllerChanged {
            new_controller: Some("c2".into()),
            reason: "takeover".into(),
        },
        NormalizedSessionEvent::DetachedByTakeover {
            by_client: "c2".into(),
        },
        NormalizedSessionEvent::BrokerDisconnected {
            message: "closed".into(),
        },
    ];

    let seq_events: Vec<SequencedEvent> = events
        .into_iter()
        .enumerate()
        .map(|(i, event)| SequencedEvent {
            session_id: sid,
            seq: i as u64 + 1,
            timestamp_ms: 1000 + i as i64,
            event,
        })
        .collect();

    let responses = vec![
        DaemonResponse::Pong {
            version: "0.1.0".into(),
        },
        DaemonResponse::Status(DaemonStatusInfo {
            daemon_version: "0.1.0".into(),
            host_id: "abcdef".into(),
            hostname: "devbox".into(),
            uid: 1000,
            pid: 4242,
            socket_path: "/run/user/1000/daemon.sock".into(),
            active_sessions: 2,
            env_status: HostEnvStatus {
                linger_enabled: Some(true),
                kill_user_processes: Some(false),
                node_version: Some("v22.11.0".into()),
                shell: "/bin/bash".into(),
            },
            binary_sha256: Some("deadbeef".repeat(8)),
        }),
        DaemonResponse::ShutdownAck,
        DaemonResponse::Workspace(WorkspaceInfo {
            requested_path: "~/repo".into(),
            canonical_path: "/home/alice/repo".into(),
            exists: true,
            is_dir: true,
            readable: true,
            writable: true,
            git_root: Some("/home/alice/repo".into()),
            git_branch: Some("main".into()),
            git_dirty: Some(false),
            git_ahead: Some(1),
            git_behind: Some(0),
            git_changed_files: Some(0),
            preferred_agent: Some("codex".into()),
            additional_directories: vec!["/home/alice/shared".into()],
            allow_read_outside_workspace: true,
        }),
        DaemonResponse::AgentPreflight(AgentPreflightStatus {
            agent_id: "codex".into(),
            command_found: true,
            resolved_command: Some("/usr/bin/codex".into()),
            capabilities: Some(AgentCapabilitiesSummary {
                protocol_version: 2,
                agent_name: Some("codex".into()),
                agent_version: Some("2.0".into()),
                load_session: true,
                resume_session: true,
                image_prompt: true,
                embedded_context: true,
                llm_providers: true,
                auth_methods: vec!["chatgpt".into()],
            }),
            auth_hint: Some("hint".into()),
            error: None,
        }),
        DaemonResponse::AgentInstalled(AgentInstallResult {
            agent_id: "codex".into(),
            installed: true,
            method: "npm".into(),
            resolved_command: Some("/home/alice/.local/bin/codex".into()),
            message: "ok".into(),
        }),
        DaemonResponse::AuthStatus(AuthProbeResult {
            agent_id: "claude".into(),
            authenticated: false,
            summary: "missing".into(),
            methods: vec![],
            login_hint: "claude auth login".into(),
            login_command: Some(vec!["claude".into(), "auth".into(), "login".into()]),
            needs_tty: true,
            login_optional: false,
        }),
        DaemonResponse::AuthLoggedOut {
            agent_id: "claude".into(),
            cleared_paths: vec!["/home/alice/.claude.json".into()],
            message: "cleared".into(),
        },
        DaemonResponse::SessionCreated(summary.clone()),
        DaemonResponse::SessionList(vec![summary.clone()]),
        DaemonResponse::SessionAttached {
            session: summary,
            events: seq_events.clone(),
            assigned_role: AttachmentRole::Controller,
            controller_client_id: Some("c1".into()),
        },
        DaemonResponse::PromptAccepted(PromptAck {
            ra_session_id: sid,
            accepted_seq: 17,
        }),
        DaemonResponse::WorktreeReady {
            worktree_path: "/home/alice/.local/share/remote-agents/worktrees/abc/wt1".into(),
            branch: "ra/wt1".into(),
            head_commit: "0123456".into(),
        },
        DaemonResponse::WorktreeList(vec![ra_proto::WorktreeEntry {
            path: "/repo".into(),
            branch: Some("main".into()),
            head: "deadbeef".into(),
            locked: false,
        }]),
        DaemonResponse::AttachmentStaged {
            remote_path: "/tmp/att/a.png".into(),
            sha256: "abc".into(),
            size_bytes: 512,
        },
        DaemonResponse::BrokerReady {
            session_id: sid,
            endpoints: vec![BrokerEndpointInfo {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                listen_url: "http://127.0.0.1:44444/v1".into(),
                env_var_name: "OPENAI_API_KEY".into(),
                base_url_env_var: "OPENAI_BASE_URL".into(),
            }],
        },
        DaemonResponse::Ack,
    ];

    for (idx, resp) in responses.into_iter().enumerate() {
        let reply = RpcReply {
            request_id: idx as u64 + 1,
            response: Ok(resp.clone()),
        };
        let frame = MuxFrame::encode(0, FrameType::ControlResponse, &reply).unwrap();
        let back: RpcReply = frame.decode().unwrap();
        assert_eq!(back, reply);
        let json = serde_json::to_string(&resp).unwrap();
        let parsed: DaemonResponse = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, resp);
    }

    for ev in seq_events {
        let frame = MuxFrame::encode(0, FrameType::SessionEvent, &ev).unwrap();
        let decoded: SequencedEvent = frame.decode().unwrap();
        assert_eq!(decoded, ev);
    }
}

#[test]
fn enum_display_and_attachment_input_and_audit_entry_round_trips() {
    assert_eq!(PermissionMode::Ask.to_string(), "ask");
    assert_eq!(PermissionMode::AcceptEdits.to_string(), "accept_edits");
    assert_eq!(PermissionMode::Plan.to_string(), "plan");
    assert_eq!(PermissionMode::Bypass.to_string(), "bypass");

    assert_eq!(AuthMode::RemoteStorage.to_string(), "remote-storage");
    assert_eq!(AuthMode::LocalBroker.to_string(), "local-broker");

    assert_eq!(SshBackendKind::default(), SshBackendKind::OpenSsh);
    assert_eq!(AttachMode::default(), AttachMode::ReadOnly);

    let att = AttachmentInput {
        filename: "pic.png".into(),
        mime_type: "image/png".into(),
        data_base64: "AAAA".into(),
    };
    let json = serde_json::to_string(&att).unwrap();
    let back: AttachmentInput = serde_json::from_str(&json).unwrap();
    assert_eq!(back, att);

    let audit = AuditEntry {
        timestamp_ms: 42,
        host_id: "host1".into(),
        actor_uid: 1000,
        client_id: "cli-1".into(),
        action: AuditAction::Takeover,
        session_id: Some(Uuid::nil()),
        detail: "takeover ok".into(),
    };
    let a_json = serde_json::to_string(&audit).unwrap();
    let a_back: AuditEntry = serde_json::from_str(&a_json).unwrap();
    assert_eq!(a_back, audit);
}
