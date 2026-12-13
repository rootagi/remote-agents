use ra_proto::{
    AcpProtocolPreference, AgentCapabilitiesSummary, AttachMode, AttachmentRef, AttachmentRole,
    AuditAction, AuditEntry, AuthMode, BrokerEndpointInfo, BrokerLlmApi, BrokerProviderRequest,
    DaemonRequest, DaemonResponse, FrameType, MUX_PROTOCOL_VERSION, MuxFrame,
    NormalizedSessionEvent, PermissionDecision, PermissionMode, PermissionOptionKindLite,
    PermissionOptionSummary, RpcEnvelope, RpcReply, SequencedEvent, SessionStatus, SessionSummary,
    StreamOpenMeta, ToolCallKindLite, ToolCallStatusLite, WireError, WireErrorCode, WorktreeEntry,
    WorktreeSpec, read_frame, write_frame,
};
use uuid::Uuid;

#[test]
fn mux_wire_binary_layout_big_endian_golden_header() {
    let payload = b"hello".to_vec();
    let frame = MuxFrame::raw(0x0102_0304, FrameType::StreamData, payload).unwrap();
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let wire = rt.block_on(async {
        let mut buf = Vec::new();
        write_frame(&mut buf, &frame).await.unwrap();
        buf
    });
    assert_eq!(&wire[0..4], &5u32.to_be_bytes());
    assert_eq!(&wire[4..8], &0x0102_0304u32.to_be_bytes());
    assert_eq!(wire[8], FrameType::StreamData as u8);
    assert_eq!(&wire[9..], b"hello");

    let decoded = rt
        .block_on(async { read_frame(&mut std::io::Cursor::new(&wire)).await.unwrap() })
        .unwrap();
    assert_eq!(decoded, frame);
}

#[test]
fn backward_compatible_deserialization_of_stage2_json_payloads() {
    // Stage 2 AgentCapabilitiesSummary without `llm_providers` defaults to false.
    let v2_caps_json = r#"{
        "protocol_version": 2,
        "agent_name": "codex",
        "agent_version": "2.12.1",
        "load_session": true,
        "resume_session": true,
        "image_prompt": true,
        "embedded_context": false,
        "auth_methods": ["chatgpt"]
    }"#;
    let caps: AgentCapabilitiesSummary = serde_json::from_str(v2_caps_json).unwrap();
    assert!(!caps.llm_providers);
    assert_eq!(caps.protocol_version, 2);

    // Stage 2 SessionCreate without `requested_session_id`, `auth_mode`, `native_codex`.
    let stage2_create_json = r#"{
        "SessionCreate": {
            "agent_id": "claude",
            "command": "claude-agent-acp",
            "args": [],
            "cwd": "/srv/app",
            "additional_directories": [],
            "permission_mode": "ask",
            "extra_env": [],
            "protocol_preference": "auto"
        }
    }"#;
    let req: DaemonRequest = serde_json::from_str(stage2_create_json).unwrap();
    match req {
        DaemonRequest::SessionCreate {
            requested_session_id,
            auth_mode,
            native_codex,
            ..
        } => {
            assert!(requested_session_id.is_none());
            assert_eq!(auth_mode, AuthMode::RemoteStorage);
            assert!(!native_codex);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // Stage 2 SessionAttach without `mode` defaults to ReadOnly safely.
    let sid = Uuid::nil();
    let stage2_attach = format!(r#"{{"SessionAttach":{{"session_id":"{sid}","after_seq":12}}}}"#);
    let attach_req: DaemonRequest = serde_json::from_str(&stage2_attach).unwrap();
    match attach_req {
        DaemonRequest::SessionAttach {
            session_id,
            after_seq,
            mode,
        } => {
            assert_eq!(session_id, sid);
            assert_eq!(after_seq, 12);
            assert_eq!(mode, AttachMode::ReadOnly);
        }
        other => panic!("unexpected: {other:?}"),
    }
}

#[test]
fn golden_audit_jsonl_schema_matches_stage3_contract() {
    let sid = Uuid::parse_str("01933d12-3456-7000-8000-000000000001").unwrap();
    let actions = [
        (AuditAction::SessionCreate, "session_create"),
        (AuditAction::SessionResume, "session_resume"),
        (AuditAction::SessionStop, "session_stop"),
        (AuditAction::ClientAttach, "client_attach"),
        (AuditAction::Takeover, "takeover"),
        (AuditAction::PermissionDecision, "permission_decision"),
        (AuditAction::AuthStatus, "auth_status"),
        (AuditAction::AuthLogout, "auth_logout"),
        (AuditAction::BrokerRegister, "broker_register"),
        (AuditAction::WorktreeCreate, "worktree_create"),
        (AuditAction::WorktreeRemove, "worktree_remove"),
        (AuditAction::AttachmentStage, "attachment_stage"),
    ];
    for (action, snake) in actions {
        let entry = AuditEntry {
            timestamp_ms: 1_764_200_000_000,
            host_id: "host123".into(),
            actor_uid: 1000,
            client_id: "cli-abc".into(),
            action,
            session_id: Some(sid),
            detail: "ok".into(),
        };
        let json = serde_json::to_value(&entry).unwrap();
        assert_eq!(json["action"], snake);
        assert_eq!(json["actor_uid"], 1000);
        assert_eq!(json["host_id"], "host123");
        let parsed: AuditEntry = serde_json::from_value(json).unwrap();
        assert_eq!(parsed, entry);
    }
}

#[test]
fn golden_json_shapes_for_stage3_rpc_types() {
    let sid = Uuid::parse_str("01933d12-3456-7000-8000-000000000002").unwrap();
    let aid = Uuid::parse_str("01933d12-3456-7000-8000-000000000003").unwrap();

    let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION).unwrap();
    let ver: u16 = hello.decode().unwrap();
    assert_eq!(ver, 3);

    let wt_req = DaemonRequest::WorktreeCreate {
        repo_path: "/home/alice/repo".into(),
        spec: WorktreeSpec {
            name: Some("feat-1".into()),
            branch: Some("feat/1".into()),
            create_branch: true,
        },
    };
    let wt_val = serde_json::to_value(&wt_req).unwrap();
    assert_eq!(wt_val["WorktreeCreate"]["spec"]["name"], "feat-1");

    let broker_req = DaemonRequest::BrokerRegister {
        session_id: sid,
        providers: vec![BrokerProviderRequest {
            provider_id: "anthropic".into(),
            api_type: BrokerLlmApi::Anthropic,
            ephemeral_token: "tok_abc".into(),
            upstream_base_url: None,
        }],
    };
    let br_val = serde_json::to_value(&broker_req).unwrap();
    assert_eq!(
        br_val["BrokerRegister"]["providers"][0]["api_type"],
        "anthropic"
    );

    let attached = DaemonResponse::SessionAttached {
        session: SessionSummary {
            ra_session_id: sid,
            agent_id: "codex".into(),
            upstream_session_id: Some("up_1".into()),
            workspace_cwd: "/srv/app".into(),
            title: None,
            status: SessionStatus::Idle,
            permission_mode: PermissionMode::Ask,
            created_at_ms: 100,
            updated_at_ms: 200,
            last_seq: 1,
        },
        events: vec![SequencedEvent {
            session_id: sid,
            seq: 1,
            timestamp_ms: 101,
            event: NormalizedSessionEvent::SessionCreated {
                agent_id: "codex".into(),
                upstream_session_id: "up_1".into(),
                cwd: "/srv/app".into(),
            },
        }],
        assigned_role: AttachmentRole::Observer,
        controller_client_id: Some("ctrl-1".into()),
    };
    let att_json = serde_json::to_value(&attached).unwrap();
    assert_eq!(att_json["SessionAttached"]["assigned_role"], "observer");

    let meta = StreamOpenMeta::AttachmentUpload {
        session_id: sid,
        attachment_id: aid,
        filename: "trace.log".into(),
        mime_type: "text/plain".into(),
        size_bytes: 2048,
    };
    let meta_frame = MuxFrame::encode(1, FrameType::StreamOpen, &meta).unwrap();
    assert_eq!(meta_frame.decode::<StreamOpenMeta>().unwrap(), meta);
}

#[test]
fn golden_stage3_normalized_events_and_errors_postcard_stability() {
    let events = [
        NormalizedSessionEvent::ControllerChanged {
            new_controller: Some("client-2".into()),
            reason: "takeover".into(),
        },
        NormalizedSessionEvent::DetachedByTakeover {
            by_client: "client-2".into(),
        },
        NormalizedSessionEvent::BrokerDisconnected {
            message: "workstation closed".into(),
        },
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: "tc_1".into(),
            title: Some("Edit main.rs".into()),
            kind: Some(ToolCallKindLite::Edit),
            status: Some(ToolCallStatusLite::Completed),
            detail: None,
            locations: vec!["src/main.rs".into()],
        },
        NormalizedSessionEvent::PermissionRequested {
            approval_id: "apr_9".into(),
            tool_call_id: "tc_9".into(),
            title: "Run cargo test".into(),
            kind: ToolCallKindLite::Execute,
            locations: vec![".".into()],
            options: vec![
                PermissionOptionSummary {
                    option_id: "y".into(),
                    name: "Allow once".into(),
                    kind: PermissionOptionKindLite::AllowOnce,
                },
                PermissionOptionSummary {
                    option_id: "n".into(),
                    name: "Reject".into(),
                    kind: PermissionOptionKindLite::RejectOnce,
                },
            ],
        },
        NormalizedSessionEvent::PermissionResolved {
            approval_id: "apr_9".into(),
            decision: PermissionDecision::Selected("y".into()),
        },
    ];

    for (i, ev) in events.into_iter().enumerate() {
        let se = SequencedEvent {
            session_id: Uuid::nil(),
            seq: i as u64 + 1,
            timestamp_ms: 500 + i as i64,
            event: ev,
        };
        let frame = MuxFrame::encode(0, FrameType::SessionEvent, &se).unwrap();
        let decoded: SequencedEvent = frame.decode().unwrap();
        assert_eq!(decoded, se);
    }

    let err_reply = RpcReply {
        request_id: 77,
        response: Err(WireError::new(
            WireErrorCode::Conflict,
            "ReadOnly observer cannot send prompts",
        )),
    };
    let f = MuxFrame::encode(0, FrameType::ControlResponse, &err_reply).unwrap();
    assert_eq!(f.decode::<RpcReply>().unwrap(), err_reply);
}

#[test]
fn worktree_entry_and_broker_endpoint_and_attachment_ref_compatibility() {
    let entries = vec![
        WorktreeEntry {
            path: "/home/u/.local/share/remote-agents/worktrees/abc123/feat".into(),
            branch: Some("feat/x".into()),
            head: "0123456789abcdef".into(),
            locked: false,
        },
        WorktreeEntry {
            path: "/home/u/repo".into(),
            branch: None,
            head: "fedcba9876543210".into(),
            locked: true,
        },
    ];
    let resp = DaemonResponse::WorktreeList(entries.clone());
    let f = MuxFrame::encode(
        0,
        FrameType::ControlResponse,
        &RpcReply {
            request_id: 1,
            response: Ok(resp.clone()),
        },
    )
    .unwrap();
    let decoded: RpcReply = f.decode().unwrap();
    assert_eq!(decoded.response.unwrap(), resp);

    let req = DaemonRequest::SessionSendPromptWithAttachments {
        session_id: Uuid::nil(),
        text: "describe this image".into(),
        attachments: vec![AttachmentRef {
            remote_path: "/home/u/.local/state/remote-agents/h1/attachments/s1/a_pic.png".into(),
            mime_type: "image/png".into(),
            filename: "pic.png".into(),
        }],
    };
    let env = RpcEnvelope {
        request_id: 88,
        request: req.clone(),
    };
    let rf = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
    assert_eq!(rf.decode::<RpcEnvelope>().unwrap().request, req);

    let ready = DaemonResponse::BrokerReady {
        session_id: Uuid::nil(),
        endpoints: vec![BrokerEndpointInfo {
            provider_id: "gemini".into(),
            api_type: BrokerLlmApi::Gemini,
            listen_url: "http://127.0.0.1:45555".into(),
            env_var_name: "GEMINI_API_KEY".into(),
            base_url_env_var: "GOOGLE_GEMINI_BASE_URL".into(),
        }],
    };
    let bf = MuxFrame::encode(
        0,
        FrameType::ControlResponse,
        &RpcReply {
            request_id: 89,
            response: Ok(ready.clone()),
        },
    )
    .unwrap();
    assert_eq!(bf.decode::<RpcReply>().unwrap().response.unwrap(), ready);
    assert_eq!(
        AcpProtocolPreference::default(),
        AcpProtocolPreference::Auto
    );
}

#[test]
fn config_options_modes_extended_usage_and_daemon_sha256_roundtrip_and_compat() {
    use ra_proto::{
        DaemonStatusInfo, HostEnvStatus, SessionConfigChoice, SessionConfigOptionSummary,
    };

    let sid = Uuid::nil();
    let opt = SessionConfigOptionSummary {
        config_id: "model".into(),
        name: "Model".into(),
        description: Some("Select active model".into()),
        category: Some("model".into()),
        current_value: "gpt-5.4".into(),
        choices: vec![
            SessionConfigChoice {
                value: "gpt-5.4".into(),
                name: "GPT-5.4".into(),
                description: Some("Flagship".into()),
                group: Some("OpenAI".into()),
            },
            SessionConfigChoice {
                value: "gpt-5.3-codex".into(),
                name: "GPT-5.3 Codex".into(),
                description: None,
                group: None,
            },
        ],
    };

    // SessionSetConfigOption & SessionSetMode RPC roundtrip via postcard
    let set_cfg = DaemonRequest::SessionSetConfigOption {
        session_id: sid,
        config_id: "model".into(),
        value: "gpt-5.4".into(),
    };
    let env = RpcEnvelope {
        request_id: 90,
        request: set_cfg.clone(),
    };
    let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
    assert_eq!(frame.decode::<RpcEnvelope>().unwrap().request, set_cfg);

    let set_mode = DaemonRequest::SessionSetMode {
        session_id: sid,
        mode_id: "accept_edits".into(),
    };
    let env_m = RpcEnvelope {
        request_id: 91,
        request: set_mode.clone(),
    };
    let frame_m = MuxFrame::encode(0, FrameType::ControlRequest, &env_m).unwrap();
    assert_eq!(frame_m.decode::<RpcEnvelope>().unwrap().request, set_mode);

    let cfg_resp = DaemonResponse::SessionConfigOptions {
        options: vec![opt.clone()],
    };
    let reply = RpcReply {
        request_id: 90,
        response: Ok(cfg_resp.clone()),
    };
    let rf = MuxFrame::encode(0, FrameType::ControlResponse, &reply).unwrap();
    assert_eq!(rf.decode::<RpcReply>().unwrap().response.unwrap(), cfg_resp);

    // ConfigOptionsUpdated + extended UsageUpdated postcard roundtrip
    let events = [
        NormalizedSessionEvent::ConfigOptionsUpdated { options: vec![opt] },
        NormalizedSessionEvent::UsageUpdated {
            used_tokens: 42_000,
            context_size: 200_000,
            cost_amount: Some("0.18".into()),
            cost_currency: Some("USD".into()),
            input_tokens: Some(30_000),
            output_tokens: Some(12_000),
            cached_input_tokens: Some(18_000),
            reasoning_tokens: Some(4_500),
            rate_limit_summary: Some("5h: 82% left · weekly: 94% left".into()),
        },
    ];
    for ev in events {
        let se = SequencedEvent {
            session_id: sid,
            seq: 1,
            timestamp_ms: 1000,
            event: ev,
        };
        let ef = MuxFrame::encode(0, FrameType::SessionEvent, &se).unwrap();
        assert_eq!(ef.decode::<SequencedEvent>().unwrap(), se);
    }

    // Legacy JSON without binary_sha256 or extended UsageUpdated fields still deserializes cleanly
    let legacy_status = serde_json::json!({
        "daemon_version": "0.1.0",
        "host_id": "abc123",
        "hostname": "quest",
        "uid": 1000,
        "pid": 1234,
        "socket_path": "/tmp/d.sock",
        "active_sessions": 0,
        "env_status": HostEnvStatus {
            linger_enabled: Some(true),
            kill_user_processes: Some(false),
            node_version: Some("v22.0.0".into()),
            shell: "/bin/bash".into(),
        }
    });
    let parsed_status: DaemonStatusInfo = serde_json::from_value(legacy_status).unwrap();
    assert_eq!(parsed_status.binary_sha256, None);

    let legacy_usage = r#"{"UsageUpdated":{"used_tokens":100,"context_size":1000}}"#;
    let parsed_usage: NormalizedSessionEvent = serde_json::from_str(legacy_usage).unwrap();
    assert!(matches!(
        parsed_usage,
        NormalizedSessionEvent::UsageUpdated {
            used_tokens: 100,
            context_size: 1000,
            input_tokens: None,
            rate_limit_summary: None,
            ..
        }
    ));
}

#[test]
fn phase1_zero_login_teleport_and_port_tunnel_wire_roundtrip_and_redaction() {
    use ra_proto::{AuthProbeResult, EphemeralAuthFile, EphemeralEnvVar, RemotePortInfo};

    let sid = Uuid::now_v7();
    let pty_id = Uuid::new_v4();

    // Redacted Debug guarantees secret bytes never appear in logs
    let auth_file = EphemeralAuthFile {
        relative_path: "auth.json".into(),
        bytes: b"{\"refresh_token\":\"super-secret-oauth-token\"}".to_vec(),
    };
    let dbg_file = format!("{auth_file:?}");
    assert!(!dbg_file.contains("super-secret-oauth-token"));
    assert!(dbg_file.contains("REDACTED"));

    let env_var = EphemeralEnvVar {
        key: "ANTHROPIC_API_KEY".into(),
        value: "sk-ant-secret-123".into(),
    };
    let dbg_env = format!("{env_var:?}");
    assert!(!dbg_env.contains("sk-ant-secret-123"));
    assert!(dbg_env.contains("REDACTED"));

    assert_eq!(AuthMode::LocalIdentity.to_string(), "local-identity");

    // New StreamOpenMeta variants roundtrip via postcard
    for meta in [
        StreamOpenMeta::TcpTunnel {
            session_id: Some(sid),
            remote_port: 3000,
        },
        StreamOpenMeta::RemotePty { pty_id },
    ] {
        let f = MuxFrame::encode(3, FrameType::StreamOpen, &meta).unwrap();
        assert_eq!(f.decode::<StreamOpenMeta>().unwrap(), meta);
    }

    // New DaemonRequest variants roundtrip via postcard
    let reqs = [
        DaemonRequest::IdentityProject {
            session_id: sid,
            agent_id: "codex".into(),
            files: vec![auth_file.clone()],
            env: vec![env_var],
            allow_disk_fallback: false,
        },
        DaemonRequest::IdentityCleanup { session_id: sid },
        DaemonRequest::RemoteFsRead {
            workspace: "/srv/app".into(),
            path: "src/main.rs".into(),
            offset: Some(0),
            limit: Some(4096),
            additional_directories: vec![],
            allow_outside: false,
        },
        DaemonRequest::RemoteFsWrite {
            workspace: "/srv/app".into(),
            path: "src/lib.rs".into(),
            bytes: b"pub fn hi() {}\n".to_vec(),
            create_dirs: true,
            additional_directories: vec![],
        },
        DaemonRequest::RemoteFsGrep {
            workspace: "/srv/app".into(),
            path: Some("src".into()),
            pattern: "fn hi".into(),
            glob: Some("*.rs".into()),
            case_insensitive: false,
            max_matches: 50,
            additional_directories: vec![],
        },
        DaemonRequest::RemotePtySpawn {
            cwd: "/srv/app".into(),
            command: "cargo".into(),
            args: vec!["test".into()],
            env: vec![("RUST_LOG".into(), "info".into())],
            cols: 120,
            rows: 40,
        },
        DaemonRequest::RemotePtySpawnConfined {
            workspace: "/srv/app".into(),
            cwd: "crates/ra-cli".into(),
            command: "cargo".into(),
            args: vec!["test".into()],
            env: vec![("RUST_LOG".into(), "info".into())],
            cols: 120,
            rows: 40,
            additional_directories: vec![],
        },
        DaemonRequest::RemotePtyOutput { pty_id },
        DaemonRequest::RemotePtyWait {
            pty_id,
            timeout_ms: Some(5000),
        },
        DaemonRequest::RemotePtyResize {
            pty_id,
            cols: 80,
            rows: 24,
        },
        DaemonRequest::RemotePtyKill { pty_id },
        DaemonRequest::RemotePtyRelease { pty_id },
        DaemonRequest::SessionListPorts {
            session_id: Some(sid),
        },
    ];
    for (i, req) in reqs.into_iter().enumerate() {
        let env = RpcEnvelope {
            request_id: 200 + i as u64,
            request: req.clone(),
        };
        let f = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
        assert_eq!(f.decode::<RpcEnvelope>().unwrap().request, req);
    }

    // New DaemonResponse variants + live events roundtrip via postcard
    let port = RemotePortInfo {
        port: 3000,
        address: "127.0.0.1".into(),
        process_name: Some("node".into()),
        pid: Some(4242),
    };
    let resps = [
        DaemonResponse::IdentityProjected {
            runtime_dir: "/run/user/1000/remote-agents/ephemeral-auth/s1".into(),
            backed_by_tmpfs: true,
        },
        DaemonResponse::RemoteFsContent {
            bytes: b"fn main() {}".to_vec(),
            truncated: false,
        },
        DaemonResponse::RemotePtySpawned { pty_id },
        DaemonResponse::RemotePtyOutputResult {
            output: "ok\n".into(),
            truncated: false,
            exit_code: Some(0),
            signal: None,
        },
        DaemonResponse::RemotePtyExit {
            exit_code: Some(0),
            signal: None,
        },
        DaemonResponse::ListeningPorts(vec![port.clone()]),
    ];
    for (i, resp) in resps.into_iter().enumerate() {
        let reply = RpcReply {
            request_id: 300 + i as u64,
            response: Ok(resp.clone()),
        };
        let f = MuxFrame::encode(0, FrameType::ControlResponse, &reply).unwrap();
        assert_eq!(f.decode::<RpcReply>().unwrap().response.unwrap(), resp);
    }

    let live_events = [
        NormalizedSessionEvent::IdentityBundleRefreshed {
            agent_id: "codex".into(),
            files: vec![auth_file],
        },
        NormalizedSessionEvent::ListeningPortsChanged { ports: vec![port] },
    ];
    for ev in live_events {
        let se = SequencedEvent {
            session_id: sid,
            seq: 0,
            timestamp_ms: 999,
            event: ev,
        };
        let f = MuxFrame::encode(0, FrameType::SessionEvent, &se).unwrap();
        assert_eq!(f.decode::<SequencedEvent>().unwrap(), se);
    }

    // Legacy AuthProbeResult JSON without `login_optional` defaults to false
    let legacy_probe = r#"{
        "agent_id": "codex",
        "authenticated": false,
        "summary": "missing",
        "methods": [],
        "login_hint": "codex login",
        "login_command": ["codex", "login"],
        "needs_tty": true
    }"#;
    let parsed_probe: AuthProbeResult = serde_json::from_str(legacy_probe).unwrap();
    assert!(!parsed_probe.login_optional);
}

#[test]
fn phase2_checkpoint_and_prune_rpcs_roundtrip_over_mux_v3() {
    use ra_proto::{CheckpointForkResult, CheckpointRestoreResult, CheckpointSummary, PruneReport};

    let sid = Uuid::now_v7();
    let cp = CheckpointSummary {
        turn_number: 3,
        commit_sha: "0123456789abcdef0123456789abcdef01234567".into(),
        timestamp_ms: 1_764_300_000_000,
        prompt_preview: "refactor auth middleware".into(),
        files_changed: 4,
        added: 84,
        removed: 12,
        seq_anchor: 42,
    };

    let reqs = [
        DaemonRequest::CheckpointList { session_id: sid },
        DaemonRequest::CheckpointUndo { session_id: sid },
        DaemonRequest::CheckpointRewind {
            session_id: sid,
            turn_number: 2,
        },
        DaemonRequest::CheckpointDiff {
            session_id: sid,
            turn_number: 2,
        },
        DaemonRequest::CheckpointFork {
            session_id: sid,
            turn_number: 2,
            name: Some("alt-fix".into()),
            branch: Some("ra/alt-fix".into()),
        },
        DaemonRequest::SessionPrune {
            max_age_days: Some(30),
            keep_latest: Some(20),
            max_events_per_session: Some(5000),
            include_snapshots: true,
        },
    ];
    for (i, req) in reqs.into_iter().enumerate() {
        let env = RpcEnvelope {
            request_id: 500 + i as u64,
            request: req.clone(),
        };
        let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env).unwrap();
        assert_eq!(frame.decode::<RpcEnvelope>().unwrap().request, req);
    }

    let resps = [
        DaemonResponse::CheckpointList(vec![cp.clone()]),
        DaemonResponse::CheckpointRestored(CheckpointRestoreResult {
            turn_number: 3,
            commit_sha: cp.commit_sha.clone(),
            restored_files: 4,
            removed_files: 1,
            summary: "Restored turn 3".into(),
        }),
        DaemonResponse::CheckpointForked(CheckpointForkResult {
            turn_number: 3,
            commit_sha: cp.commit_sha.clone(),
            worktree_path: "/srv/wt/alt-fix".into(),
            branch: "ra/alt-fix".into(),
        }),
        DaemonResponse::PruneReport(PruneReport {
            sessions_deleted: 5,
            events_deleted: 1200,
            snapshots_deleted: 4,
            reclaimed_bytes: 2_048_000,
        }),
    ];
    for (i, resp) in resps.into_iter().enumerate() {
        let reply = RpcReply {
            request_id: 600 + i as u64,
            response: Ok(resp.clone()),
        };
        let frame = MuxFrame::encode(0, FrameType::ControlResponse, &reply).unwrap();
        assert_eq!(frame.decode::<RpcReply>().unwrap().response.unwrap(), resp);
    }

    let ev = SequencedEvent {
        session_id: sid,
        seq: 42,
        timestamp_ms: 1_764_300_000_000,
        event: NormalizedSessionEvent::CheckpointCaptured { checkpoint: cp },
    };
    let frame = MuxFrame::encode(0, FrameType::SessionEvent, &ev).unwrap();
    assert_eq!(frame.decode::<SequencedEvent>().unwrap(), ev);
}
