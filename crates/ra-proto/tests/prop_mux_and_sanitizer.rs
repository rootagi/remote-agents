use proptest::prelude::*;
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRef, AuthMode, BrokerLlmApi,
    BrokerProviderRequest, ChannelKind, DaemonRequest, DaemonResponse, FrameType, MAX_FRAME_LEN,
    MuxFrame, NormalizedSessionEvent, PermissionDecision, PermissionMode, PermissionOptionKindLite,
    PermissionOptionSummary, PromptAck, RpcEnvelope, RpcReply, SequencedEvent, SessionStatus,
    SessionSummary, StreamOpenMeta, ToolCallKindLite, ToolCallStatusLite, WireError, WireErrorCode,
    WorktreeSpec, read_frame, sanitize_terminal_text, write_frame,
};
use tokio::io::{AsyncWriteExt, duplex};
use uuid::Uuid;

fn arb_frame_type() -> impl Strategy<Value = FrameType> {
    prop_oneof![
        Just(FrameType::Hello),
        Just(FrameType::ControlRequest),
        Just(FrameType::ControlResponse),
        Just(FrameType::SessionEvent),
        Just(FrameType::Ping),
        Just(FrameType::Pong),
        Just(FrameType::StreamOpen),
        Just(FrameType::StreamData),
        Just(FrameType::StreamClose),
        Just(FrameType::StreamError),
    ]
}

fn arb_uuid() -> impl Strategy<Value = Uuid> {
    any::<[u8; 16]>().prop_map(Uuid::from_bytes)
}

fn arb_permission_mode() -> impl Strategy<Value = PermissionMode> {
    prop_oneof![
        Just(PermissionMode::Ask),
        Just(PermissionMode::AcceptEdits),
        Just(PermissionMode::Plan),
        Just(PermissionMode::Bypass),
    ]
}

fn arb_attach_mode() -> impl Strategy<Value = AttachMode> {
    prop_oneof![
        Just(AttachMode::ReadOnly),
        Just(AttachMode::Controller),
        Just(AttachMode::Takeover),
    ]
}

fn arb_auth_mode() -> impl Strategy<Value = AuthMode> {
    prop_oneof![Just(AuthMode::RemoteStorage), Just(AuthMode::LocalBroker)]
}

fn arb_wire_error_code() -> impl Strategy<Value = WireErrorCode> {
    prop_oneof![
        Just(WireErrorCode::InvalidRequest),
        Just(WireErrorCode::NotFound),
        Just(WireErrorCode::Unauthorized),
        Just(WireErrorCode::WorkspaceMissing),
        Just(WireErrorCode::WorkspaceBoundaryViolation),
        Just(WireErrorCode::AgentUnavailable),
        Just(WireErrorCode::AgentExited),
        Just(WireErrorCode::AuthRequired),
        Just(WireErrorCode::ProtocolMismatch),
        Just(WireErrorCode::Conflict),
        Just(WireErrorCode::Internal),
    ]
}

fn arb_session_event() -> impl Strategy<Value = NormalizedSessionEvent> {
    prop_oneof![
        ("[a-z0-9_-]{1,16}", "[a-z0-9_-]{1,20}", "/[a-z0-9/_-]{1,24}").prop_map(
            |(agent_id, upstream_session_id, cwd)| NormalizedSessionEvent::SessionCreated {
                agent_id,
                upstream_session_id,
                cwd,
            }
        ),
        (
            prop_oneof![
                Just(SessionStatus::Initializing),
                Just(SessionStatus::Idle),
                Just(SessionStatus::Running),
                Just(SessionStatus::WaitingApproval),
                Just(SessionStatus::Interrupted),
                Just(SessionStatus::Failed),
                Just(SessionStatus::Closed),
            ],
            proptest::option::of(".*"),
        )
            .prop_map(|(status, detail)| NormalizedSessionEvent::StateChanged { status, detail }),
        ".*".prop_map(|text| NormalizedSessionEvent::UserMessage { text }),
        ".*".prop_map(|text| NormalizedSessionEvent::MessageChunk { text }),
        ".*".prop_map(|text| NormalizedSessionEvent::ThoughtChunk { text }),
        (
            "[a-z0-9_-]{1,12}",
            proptest::option::of(".*"),
            proptest::option::of(prop_oneof![
                Just(ToolCallKindLite::Read),
                Just(ToolCallKindLite::Edit),
                Just(ToolCallKindLite::Execute),
                Just(ToolCallKindLite::Other),
            ]),
            proptest::option::of(prop_oneof![
                Just(ToolCallStatusLite::Pending),
                Just(ToolCallStatusLite::InProgress),
                Just(ToolCallStatusLite::Completed),
                Just(ToolCallStatusLite::Failed),
            ]),
            proptest::collection::vec("[a-z0-9./_-]{1,16}", 0..4),
        )
            .prop_map(|(tool_call_id, title, kind, status, locations)| {
                NormalizedSessionEvent::ToolCallUpdate {
                    tool_call_id,
                    title,
                    kind,
                    status,
                    detail: None,
                    locations,
                }
            }),
        proptest::collection::vec(".*", 0..6)
            .prop_map(|entries| NormalizedSessionEvent::PlanUpdate { entries }),
        ("[a-z0-9_]{1,16}", "[a-z0-9_]{1,16}", ".*").prop_map(
            |(approval_id, tool_call_id, title)| NormalizedSessionEvent::PermissionRequested {
                approval_id,
                tool_call_id,
                title,
                kind: ToolCallKindLite::Execute,
                locations: vec!["src/main.rs".into()],
                options: vec![PermissionOptionSummary {
                    option_id: "allow_once".into(),
                    name: "Allow once".into(),
                    kind: PermissionOptionKindLite::AllowOnce,
                }],
            }
        ),
        (
            "[a-z0-9_]{1,16}",
            prop_oneof![
                Just(PermissionDecision::Cancelled),
                "[a-z0-9_]{1,16}".prop_map(PermissionDecision::Selected),
            ]
        )
            .prop_map(|(approval_id, decision)| {
                NormalizedSessionEvent::PermissionResolved {
                    approval_id,
                    decision,
                }
            }),
        "[a-z_]{1,16}"
            .prop_map(|stop_reason| NormalizedSessionEvent::TurnCompleted { stop_reason }),
        ("[a-z]{1,8}", ".*")
            .prop_map(|(level, message)| NormalizedSessionEvent::Notice { level, message }),
        ".*".prop_map(|message| NormalizedSessionEvent::AuthRequired { message }),
        (proptest::option::of(-128i32..255i32), ".*").prop_map(|(exit_code, stderr_tail)| {
            NormalizedSessionEvent::AgentExited {
                exit_code,
                stderr_tail,
            }
        }),
        (proptest::option::of("[a-z0-9-]{1,24}"), "[a-z ]{1,24}").prop_map(
            |(new_controller, reason)| NormalizedSessionEvent::ControllerChanged {
                new_controller,
                reason,
            }
        ),
        "[a-z0-9-]{1,24}"
            .prop_map(|by_client| NormalizedSessionEvent::DetachedByTakeover { by_client }),
        ".*".prop_map(|message| NormalizedSessionEvent::BrokerDisconnected { message }),
    ]
}

fn arb_daemon_request() -> impl Strategy<Value = DaemonRequest> {
    prop_oneof![
        Just(DaemonRequest::Ping),
        Just(DaemonRequest::Status),
        Just(DaemonRequest::Shutdown),
        ".*".prop_map(|path| DaemonRequest::WorkspaceInspect { path }),
        (
            "[a-z0-9_-]{1,16}",
            "[a-z0-9/_-]{1,24}",
            proptest::collection::vec(".*", 0..4),
            proptest::collection::vec("[A-Z0-9_]{1,20}", 0..4),
        )
            .prop_map(|(agent_id, command, args, env_allowlist)| {
                DaemonRequest::AgentPreflight {
                    agent_id,
                    command,
                    args,
                    env_allowlist,
                    protocol_preference: AcpProtocolPreference::Auto,
                }
            }),
        (
            "[a-z0-9_-]{1,16}",
            "[a-z0-9/_-]{1,24}",
            "/",
            arb_permission_mode(),
            proptest::option::of(arb_uuid()),
            arb_auth_mode(),
            any::<bool>(),
        )
            .prop_map(
                |(
                    agent_id,
                    command,
                    cwd,
                    permission_mode,
                    requested_session_id,
                    auth_mode,
                    native_codex,
                )| {
                    DaemonRequest::SessionCreate {
                        agent_id,
                        command,
                        args: vec![],
                        cwd,
                        additional_directories: vec![],
                        permission_mode,
                        extra_env: vec![],
                        protocol_preference: AcpProtocolPreference::Auto,
                        requested_session_id,
                        auth_mode,
                        native_codex,
                    }
                }
            ),
        (arb_uuid(), any::<u64>(), arb_attach_mode()).prop_map(|(session_id, after_seq, mode)| {
            DaemonRequest::SessionAttach {
                session_id,
                after_seq,
                mode,
            }
        }),
        arb_uuid().prop_map(|session_id| DaemonRequest::SessionTakeover { session_id }),
        arb_uuid().prop_map(|session_id| DaemonRequest::SessionDetach { session_id }),
        (arb_uuid(), ".*")
            .prop_map(|(session_id, text)| DaemonRequest::SessionSendPrompt { session_id, text }),
        (
            arb_uuid(),
            ".*",
            proptest::collection::vec(
                ("/[a-z0-9/_.-]{1,24}", "[a-z]+/[a-z]+", "[a-z0-9._-]{1,16}").prop_map(
                    |(remote_path, mime_type, filename)| AttachmentRef {
                        remote_path,
                        mime_type,
                        filename,
                    }
                ),
                0..3,
            )
        )
            .prop_map(|(session_id, text, attachments)| {
                DaemonRequest::SessionSendPromptWithAttachments {
                    session_id,
                    text,
                    attachments,
                }
            }),
        (
            "/[a-z0-9/_-]{1,20}",
            proptest::option::of("[a-z0-9_-]{1,16}"),
            proptest::option::of("[a-z0-9/_-]{1,16}"),
            any::<bool>(),
        )
            .prop_map(|(repo_path, name, branch, create_branch)| {
                DaemonRequest::WorktreeCreate {
                    repo_path,
                    spec: WorktreeSpec {
                        name,
                        branch,
                        create_branch,
                    },
                }
            }),
        (arb_uuid(), arb_uuid()).prop_map(|(session_id, attachment_id)| {
            DaemonRequest::AttachmentCommit {
                session_id,
                attachment_id,
            }
        }),
        (arb_uuid(), "[a-z0-9_]{4,24}").prop_map(|(session_id, tok)| {
            DaemonRequest::BrokerRegister {
                session_id,
                providers: vec![BrokerProviderRequest {
                    provider_id: "openai".into(),
                    api_type: BrokerLlmApi::OpenAi,
                    ephemeral_token: tok,
                    upstream_base_url: None,
                }],
            }
        }),
    ]
}

fn arb_hostile_string() -> impl Strategy<Value = String> {
    let token = prop_oneof![
        Just("\x1b[31m".to_string()),
        Just("\x1b[0m".to_string()),
        Just("\x1b[2J".to_string()),
        Just("\x1b]52;c;ZXZpbA==\x07".to_string()),
        Just("\x1b]0;title\x1b\\".to_string()),
        Just("\x1bPtmux;\x1b\\".to_string()),
        Just("\u{009B}38;5;1m".to_string()),
        Just("\u{202E}".to_string()),
        Just("\u{2066}".to_string()),
        Just("\u{E0001}".to_string()),
        Just("\u{E007F}".to_string()),
        Just("\x00".to_string()),
        Just("\x07".to_string()),
        Just("\n".to_string()),
        Just("\t".to_string()),
        "[a-zA-Z0-9 _.,:/!?()\\[\\]{}#*+-]{1,16}".prop_map(|s| s),
        "\\PC{1,8}".prop_map(|s| s),
    ];
    proptest::collection::vec(token, 0..24).prop_map(|parts| parts.concat())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_mux_frame_chunked_streaming_round_trips(
        channel_ids in proptest::collection::vec(0u32..50_000, 1..12),
        frame_types in proptest::collection::vec(arb_frame_type(), 1..12),
        payloads in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..4096), 1..12),
        chunk_size in 1usize..137,
    ) {
        let rt = tokio::runtime::Builder::new_current_thread().build().unwrap();
        rt.block_on(async move {
            let count = channel_ids.len().min(frame_types.len()).min(payloads.len());
            let mut frames = Vec::with_capacity(count);
            for i in 0..count {
                frames.push(MuxFrame::raw(channel_ids[i], frame_types[i], payloads[i].clone()).unwrap());
            }

            let mut wire = Vec::new();
            for f in &frames {
                write_frame(&mut wire, f).await.unwrap();
            }

            // Stream bytes in arbitrary `chunk_size` fragments to stress `read_frame` reassembly.
            let (mut tx, mut rx) = duplex(8192);
            let writer = tokio::spawn(async move {
                for chunk in wire.chunks(chunk_size) {
                    tx.write_all(chunk).await.unwrap();
                }
                tx.shutdown().await.unwrap();
            });

            let mut decoded = Vec::with_capacity(count);
            while let Some(frame) = read_frame(&mut rx).await.unwrap() {
                decoded.push(frame);
            }
            writer.await.unwrap();
            assert_eq!(decoded, frames);
        });
    }

    #[test]
    fn prop_rpc_envelope_postcard_and_json_round_trip(
        req_id in any::<u64>(),
        req in arb_daemon_request(),
    ) {
        let env = RpcEnvelope { request_id: req_id, request: req.clone() };
        let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
        assert!(frame.payload.len() <= MAX_FRAME_LEN);
        let back: RpcEnvelope = frame.decode().unwrap();
        prop_assert_eq!(back, env);

        let json = serde_json::to_string(&req).unwrap();
        let json_back: DaemonRequest = serde_json::from_str(&json).unwrap();
        prop_assert_eq!(json_back, req);
    }

    #[test]
    fn prop_sequenced_event_round_trip(
        sid in arb_uuid(),
        seq in any::<u64>(),
        ts in any::<i64>(),
        ev in arb_session_event(),
    ) {
        let seq_ev = SequencedEvent {
            session_id: sid,
            seq,
            timestamp_ms: ts,
            event: ev,
        };
        let frame = MuxFrame::encode(0, FrameType::SessionEvent, &seq_ev).unwrap();
        let back: SequencedEvent = frame.decode().unwrap();
        prop_assert_eq!(back, seq_ev);
    }

    #[test]
    fn prop_stream_open_meta_round_trip(
        sid in arb_uuid(),
        aid in arb_uuid(),
        ch in 1u32..1000,
        status in 100u16..599,
        size_bytes in 0u64..10_485_760,
        variant in 0u8..3,
    ) {
        let meta = match variant {
            0 => StreamOpenMeta::BrokerHttpRequest {
                session_id: sid,
                target_provider: "openai".into(),
                method: "POST".into(),
                path_and_query: "/v1/responses".into(),
                headers: vec![("accept".into(), "application/json".into())],
            },
            1 => StreamOpenMeta::BrokerHttpResponse {
                status,
                headers: vec![("content-type".into(), "text/event-stream".into())],
            },
            _ => StreamOpenMeta::AttachmentUpload {
                session_id: sid,
                attachment_id: aid,
                filename: "file.bin".into(),
                mime_type: "application/octet-stream".into(),
                size_bytes,
            },
        };
        let frame = MuxFrame::encode(ch, FrameType::StreamOpen, &meta).unwrap();
        let back: StreamOpenMeta = frame.decode().unwrap();
        prop_assert_eq!(back, meta);
    }

    #[test]
    fn prop_sanitizer_never_leaks_escape_or_bidi_and_is_idempotent(input in arb_hostile_string()) {
        let cleaned = sanitize_terminal_text(&input);
        let twice = sanitize_terminal_text(&cleaned);
        prop_assert_eq!(&cleaned, &twice);

        for ch in cleaned.chars() {
            prop_assert_ne!(ch, '\x1b');
            prop_assert_ne!(ch, '\u{009B}');
            let forbidden_bidi_or_tag = matches!(
                ch,
                '\u{202A}'..='\u{202E}' | '\u{2066}'..='\u{2069}' | '\u{E0000}'..='\u{E007F}'
            );
            prop_assert!(!forbidden_bidi_or_tag);
            if ch.is_control() {
                prop_assert!(ch == '\n' || ch == '\t');
            }
        }
    }

    #[test]
    fn prop_wire_error_round_trip_and_exit_code_range(
        code in arb_wire_error_code(),
        msg in ".*",
        detail in proptest::option::of(".*"),
    ) {
        let mut err = WireError::new(code, msg);
        if let Some(d) = detail {
            err = err.with_detail(d);
        }
        let reply = RpcReply {
            request_id: 1,
            response: Err(err.clone()),
        };
        let frame = MuxFrame::encode(0, FrameType::ControlResponse, &reply).unwrap();
        let back: RpcReply = frame.decode().unwrap();
        prop_assert_eq!(back, reply);
        let exit = err.code.exit_code();
        prop_assert!([1u8, 2, 10, 12, 13, 14, 15].contains(&exit));
    }

    #[test]
    fn prop_channel_kind_matches_parity(channel_id in any::<u32>()) {
        match ChannelKind::classify(channel_id) {
            ChannelKind::Control => prop_assert_eq!(channel_id, 0),
            ChannelKind::ClientData => prop_assert_eq!(channel_id % 2, 1),
            ChannelKind::DaemonBroker => prop_assert!(channel_id != 0 && channel_id % 2 == 0),
        }
    }
}

#[allow(dead_code)]
fn _unused_types_check() {
    let _ = DaemonResponse::PromptAccepted(PromptAck {
        ra_session_id: Uuid::nil(),
        accepted_seq: 1,
    });
    let _ = SessionSummary {
        ra_session_id: Uuid::nil(),
        agent_id: String::new(),
        upstream_session_id: None,
        workspace_cwd: String::new(),
        title: None,
        status: SessionStatus::Idle,
        permission_mode: PermissionMode::Ask,
        created_at_ms: 0,
        updated_at_ms: 0,
        last_seq: 0,
    };
}
