use agent_client_protocol::schema::ProtocolVersion;
use agent_client_protocol::{v1, v2};
use ra_acp::{
    normalize_v1_permission_request, normalize_v1_session_update, normalize_v2_permission_request,
    normalize_v2_session_update, summarize_v1_capabilities, summarize_v2_capabilities,
};
use ra_proto::{
    NormalizedSessionEvent, PermissionOptionKindLite, SessionStatus, ToolCallKindLite,
    ToolCallStatusLite, sanitize_terminal_text,
};
use std::path::PathBuf;

#[test]
fn summarize_v1_capabilities_extracts_all_flags_and_metadata() {
    let resp = v1::schema::InitializeResponse::new(ProtocolVersion::V1)
        .agent_info(v1::schema::Implementation::new("claude-acp", "1.4.2").title("Claude ACP"))
        .agent_capabilities(
            v1::schema::AgentCapabilities::new()
                .load_session(true)
                .prompt_capabilities(
                    v1::schema::PromptCapabilities::new()
                        .image(true)
                        .audio(false)
                        .embedded_context(true),
                )
                .mcp_capabilities(v1::schema::McpCapabilities::new().http(true).sse(false))
                .session_capabilities(
                    v1::schema::SessionCapabilities::new().additional_directories(
                        v1::schema::SessionAdditionalDirectoriesCapabilities::new(),
                    ),
                )
                .providers(v1::schema::ProvidersCapabilities::new()),
        )
        .auth_methods(vec![v1::schema::AuthMethod::Agent(
            v1::schema::AuthMethodAgent::new("oauth", "Sign in"),
        )]);

    let summary = summarize_v1_capabilities(&resp);
    assert_eq!(summary.protocol_version, 1);
    assert_eq!(summary.agent_name.as_deref(), Some("Claude ACP"));
    assert_eq!(summary.agent_version.as_deref(), Some("1.4.2"));
    assert!(summary.load_session);
    assert!(!summary.resume_session);
    assert!(summary.image_prompt);
    assert!(summary.embedded_context);
    assert!(summary.llm_providers);
    assert_eq!(summary.auth_methods, vec!["oauth".to_string()]);
}

#[test]
fn summarize_v1_capabilities_defaults_when_capabilities_absent() {
    let resp = v1::schema::InitializeResponse::new(ProtocolVersion::V1);
    let summary = summarize_v1_capabilities(&resp);
    assert_eq!(summary.protocol_version, 1);
    assert!(summary.agent_name.is_none());
    assert!(!summary.load_session);
    assert!(!summary.image_prompt);
    assert!(!summary.embedded_context);
    assert!(!summary.llm_providers);
    assert!(summary.auth_methods.is_empty());
}

#[test]
fn summarize_v2_capabilities_extracts_session_prompt_and_providers() {
    let resp = v2::schema::InitializeResponse::new(
        ProtocolVersion::V2,
        v2::schema::Implementation::new("codex-acp", "2.1.0"),
    )
    .capabilities(
        v2::schema::AgentCapabilities::new()
            .session(
                v2::schema::SessionCapabilities::new()
                    .prompt(
                        v2::schema::PromptCapabilities::new()
                            .image(v2::schema::PromptImageCapabilities::new())
                            .embedded_context(v2::schema::PromptEmbeddedContextCapabilities::new()),
                    )
                    .mcp(
                        v2::schema::McpCapabilities::new()
                            .http(v2::schema::McpHttpCapabilities::new()),
                    )
                    .additional_directories(
                        v2::schema::SessionAdditionalDirectoriesCapabilities::new(),
                    ),
            )
            .providers(v2::schema::ProvidersCapabilities::new()),
    )
    .auth_methods(vec![v2::schema::AuthMethod::Agent(
        v2::schema::AuthMethodAgent::new("api_key", "API Key"),
    )]);

    let summary = summarize_v2_capabilities(&resp);
    assert_eq!(summary.protocol_version, 2);
    assert_eq!(summary.agent_name.as_deref(), Some("codex-acp"));
    assert_eq!(summary.agent_version.as_deref(), Some("2.1.0"));
    assert!(summary.resume_session);
    assert!(summary.image_prompt);
    assert!(summary.embedded_context);
    assert!(summary.llm_providers);
    assert_eq!(summary.auth_methods, vec!["api_key".to_string()]);
}

#[test]
fn normalize_v1_session_updates_cover_all_variants_and_sanitize() {
    // 1. UserMessageChunk & AgentMessageChunk with hostile ANSI & BiDi
    let umsg = v1::schema::SessionUpdate::UserMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::from("\x1b[32mhi agent\x1b[0m"),
    ));
    match normalize_v1_session_update(&umsg).expect("user msg") {
        NormalizedSessionEvent::UserMessage { text } => {
            assert_eq!(sanitize_terminal_text(&text), "hi agent")
        }
        other => panic!("unexpected user msg event: {other:?}"),
    }

    let msg = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::from("\x1b]52;c;ZGF0YQ==\x07Safe \x1b[31mOutput\x1b[0m\u{202E}X"),
    ));
    match normalize_v1_session_update(&msg).expect("msg normalized") {
        NormalizedSessionEvent::MessageChunk { text } => {
            let safe = sanitize_terminal_text(&text);
            assert_eq!(safe, "Safe OutputX");
            assert!(!safe.contains('\x1b'));
            assert!(!safe.contains('\u{202E}'));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 2. AgentThoughtChunk
    let thought = v1::schema::SessionUpdate::AgentThoughtChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::from("analyzing \x1b[2Jcodebase"),
    ));
    match normalize_v1_session_update(&thought).expect("thought normalized") {
        NormalizedSessionEvent::ThoughtChunk { text } => {
            assert_eq!(sanitize_terminal_text(&text), "analyzing codebase")
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 3. ToolCall start across kinds and locations
    let tc = v1::schema::SessionUpdate::ToolCall(
        v1::schema::ToolCall::new("tc-100", "\x1b[1mEdit main.rs\x1b[0m")
            .kind(v1::schema::ToolKind::Edit)
            .status(v1::schema::ToolCallStatus::InProgress)
            .locations(vec![
                v1::schema::ToolCallLocation::new("/repo/src/main.rs").line(42),
            ]),
    );
    match normalize_v1_session_update(&tc).expect("tool call normalized") {
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id,
            title,
            kind,
            status,
            locations,
            ..
        } => {
            assert_eq!(tool_call_id, "tc-100");
            assert_eq!(
                title.as_deref().map(sanitize_terminal_text).as_deref(),
                Some("Edit main.rs")
            );
            assert_eq!(kind, Some(ToolCallKindLite::Edit));
            assert_eq!(status, Some(ToolCallStatusLite::InProgress));
            assert_eq!(locations.len(), 1);
            assert!(locations[0].contains("main.rs"));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 4. ToolCallUpdate with Diff content & Completed status
    let tcu = v1::schema::SessionUpdate::ToolCallUpdate(v1::schema::ToolCallUpdate::new(
        "tc-100",
        v1::schema::ToolCallUpdateFields::new()
            .status(v1::schema::ToolCallStatus::Completed)
            .title("Edited \x1b[32mfile")
            .content(vec![v1::schema::ToolCallContent::Diff(
                v1::schema::Diff::new("/repo/src/main.rs", "fn main() {}\x1b[31m")
                    .old_text("fn old() {}"),
            )]),
    ));
    match normalize_v1_session_update(&tcu).expect("tool update normalized") {
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id,
            title,
            status,
            detail,
            locations,
            ..
        } => {
            assert_eq!(tool_call_id, "tc-100");
            assert_eq!(
                title.as_deref().map(sanitize_terminal_text).as_deref(),
                Some("Edited file")
            );
            assert_eq!(status, Some(ToolCallStatusLite::Completed));
            let _ = locations;
            if let Some(d) = detail {
                let preview = sanitize_terminal_text(&d);
                assert!(!preview.contains('\x1b'));
            }
        }
        other => panic!("unexpected event: {other:?}"),
    }

    // 5. Plan & PlanUpdate
    let plan = v1::schema::SessionUpdate::Plan(v1::schema::Plan::new(vec![
        v1::schema::PlanEntry::new(
            "\x1b]0;pwn\x07Step one",
            v1::schema::PlanEntryPriority::High,
            v1::schema::PlanEntryStatus::InProgress,
        ),
        v1::schema::PlanEntry::new(
            "Step two",
            v1::schema::PlanEntryPriority::Low,
            v1::schema::PlanEntryStatus::Completed,
        ),
    ]));
    match normalize_v1_session_update(&plan).expect("plan normalized") {
        NormalizedSessionEvent::PlanUpdate { entries } => {
            assert_eq!(entries.len(), 2);
            assert!(sanitize_terminal_text(&entries[0]).contains("Step one"));
            assert!(!sanitize_terminal_text(&entries[0]).contains('\x1b'));
            assert!(entries[1].contains("Step two"));
        }
        other => panic!("unexpected event: {other:?}"),
    }

    let plan_items = v1::schema::SessionUpdate::PlanUpdate(v1::schema::PlanUpdate::new(
        v1::schema::PlanUpdateContent::items(
            "p-items",
            vec![v1::schema::PlanEntry::new(
                "Check \x1b[33mtests",
                v1::schema::PlanEntryPriority::Medium,
                v1::schema::PlanEntryStatus::InProgress,
            )],
        ),
    ));
    if let Some(ev) = normalize_v1_session_update(&plan_items) {
        match ev {
            NormalizedSessionEvent::PlanUpdate { entries } => {
                assert!(!entries.is_empty());
                assert!(sanitize_terminal_text(&entries.join("\n")).contains("Check tests"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    let plan_md = v1::schema::SessionUpdate::PlanUpdate(v1::schema::PlanUpdate::new(
        v1::schema::PlanUpdateContent::markdown("p-md", "# Plan\n- Check markdown"),
    ));
    if let Some(ev) = normalize_v1_session_update(&plan_md) {
        assert!(matches!(ev, NormalizedSessionEvent::PlanUpdate { .. }));
    }

    // 5b. Non-text ContentBlocks (Image & ResourceLink) in AgentMessageChunk
    let img_chunk = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::Image(v1::schema::ImageContent::new("AAAA", "image/png")),
    ));
    let _ = normalize_v1_session_update(&img_chunk);
    let link_chunk = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
        v1::schema::ContentBlock::ResourceLink(
            v1::schema::ResourceLink::new("file.rs", "file:///tmp/file.rs")
                .mime_type("text/x-rust"),
        ),
    ));
    let _ = normalize_v1_session_update(&link_chunk);

    // 5c. CompactionUpdate, PlanRemoved, ConfigOptionUpdate, AvailableCommandsUpdate, SessionInfoUpdate
    let compaction = v1::schema::SessionUpdate::CompactionUpdate(
        v1::schema::CompactionUpdate::new("cmp-1", v1::schema::CompactionStatus::Completed),
    );
    let _ = normalize_v1_session_update(&compaction);
    let plan_rm = v1::schema::SessionUpdate::PlanRemoved(v1::schema::PlanRemoved::new("p-old"));
    let _ = normalize_v1_session_update(&plan_rm);

    // 6. CurrentModeUpdate & Notice & UsageUpdate
    let mode = v1::schema::SessionUpdate::CurrentModeUpdate(v1::schema::CurrentModeUpdate::new(
        "plan\x1b[0m",
    ));
    if let Some(ev) = normalize_v1_session_update(&mode) {
        match ev {
            NormalizedSessionEvent::CurrentModeUpdated { mode_id } => {
                assert!(!mode_id.contains('\x1b'));
                assert!(mode_id.contains("plan"));
            }
            other => panic!("unexpected mode event: {other:?}"),
        }
    }

    let notice = v1::schema::SessionUpdate::Notice(
        v1::schema::Notice::new(v1::schema::NoticeSeverity::Warning, "\x1b[31mRate limit")
            .description("Retrying in \x1b]2;evil\x075s"),
    );
    if let Some(ev) = normalize_v1_session_update(&notice) {
        match ev {
            NormalizedSessionEvent::Notice { message, .. } => {
                let safe = sanitize_terminal_text(&message);
                assert!(!safe.contains('\x1b'));
                assert!(safe.contains("Rate limit"));
                assert!(safe.contains("Retrying in 5s"));
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    let usage = v1::schema::SessionUpdate::UsageUpdate(v1::schema::UsageUpdate::new(4096, 128000));
    if let Some(ev) = normalize_v1_session_update(&usage) {
        assert!(matches!(
            ev,
            NormalizedSessionEvent::UsageUpdated {
                used_tokens: 4096,
                context_size: 128000,
                ..
            }
        ));
    }
}

#[test]
fn normalize_v2_session_updates_cover_all_variants_and_sanitize() {
    // 1. AgentMessageChunk with text & unicode tags
    let msg = v2::schema::SessionUpdate::AgentMessageChunk(v2::schema::ContentChunk::new(
        v2::schema::ContentBlock::from("v2 \x1b[34mtext\x1b[0m\u{E0041}"),
        "msg-1",
    ));
    match normalize_v2_session_update(&msg).expect("v2 msg") {
        NormalizedSessionEvent::MessageChunk { text } => {
            assert_eq!(sanitize_terminal_text(&text), "v2 text")
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 2. AgentThoughtChunk
    let thought = v2::schema::SessionUpdate::AgentThoughtChunk(v2::schema::ContentChunk::new(
        v2::schema::ContentBlock::from("deep \u{009B}31mthought"),
        "t-1",
    ));
    match normalize_v2_session_update(&thought).expect("v2 thought") {
        NormalizedSessionEvent::ThoughtChunk { text } => {
            assert_eq!(sanitize_terminal_text(&text), "deep thought")
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 3. ToolCallUpdate (v2 unified upsert) with AbsolutePath location
    let tcu = v2::schema::SessionUpdate::ToolCallUpdate(
        v2::schema::ToolCallUpdate::new("tc-v2")
            .title("Read \x1b[32mconfig")
            .kind(v2::schema::ToolKind::Read)
            .status(v2::schema::ToolCallStatus::InProgress)
            .locations(vec![
                v2::schema::ToolCallLocation::new(v2::schema::AbsolutePath::from(PathBuf::from(
                    "/workspace/Cargo.toml",
                )))
                .line(15),
            ]),
    );
    match normalize_v2_session_update(&tcu).expect("v2 tool call") {
        NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id,
            title,
            kind,
            status,
            locations,
            ..
        } => {
            assert_eq!(tool_call_id, "tc-v2");
            assert_eq!(
                title.as_deref().map(sanitize_terminal_text).as_deref(),
                Some("Read config")
            );
            assert_eq!(kind, Some(ToolCallKindLite::Read));
            assert_eq!(status, Some(ToolCallStatusLite::InProgress));
            assert_eq!(locations.len(), 1);
            assert!(locations[0].contains("Cargo.toml"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 4. PlanUpdate (v2 items)
    let plan = v2::schema::SessionUpdate::PlanUpdate(v2::schema::PlanUpdate::new(
        v2::schema::PlanUpdateContent::items(
            "plan-main",
            vec![v2::schema::PlanEntry::new(
                "Implement Stage 3",
                v2::schema::PlanEntryPriority::Medium,
                v2::schema::PlanEntryStatus::Pending,
            )],
        ),
    ));
    match normalize_v2_session_update(&plan).expect("v2 plan") {
        NormalizedSessionEvent::PlanUpdate { entries } => {
            assert_eq!(entries.len(), 1);
            assert!(entries[0].contains("Implement Stage 3"));
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 5. Notice & StateUpdate::Idle & UsageUpdate
    let notice = v2::schema::SessionUpdate::Notice(
        v2::schema::Notice::new(v2::schema::NoticeSeverity::Error, "Upstream 503")
            .description("Local broker disconnected\x1b[0m"),
    );
    match normalize_v2_session_update(&notice).expect("v2 notice") {
        NormalizedSessionEvent::Notice { message, .. } => {
            let safe = sanitize_terminal_text(&message);
            assert!(safe.contains("Upstream 503"));
            assert!(safe.contains("Local broker disconnected"));
            assert!(!safe.contains('\x1b'));
        }
        other => panic!("unexpected: {other:?}"),
    }

    let idle = v2::schema::SessionUpdate::StateUpdate(v2::schema::StateUpdate::Idle(
        v2::schema::IdleStateUpdate::new().stop_reason(v2::schema::StopReason::EndTurn),
    ));
    if let Some(ev) = normalize_v2_session_update(&idle) {
        assert!(matches!(
            ev,
            NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Idle,
                ..
            }
        ));
    }

    let usage = v2::schema::SessionUpdate::UsageUpdate(v2::schema::UsageUpdate::new(9001, 200000));
    if let Some(ev) = normalize_v2_session_update(&usage) {
        assert!(matches!(
            ev,
            NormalizedSessionEvent::UsageUpdated {
                used_tokens: 9001,
                context_size: 200000,
                ..
            }
        ));
    }

    // 6. ConfigOptionUpdate (v2)
    let v2_cfg =
        v2::schema::SessionUpdate::ConfigOptionUpdate(v2::schema::ConfigOptionUpdate::new(vec![
            v2::schema::SessionConfigOption::select(
                "model",
                "Model",
                "gpt-5.4",
                vec![
                    v2::schema::SessionConfigSelectOption::new("gpt-5.4", "GPT-5.4")
                        .description("Latest flagship"),
                    v2::schema::SessionConfigSelectOption::new("gpt-5.3-codex", "GPT-5.3 Codex"),
                ],
            )
            .category(v2::schema::SessionConfigOptionCategory::Model),
        ]));
    match normalize_v2_session_update(&v2_cfg).expect("v2 config_option_update") {
        NormalizedSessionEvent::ConfigOptionsUpdated { options } => {
            assert_eq!(options.len(), 1);
            assert_eq!(options[0].config_id, "model");
            assert_eq!(options[0].category.as_deref(), Some("model"));
            assert_eq!(options[0].current_value, "gpt-5.4");
            assert_eq!(options[0].choices.len(), 2);
        }
        other => panic!("unexpected: {other:?}"),
    }

    // 7. v1 normalize_v1_config_options synthesizes mode option from SessionModeState
    let modes = v1::schema::SessionModeState::new(
        "ask",
        vec![
            v1::schema::SessionMode::new("ask", "Ask"),
            v1::schema::SessionMode::new("plan", "Plan"),
        ],
    );
    let v1_opts = ra_acp::normalize::normalize_v1_config_options(
        &[v1::schema::SessionConfigOption::select(
            "reasoning_effort",
            "Reasoning Effort",
            "high",
            vec![
                v1::schema::SessionConfigSelectOption::new("medium", "Medium"),
                v1::schema::SessionConfigSelectOption::new("high", "High"),
            ],
        )
        .category(v1::schema::SessionConfigOptionCategory::ThoughtLevel)],
        Some(&modes),
    );
    assert_eq!(v1_opts.len(), 2);
    assert_eq!(v1_opts[0].category.as_deref(), Some("thought_level"));
    assert_eq!(v1_opts[1].config_id, "mode");
    assert_eq!(v1_opts[1].current_value, "ask");
    assert_eq!(v1_opts[1].choices.len(), 2);
}

#[test]
fn normalize_v1_and_v2_permission_requests_sanitize_and_map_options() {
    let v1_req = v1::schema::RequestPermissionRequest::new(
        "s1",
        v1::schema::ToolCallUpdate::new(
            "tc-danger",
            v1::schema::ToolCallUpdateFields::new()
                .title("\x1b]52;c;evil\x07rm -rf /tmp/x")
                .kind(v1::schema::ToolKind::Delete),
        ),
        vec![
            v1::schema::PermissionOption::new(
                "opt-allow",
                "Allow \x1b[32mOnce",
                v1::schema::PermissionOptionKind::AllowOnce,
            ),
            v1::schema::PermissionOption::new(
                "opt-always",
                "Always Allow",
                v1::schema::PermissionOptionKind::AllowAlways,
            ),
            v1::schema::PermissionOption::new(
                "opt-deny",
                "Reject",
                v1::schema::PermissionOptionKind::RejectOnce,
            ),
            v1::schema::PermissionOption::new(
                "opt-never",
                "Reject Always",
                v1::schema::PermissionOptionKind::RejectAlways,
            ),
        ],
    );

    match normalize_v1_permission_request("req-1".into(), &v1_req) {
        NormalizedSessionEvent::PermissionRequested {
            approval_id,
            tool_call_id,
            title,
            kind,
            options,
            ..
        } => {
            assert_eq!(approval_id, "req-1");
            assert_eq!(tool_call_id, "tc-danger");
            assert_eq!(sanitize_terminal_text(&title), "rm -rf /tmp/x");
            assert_eq!(kind, ToolCallKindLite::Delete);
            assert_eq!(options.len(), 4);
            assert_eq!(sanitize_terminal_text(&options[0].name), "Allow Once");
            assert_eq!(options[0].kind, PermissionOptionKindLite::AllowOnce);
            assert_eq!(options[1].kind, PermissionOptionKindLite::AllowAlways);
            assert_eq!(options[2].kind, PermissionOptionKindLite::RejectOnce);
            assert_eq!(options[3].kind, PermissionOptionKindLite::RejectAlways);
        }
        other => panic!("unexpected v1 permission event: {other:?}"),
    }

    let v2_req = v2::schema::RequestPermissionRequest::new(
        "s2",
        "Run \x1b[31mCommand",
        vec![v2::schema::PermissionOption::new(
            "allow-1",
            "Run\u{202E}Now",
            v2::schema::PermissionOptionKind::AllowOnce,
        )],
    )
    .description("Clean \x1bPignored\x1b\\workspace")
    .subject(v2::schema::RequestPermissionSubject::from(
        v2::schema::CommandPermissionSubject::new(
            "cargo clean\x1b[0m",
            v2::schema::AbsolutePath::from(PathBuf::from("/workspace")),
        ),
    ));

    match normalize_v2_permission_request("req-2".into(), &v2_req) {
        NormalizedSessionEvent::PermissionRequested {
            approval_id,
            title,
            options,
            locations,
            ..
        } => {
            assert_eq!(approval_id, "req-2");
            let safe_title = sanitize_terminal_text(&title);
            assert!(!safe_title.contains('\x1b'));
            assert!(safe_title.contains("Run Command") || safe_title.contains("cargo clean"));
            assert!(!locations.is_empty() || safe_title.contains("Command"));
            assert_eq!(options.len(), 1);
            assert_eq!(sanitize_terminal_text(&options[0].name), "RunNow");
        }
        other => panic!("unexpected v2 permission event: {other:?}"),
    }
}

#[test]
fn normalize_tool_call_kinds_and_statuses_map_exhaustively() {
    let v1_kinds = [
        (v1::schema::ToolKind::Read, ToolCallKindLite::Read),
        (v1::schema::ToolKind::Edit, ToolCallKindLite::Edit),
        (v1::schema::ToolKind::Delete, ToolCallKindLite::Delete),
        (v1::schema::ToolKind::Move, ToolCallKindLite::Move),
        (v1::schema::ToolKind::Search, ToolCallKindLite::Search),
        (v1::schema::ToolKind::Execute, ToolCallKindLite::Execute),
        (v1::schema::ToolKind::Think, ToolCallKindLite::Think),
        (v1::schema::ToolKind::Fetch, ToolCallKindLite::Fetch),
        (v1::schema::ToolKind::Other, ToolCallKindLite::Other),
    ];
    for (src, dst) in v1_kinds {
        let upd =
            v1::schema::SessionUpdate::ToolCall(v1::schema::ToolCall::new("k", "title").kind(src));
        match normalize_v1_session_update(&upd).unwrap() {
            NormalizedSessionEvent::ToolCallUpdate { kind, .. } => assert_eq!(kind, Some(dst)),
            other => panic!("unexpected: {other:?}"),
        }
    }

    let v2_statuses = [
        (
            v2::schema::ToolCallStatus::Pending,
            ToolCallStatusLite::Pending,
        ),
        (
            v2::schema::ToolCallStatus::InProgress,
            ToolCallStatusLite::InProgress,
        ),
        (
            v2::schema::ToolCallStatus::Completed,
            ToolCallStatusLite::Completed,
        ),
        (
            v2::schema::ToolCallStatus::Failed,
            ToolCallStatusLite::Failed,
        ),
    ];
    for (src, dst) in v2_statuses {
        let upd = v2::schema::SessionUpdate::ToolCallUpdate(
            v2::schema::ToolCallUpdate::new("s").status(src),
        );
        match normalize_v2_session_update(&upd).unwrap() {
            NormalizedSessionEvent::ToolCallUpdate { status, .. } => assert_eq!(status, Some(dst)),
            other => panic!("unexpected: {other:?}"),
        }
    }
}

#[test]
fn fuzz_like_adversarial_acp_updates_never_leak_escape_sequences() {
    let hostile_payloads = [
        "\x1b]52;c;dGVzdA==\x07normal",
        "\x1b[38;5;196mred\x1b[0m",
        "\u{009B}2J\u{009B}Hclear",
        "safe\x1bPtmux;\x1b\\done",
        "bidi\u{202E}evil\u{202C}",
        "tags\u{E0001}\u{E007F}hidden",
    ];
    for payload in hostile_payloads {
        let u1 = v1::schema::SessionUpdate::AgentMessageChunk(v1::schema::ContentChunk::new(
            v1::schema::ContentBlock::from(payload),
        ));
        if let Some(NormalizedSessionEvent::MessageChunk { text }) =
            normalize_v1_session_update(&u1)
        {
            let clean = sanitize_terminal_text(&text);
            assert!(!clean.contains('\x1b'));
            assert!(!clean.contains('\u{009B}'));
            assert!(!clean.contains('\u{202E}'));
            assert!(!clean.contains('\u{E0001}'));
        }

        let u2 = v2::schema::SessionUpdate::AgentMessageChunk(v2::schema::ContentChunk::new(
            v2::schema::ContentBlock::from(payload),
            "m-fuzz",
        ));
        if let Some(NormalizedSessionEvent::MessageChunk { text }) =
            normalize_v2_session_update(&u2)
        {
            let clean = sanitize_terminal_text(&text);
            assert!(!clean.contains('\x1b'));
            assert!(!clean.contains('\u{009B}'));
            assert!(!clean.contains('\u{202E}'));
            assert!(!clean.contains('\u{E0001}'));
        }
    }
}
