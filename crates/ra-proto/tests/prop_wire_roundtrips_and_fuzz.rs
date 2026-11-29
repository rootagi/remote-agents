use proptest::prelude::*;
use ra_proto::{
    AcpProtocolPreference, AgentCapabilitiesSummary, AgentInstallResult, AgentPreflightStatus,
    AttachMode, AttachmentRef, AttachmentRole, AuditAction, AuditEntry, AuthMode, AuthProbeResult,
    BrokerEndpointInfo, BrokerLlmApi, BrokerProviderRequest, ChannelKind, DaemonRequest,
    DaemonResponse, DaemonStatusInfo, FrameType, HostEnvStatus, MAX_ATTACHMENT_BYTES,
    MAX_FRAME_LEN, MAX_STREAM_CHUNK_BYTES, MUX_PROTOCOL_VERSION, MuxFrame, NormalizedSessionEvent,
    PermissionDecision, PermissionMode, PermissionOptionKindLite, PermissionOptionSummary,
    PromptAck, ProtoError, RpcEnvelope, RpcReply, SequencedEvent, SessionStatus, SessionSummary,
    SshBackendKind, StreamOpenMeta, ToolCallKindLite, ToolCallStatusLite, WireError, WireErrorCode,
    WorkspaceInfo, WorktreeEntry, WorktreeSpec, read_frame, sanitize_terminal_text, write_frame,
};
use std::collections::HashSet;
use uuid::Uuid;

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

fn arb_acp_pref() -> impl Strategy<Value = AcpProtocolPreference> {
    prop_oneof![
        Just(AcpProtocolPreference::Auto),
        Just(AcpProtocolPreference::V1),
        Just(AcpProtocolPreference::V2),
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
    prop_oneof![Just(AuthMode::RemoteStorage), Just(AuthMode::LocalBroker),]
}

fn arb_broker_api() -> impl Strategy<Value = BrokerLlmApi> {
    prop_oneof![
        Just(BrokerLlmApi::OpenAi),
        Just(BrokerLlmApi::Anthropic),
        Just(BrokerLlmApi::Gemini),
    ]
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

fn arb_tool_kind() -> impl Strategy<Value = ToolCallKindLite> {
    prop_oneof![
        Just(ToolCallKindLite::Read),
        Just(ToolCallKindLite::Edit),
        Just(ToolCallKindLite::Delete),
        Just(ToolCallKindLite::Move),
        Just(ToolCallKindLite::Search),
        Just(ToolCallKindLite::Execute),
        Just(ToolCallKindLite::Think),
        Just(ToolCallKindLite::Fetch),
        Just(ToolCallKindLite::Other),
    ]
}

fn arb_tool_status() -> impl Strategy<Value = ToolCallStatusLite> {
    prop_oneof![
        Just(ToolCallStatusLite::Pending),
        Just(ToolCallStatusLite::InProgress),
        Just(ToolCallStatusLite::Completed),
        Just(ToolCallStatusLite::Failed),
        Just(ToolCallStatusLite::Cancelled),
    ]
}

fn arb_daemon_request() -> impl Strategy<Value = DaemonRequest> {
    prop_oneof![
        Just(DaemonRequest::Ping),
        Just(DaemonRequest::Status),
        Just(DaemonRequest::Shutdown),
        ".{0,40}".prop_map(|path| DaemonRequest::WorkspaceInspect { path }),
        (arb_uuid(), 0u64..10_000, arb_attach_mode()).prop_map(|(session_id, after_seq, mode)| {
            DaemonRequest::SessionAttach {
                session_id,
                after_seq,
                mode,
            }
        }),
        arb_uuid().prop_map(|session_id| DaemonRequest::SessionTakeover { session_id }),
        arb_uuid().prop_map(|session_id| DaemonRequest::SessionDetach { session_id }),
        (arb_uuid(), ".{0,64}").prop_map(|(session_id, text)| {
            DaemonRequest::SessionSendPrompt { session_id, text }
        }),
        (arb_uuid(), ".{0,32}", ".{1,20}").prop_map(|(session_id, text, fname)| {
            DaemonRequest::SessionSendPromptWithAttachments {
                session_id,
                text,
                attachments: vec![AttachmentRef {
                    remote_path: format!("/tmp/{fname}"),
                    mime_type: "image/png".into(),
                    filename: fname,
                }],
            }
        }),
        arb_uuid().prop_map(|session_id| DaemonRequest::SessionCancel { session_id }),
        arb_uuid().prop_map(|session_id| DaemonRequest::SessionStop { session_id }),
        (arb_uuid(), "[a-z0-9-]{1,12}", any::<bool>()).prop_map(|(session_id, approval_id, ok)| {
            DaemonRequest::SessionRespondPermission {
                session_id,
                approval_id,
                decision: if ok {
                    PermissionDecision::Selected("allow_once".into())
                } else {
                    PermissionDecision::Cancelled
                },
            }
        }),
        ("[a-z/]{1,20}", any::<bool>()).prop_map(|(repo_path, create_branch)| {
            DaemonRequest::WorktreeCreate {
                repo_path,
                spec: WorktreeSpec {
                    name: Some("wt-1".into()),
                    branch: Some("feat".into()),
                    create_branch,
                },
            }
        }),
        ("[a-z/]{1,20}", any::<bool>()).prop_map(|(worktree_path, force)| {
            DaemonRequest::WorktreeRemove {
                worktree_path,
                force,
            }
        }),
        "[a-z/]{1,20}".prop_map(|repo_path| DaemonRequest::WorktreeList { repo_path }),
        (arb_uuid(), arb_uuid()).prop_map(|(session_id, attachment_id)| {
            DaemonRequest::AttachmentCommit {
                session_id,
                attachment_id,
            }
        }),
        (arb_uuid(), arb_broker_api(), "[a-z0-9]{8,24}").prop_map(|(session_id, api_type, tok)| {
            DaemonRequest::BrokerRegister {
                session_id,
                providers: vec![BrokerProviderRequest {
                    provider_id: "openai".into(),
                    api_type,
                    ephemeral_token: tok,
                    upstream_base_url: None,
                }],
            }
        }),
        (
            "[a-z]{3,10}",
            arb_permission_mode(),
            arb_acp_pref(),
            arb_auth_mode(),
            any::<bool>()
        )
            .prop_map(
                |(agent_id, permission_mode, protocol_preference, auth_mode, native_codex)| {
                    DaemonRequest::SessionCreate {
                        agent_id,
                        command: "agent-bin".into(),
                        args: vec!["--acp".into()],
                        cwd: "/srv/repo".into(),
                        additional_directories: vec!["/srv/shared".into()],
                        permission_mode,
                        extra_env: vec![("K".into(), "V".into())],
                        protocol_preference,
                        requested_session_id: None,
                        auth_mode,
                        native_codex,
                    }
                }
            ),
    ]
}

fn arb_session_event() -> impl Strategy<Value = NormalizedSessionEvent> {
    prop_oneof![
        (".{1,16}", ".{1,16}", ".{1,24}").prop_map(|(agent_id, upstream_session_id, cwd)| {
            NormalizedSessionEvent::SessionCreated {
                agent_id,
                upstream_session_id,
                cwd,
            }
        }),
        (".{0,64}").prop_map(|text| NormalizedSessionEvent::UserMessage { text }),
        (".{0,64}").prop_map(|text| NormalizedSessionEvent::MessageChunk { text }),
        (".{0,64}").prop_map(|text| NormalizedSessionEvent::ThoughtChunk { text }),
        (
            "[a-z0-9]{1,8}",
            arb_tool_kind(),
            arb_tool_status(),
            ".{0,24}"
        )
            .prop_map(|(tool_call_id, kind, status, title)| {
                NormalizedSessionEvent::ToolCallUpdate {
                    tool_call_id,
                    title: Some(title),
                    kind: Some(kind),
                    status: Some(status),
                    detail: None,
                    locations: vec!["src/main.rs".into()],
                }
            }),
        proptest::collection::vec(".{1,24}", 0..6)
            .prop_map(|entries| NormalizedSessionEvent::PlanUpdate { entries }),
        ("[a-z0-9]{1,8}", ".{1,24}", arb_tool_kind()).prop_map(|(approval_id, title, kind)| {
            NormalizedSessionEvent::PermissionRequested {
                approval_id,
                tool_call_id: "tc-1".into(),
                title,
                kind,
                locations: vec!["Cargo.toml".into()],
                options: vec![PermissionOptionSummary {
                    option_id: "allow".into(),
                    name: "Allow".into(),
                    kind: PermissionOptionKindLite::AllowOnce,
                }],
            }
        }),
        ("[a-z0-9]{1,8}", any::<bool>()).prop_map(|(approval_id, ok)| {
            NormalizedSessionEvent::PermissionResolved {
                approval_id,
                decision: if ok {
                    PermissionDecision::Selected("allow".into())
                } else {
                    PermissionDecision::Cancelled
                },
            }
        }),
        "[a-z_]{3,16}"
            .prop_map(|stop_reason| NormalizedSessionEvent::TurnCompleted { stop_reason }),
        ("[a-z]{3,8}", ".{0,32}")
            .prop_map(|(level, message)| NormalizedSessionEvent::Notice { level, message }),
        ".{0,32}".prop_map(|message| NormalizedSessionEvent::AuthRequired { message }),
        (proptest::option::of(-128i32..255), ".{0,32}").prop_map(|(exit_code, stderr_tail)| {
            NormalizedSessionEvent::AgentExited {
                exit_code,
                stderr_tail,
            }
        }),
        (proptest::option::of("[a-z0-9-]{4,12}"), ".{1,20}").prop_map(
            |(new_controller, reason)| NormalizedSessionEvent::ControllerChanged {
                new_controller,
                reason,
            }
        ),
        "[a-z0-9-]{4,12}"
            .prop_map(|by_client| NormalizedSessionEvent::DetachedByTakeover { by_client }),
        ".{0,32}".prop_map(|message| NormalizedSessionEvent::BrokerDisconnected { message }),
    ]
}

#[test]
fn mux_channel_classification_and_protocol_constants_match_contract() {
    assert_eq!(MUX_PROTOCOL_VERSION, 3);
    assert_eq!(MAX_STREAM_CHUNK_BYTES, 256 * 1024);
    assert_eq!(MAX_ATTACHMENT_BYTES, 10 * 1024 * 1024);
    const {
        assert!(MAX_FRAME_LEN >= MAX_STREAM_CHUNK_BYTES);
    }

    assert_eq!(ChannelKind::classify(0), ChannelKind::Control);
    for odd in [1, 3, 5, 99, u32::MAX] {
        assert_eq!(ChannelKind::classify(odd), ChannelKind::ClientData);
    }
    for even in [2, 4, 6, 100, u32::MAX - 1] {
        assert_eq!(ChannelKind::classify(even), ChannelKind::DaemonBroker);
    }
}

#[test]
fn every_daemon_response_variant_and_audit_action_roundtrips_via_postcard_and_json() {
    let sid = Uuid::new_v4();
    let responses = vec![
        DaemonResponse::Pong {
            version: "0.3.0".into(),
        },
        DaemonResponse::Status(DaemonStatusInfo {
            daemon_version: "0.3.0".into(),
            host_id: "h-1".into(),
            hostname: "host.local".into(),
            uid: 1000,
            pid: 4242,
            socket_path: "/run/user/1000/ra.sock".into(),
            active_sessions: 3,
            env_status: HostEnvStatus {
                linger_enabled: Some(true),
                kill_user_processes: Some(false),
                node_version: Some("v22.0.0".into()),
                shell: "/bin/bash".into(),
            },
            binary_sha256: Some("cafebabe".repeat(8)),
        }),
        DaemonResponse::ShutdownAck,
        DaemonResponse::Workspace(WorkspaceInfo {
            requested_path: "/srv/repo".into(),
            canonical_path: "/srv/repo".into(),
            exists: true,
            is_dir: true,
            readable: true,
            writable: true,
            git_root: Some("/srv/repo".into()),
            git_branch: Some("main".into()),
            git_dirty: Some(false),
            git_ahead: Some(0),
            git_behind: Some(0),
            git_changed_files: Some(0),
            preferred_agent: Some("codex".into()),
            additional_directories: vec!["/srv/docs".into()],
            allow_read_outside_workspace: true,
        }),
        DaemonResponse::AgentPreflight(AgentPreflightStatus {
            agent_id: "codex".into(),
            command_found: true,
            resolved_command: Some("/usr/local/bin/codex-acp".into()),
            capabilities: Some(AgentCapabilitiesSummary {
                protocol_version: 2,
                agent_name: Some("codex".into()),
                agent_version: Some("1.2.3".into()),
                load_session: true,
                resume_session: true,
                image_prompt: true,
                embedded_context: true,
                llm_providers: true,
                auth_methods: vec!["api-key".into()],
            }),
            auth_hint: Some("run codex login".into()),
            error: None,
        }),
        DaemonResponse::AgentInstalled(AgentInstallResult {
            agent_id: "claude".into(),
            installed: true,
            method: "npm".into(),
            resolved_command: Some("/home/u/.npm/bin/claude-agent-acp".into()),
            message: "installed".into(),
        }),
        DaemonResponse::AuthStatus(AuthProbeResult {
            agent_id: "claude".into(),
            authenticated: true,
            summary: "ok".into(),
            methods: vec!["oauth".into()],
            login_hint: "claude login".into(),
            login_command: Some(vec!["claude".into(), "login".into()]),
            needs_tty: true,
            login_optional: false,
        }),
        DaemonResponse::AuthLoggedOut {
            agent_id: "claude".into(),
            cleared_paths: vec!["/home/u/.claude.json".into()],
            message: "cleared".into(),
        },
        DaemonResponse::SessionCreated(SessionSummary {
            ra_session_id: sid,
            agent_id: "codex".into(),
            upstream_session_id: Some("up-1".into()),
            workspace_cwd: "/srv/repo".into(),
            title: Some("task".into()),
            status: SessionStatus::Idle,
            permission_mode: PermissionMode::Ask,
            created_at_ms: 1000,
            updated_at_ms: 2000,
            last_seq: 1,
        }),
        DaemonResponse::SessionList(vec![]),
        DaemonResponse::SessionAttached {
            session: SessionSummary {
                ra_session_id: sid,
                agent_id: "codex".into(),
                upstream_session_id: None,
                workspace_cwd: "/srv/repo".into(),
                title: None,
                status: SessionStatus::Running,
                permission_mode: PermissionMode::AcceptEdits,
                created_at_ms: 1,
                updated_at_ms: 2,
                last_seq: 0,
            },
            events: vec![SequencedEvent {
                session_id: sid,
                seq: 1,
                timestamp_ms: 123,
                event: NormalizedSessionEvent::TurnCompleted {
                    stop_reason: "EndTurn".into(),
                },
            }],
            assigned_role: AttachmentRole::Observer,
            controller_client_id: Some("ctrl-99".into()),
        },
        DaemonResponse::PromptAccepted(PromptAck {
            ra_session_id: sid,
            accepted_seq: 7,
        }),
        DaemonResponse::WorktreeReady {
            worktree_path: "/home/u/.local/share/remote-agents/worktrees/abc/feat".into(),
            branch: "feat".into(),
            head_commit: "deadbeef".into(),
        },
        DaemonResponse::WorktreeList(vec![WorktreeEntry {
            path: "/srv/repo".into(),
            branch: Some("main".into()),
            head: "deadbeef".into(),
            locked: false,
        }]),
        DaemonResponse::AttachmentStaged {
            remote_path: "/tmp/ra/img.png".into(),
            sha256: "a".repeat(64),
            size_bytes: 512,
        },
        DaemonResponse::BrokerReady {
            session_id: sid,
            endpoints: vec![BrokerEndpointInfo {
                provider_id: "openai".into(),
                api_type: BrokerLlmApi::OpenAi,
                listen_url: "http://127.0.0.1:44444".into(),
                env_var_name: "OPENAI_API_KEY".into(),
                base_url_env_var: "OPENAI_BASE_URL".into(),
            }],
        },
        DaemonResponse::Ack,
    ];

    for (idx, resp) in responses.into_iter().enumerate() {
        let reply = RpcReply {
            request_id: idx as u64,
            response: Ok(resp),
        };
        let frame = MuxFrame::encode(0, FrameType::ControlResponse, &reply).unwrap();
        let decoded: RpcReply = frame.decode().unwrap();
        assert_eq!(decoded, reply);

        let json = serde_json::to_string(&reply).unwrap();
        let from_json: RpcReply = serde_json::from_str(&json).unwrap();
        assert_eq!(from_json, reply);
    }

    let actions = [
        AuditAction::SessionCreate,
        AuditAction::SessionResume,
        AuditAction::SessionStop,
        AuditAction::ClientAttach,
        AuditAction::Takeover,
        AuditAction::PermissionDecision,
        AuditAction::AuthStatus,
        AuditAction::AuthLogout,
        AuditAction::BrokerRegister,
        AuditAction::WorktreeCreate,
        AuditAction::WorktreeRemove,
        AuditAction::AttachmentStage,
    ];
    let mut set = HashSet::new();
    for action in actions {
        let entry = AuditEntry {
            timestamp_ms: 99,
            host_id: "h1".into(),
            actor_uid: 1000,
            client_id: "c1".into(),
            action,
            session_id: Some(sid),
            detail: "ok".into(),
        };
        let s = serde_json::to_string(&entry).unwrap();
        let de: AuditEntry = serde_json::from_str(&s).unwrap();
        assert_eq!(de, entry);
        set.insert(s);
    }
    assert_eq!(set.len(), actions.len());
}

#[tokio::test]
async fn mux_frame_rejects_oversized_payload_and_unknown_wire_type() {
    let oversized = vec![0xAA_u8; MAX_FRAME_LEN + 1];
    assert!(matches!(
        MuxFrame::raw(1, FrameType::StreamData, oversized),
        Err(ProtoError::FrameTooLarge { .. })
    ));

    // At exact boundary MAX_FRAME_LEN, framing succeeds
    let exact = MuxFrame::raw(1, FrameType::StreamData, vec![0xBB_u8; MAX_FRAME_LEN]).unwrap();
    assert_eq!(exact.payload.len(), MAX_FRAME_LEN);

    let mut wire = Vec::new();
    wire.extend_from_slice(&0u32.to_be_bytes());
    wire.extend_from_slice(&0u32.to_be_bytes());
    wire.push(250);
    let mut cursor = std::io::Cursor::new(wire);
    assert!(matches!(
        read_frame(&mut cursor).await,
        Err(ProtoError::UnknownFrameType(250))
    ));
}

#[tokio::test]
async fn mux_async_read_write_preserves_multi_frame_stream_across_fragmented_reader() {
    let (mut client, mut server) = tokio::io::duplex(4096);
    let sid = Uuid::new_v4();
    let sent_frames = vec![
        MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION).unwrap(),
        MuxFrame::encode(
            2,
            FrameType::StreamOpen,
            &StreamOpenMeta::BrokerHttpRequest {
                session_id: sid,
                target_provider: "openai".into(),
                method: "POST".into(),
                path_and_query: "/v1/responses".into(),
                headers: vec![("accept".into(), "text/event-stream".into())],
            },
        )
        .unwrap(),
        MuxFrame::raw(2, FrameType::StreamData, vec![1, 2, 3, 4, 5]).unwrap(),
        MuxFrame::raw(2, FrameType::StreamClose, Vec::new()).unwrap(),
    ];

    let expected = sent_frames.clone();
    let writer = tokio::spawn(async move {
        for f in sent_frames {
            write_frame(&mut client, &f).await.unwrap();
        }
    });

    for exp in expected {
        let got = read_frame(&mut server).await.unwrap().unwrap();
        assert_eq!(got, exp);
    }
    assert!(read_frame(&mut server).await.unwrap().is_none());
    writer.await.unwrap();
}

#[test]
fn sanitize_terminal_text_neutralizes_ansi_csi_osc_dcs_c0_c1_and_bidi_matrix() {
    let payloads = [
        ("CSI color", "hi \x1b[31;1mRED\x1b[0m end", "hi RED end"),
        (
            "OSC 52 clipboard",
            "ok\x1b]52;c;c3VjY2Vzcw==\x07done",
            "okdone",
        ),
        ("OSC ST", "ok\x1b]0;title\x1b\\done", "okdone"),
        ("DCS payload", "a\x1bP1$r0m\x1b\\b", "ab"),
        (
            "BiDi override",
            "safe \u{202E}gpj.exe\u{202C}",
            "safe gpj.exe",
        ),
        (
            "C1 CSI 0x9B",
            "pre\u{009B}31mred\u{009B}0mpost",
            "preredpost",
        ),
        (
            "Preserves tab & nl",
            "col1\tcol2\nline2",
            "col1\tcol2\nline2",
        ),
    ];
    for (name, input, expected) in payloads {
        let out = sanitize_terminal_text(input);
        assert_eq!(out, expected, "case {name}");
        assert!(!out.contains('\x1b'));
        assert!(!out.contains('\u{202E}'));
        assert!(!out.contains('\u{009B}'));
    }

    // Also validate SshBackendKind serde values
    assert_eq!(
        serde_json::to_string(&SshBackendKind::Russh).unwrap(),
        "\"russh\""
    );
    assert_eq!(
        serde_json::to_string(&SshBackendKind::OpenSsh).unwrap(),
        "\"open_ssh\""
    );
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_daemon_request_and_envelope_roundtrip_via_mux_frame(
        req_id in any::<u64>(),
        req in arb_daemon_request(),
        ftype in arb_frame_type(),
    ) {
        let env = RpcEnvelope {
            request_id: req_id,
            request: req.clone(),
        };
        let frame = MuxFrame::encode(0, ftype, &env).unwrap();
        let decoded: RpcEnvelope = frame.decode().unwrap();
        prop_assert_eq!(decoded, env);
    }

    #[test]
    fn prop_sequenced_events_and_wire_errors_roundtrip(
        sid in arb_uuid(),
        seq in any::<u64>(),
        ts in any::<i64>(),
        ev in arb_session_event(),
        code in arb_wire_error_code(),
        msg in ".{0,64}",
    ) {
        let sev = SequencedEvent {
            session_id: sid,
            seq,
            timestamp_ms: ts,
            event: ev,
        };
        let f = MuxFrame::encode(0, FrameType::SessionEvent, &sev).unwrap();
        let out: SequencedEvent = f.decode().unwrap();
        prop_assert_eq!(out, sev);

        let reply = RpcReply {
            request_id: seq,
            response: Err(WireError::new(code, msg)),
        };
        let rf = MuxFrame::encode(0, FrameType::ControlResponse, &reply).unwrap();
        let dec: RpcReply = rf.decode().unwrap();
        prop_assert_eq!(dec, reply);
    }

    #[test]
    fn prop_sanitize_never_emits_escape_c0_c1_or_bidi_controls(raw in any::<String>()) {
        let clean = sanitize_terminal_text(&raw);
        for ch in clean.chars() {
            let code = ch as u32;
            prop_assert_ne!(ch, '\x1b');
            prop_assert!(!(code < 0x20 && ch != '\n' && ch != '\t'));
            prop_assert!(!(0x7F..=0x9F).contains(&code));
            prop_assert!(!(0x202A..=0x202E).contains(&code));
            prop_assert!(!(0x2066..=0x2069).contains(&code));
        }
        // Idempotency: sanitizing clean output twice yields identical text
        prop_assert_eq!(sanitize_terminal_text(&clean), clean);
    }
}
