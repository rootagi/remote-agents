use agent_client_protocol::{v1, v2};
use ra_proto::{
    AvailableCommandSummary, NormalizedSessionEvent, PermissionOptionKindLite,
    PermissionOptionSummary, SessionConfigChoice, SessionConfigOptionSummary, SessionStatus,
    ToolCallDiffSummary, ToolCallKindLite, ToolCallStatusLite,
};

fn extract_v1_content_text(block: &v1::schema::ContentBlock) -> String {
    match block {
        v1::schema::ContentBlock::Text(t) => t.text.clone(),
        v1::schema::ContentBlock::ResourceLink(r) => format!("[resource: {}]", r.uri),
        v1::schema::ContentBlock::Image(img) => format!("[image: {}]", img.mime_type),
        v1::schema::ContentBlock::Audio(aud) => format!("[audio: {}]", aud.mime_type),
        v1::schema::ContentBlock::Resource(_) => "[embedded resource]".to_string(),
        _ => "[unsupported content block]".to_string(),
    }
}

fn extract_v2_content_text(block: &v2::schema::ContentBlock) -> String {
    match block {
        v2::schema::ContentBlock::Text(t) => t.text.clone(),
        v2::schema::ContentBlock::ResourceLink(r) => format!("[resource: {}]", r.uri),
        v2::schema::ContentBlock::Image(img) => format!("[image: {}]", img.mime_type),
        v2::schema::ContentBlock::Audio(aud) => format!("[audio: {}]", aud.mime_type),
        v2::schema::ContentBlock::Resource(_) => "[embedded resource]".to_string(),
        _ => "[unsupported content block]".to_string(),
    }
}

macro_rules! impl_enum_mappers {
    ($mod_name:ident, $version:ident) => {
        mod $mod_name {
            use super::{PermissionOptionKindLite, ToolCallKindLite, ToolCallStatusLite};
            use agent_client_protocol::$version::schema as s;

            pub fn map_tool_kind(kind: &s::ToolKind) -> ToolCallKindLite {
                match kind {
                    s::ToolKind::Read => ToolCallKindLite::Read,
                    s::ToolKind::Edit => ToolCallKindLite::Edit,
                    s::ToolKind::Delete => ToolCallKindLite::Delete,
                    s::ToolKind::Move => ToolCallKindLite::Move,
                    s::ToolKind::Search => ToolCallKindLite::Search,
                    s::ToolKind::Execute => ToolCallKindLite::Execute,
                    s::ToolKind::Think => ToolCallKindLite::Think,
                    s::ToolKind::Fetch => ToolCallKindLite::Fetch,
                    _ => ToolCallKindLite::Other,
                }
            }

            pub fn map_tool_status(status: &s::ToolCallStatus) -> ToolCallStatusLite {
                match status {
                    s::ToolCallStatus::Pending => ToolCallStatusLite::Pending,
                    s::ToolCallStatus::InProgress => ToolCallStatusLite::InProgress,
                    s::ToolCallStatus::Completed => ToolCallStatusLite::Completed,
                    s::ToolCallStatus::Failed => ToolCallStatusLite::Failed,
                    _ => ToolCallStatusLite::Pending,
                }
            }

            pub fn map_permission_kind(kind: &s::PermissionOptionKind) -> PermissionOptionKindLite {
                match kind {
                    s::PermissionOptionKind::AllowOnce => PermissionOptionKindLite::AllowOnce,
                    s::PermissionOptionKind::AllowAlways => PermissionOptionKindLite::AllowAlways,
                    s::PermissionOptionKind::RejectOnce => PermissionOptionKindLite::RejectOnce,
                    s::PermissionOptionKind::RejectAlways => PermissionOptionKindLite::RejectAlways,
                    _ => PermissionOptionKindLite::Unknown,
                }
            }
        }
    };
}

impl_enum_mappers!(v1_map, v1);
impl_enum_mappers!(v2_map, v2);

fn extract_v1_tool_content_detail(items: &[v1::schema::ToolCallContent]) -> Option<String> {
    let mut parts = Vec::new();
    for item in items {
        match item {
            v1::schema::ToolCallContent::Content(c) => {
                let text = extract_v1_content_text(&c.content);
                if !text.trim().is_empty() {
                    parts.push(text);
                }
            }
            v1::schema::ToolCallContent::Diff(d) => {
                parts.push(format!(
                    "diff {} ({} -> {} bytes)",
                    d.path.display(),
                    d.old_text.as_ref().map_or(0, String::len),
                    d.new_text.len()
                ));
            }
            v1::schema::ToolCallContent::Terminal(t) => {
                parts.push(format!("[terminal: {}]", t.terminal_id.0));
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn extract_v2_tool_content_detail(items: &[v2::schema::ToolCallContent]) -> Option<String> {
    let mut parts = Vec::new();
    for item in items {
        match item {
            v2::schema::ToolCallContent::Content(c) => {
                let text = extract_v2_content_text(&c.content);
                if !text.trim().is_empty() {
                    parts.push(text);
                }
            }
            v2::schema::ToolCallContent::Diff(d) => {
                if let Some(patch) = &d.patch {
                    parts.push(patch.text.clone());
                } else {
                    for ch in &d.changes {
                        parts.push(format!("{:?}", ch.operation));
                    }
                }
            }
            v2::schema::ToolCallContent::Terminal(t) => {
                parts.push(format!("[terminal: {}]", t.terminal_id.0));
            }
            _ => {}
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n"))
    }
}

fn map_v1_config_category(cat: &v1::schema::SessionConfigOptionCategory) -> String {
    match cat {
        v1::schema::SessionConfigOptionCategory::Mode => "mode".to_string(),
        v1::schema::SessionConfigOptionCategory::Model => "model".to_string(),
        v1::schema::SessionConfigOptionCategory::ModelConfig => "model_config".to_string(),
        v1::schema::SessionConfigOptionCategory::ThoughtLevel => "thought_level".to_string(),
        v1::schema::SessionConfigOptionCategory::Other(s) => s.clone(),
        _ => "other".to_string(),
    }
}

fn map_v2_config_category(cat: &v2::schema::SessionConfigOptionCategory) -> String {
    match cat {
        v2::schema::SessionConfigOptionCategory::Mode => "mode".to_string(),
        v2::schema::SessionConfigOptionCategory::Model => "model".to_string(),
        v2::schema::SessionConfigOptionCategory::ModelConfig => "model_config".to_string(),
        v2::schema::SessionConfigOptionCategory::ThoughtLevel => "thought_level".to_string(),
        v2::schema::SessionConfigOptionCategory::Other(s) => s.clone(),
        _ => "other".to_string(),
    }
}

/// Normalize ACP v1 `SessionConfigOption` list (plus optional legacy `SessionModeState`) into
/// `SessionConfigOptionSummary` entries.
#[must_use]
pub fn normalize_v1_config_options(
    options: &[v1::schema::SessionConfigOption],
    modes: Option<&v1::schema::SessionModeState>,
) -> Vec<SessionConfigOptionSummary> {
    let mut out = Vec::with_capacity(options.len() + usize::from(modes.is_some()));
    for opt in options {
        let (current_value, choices) = match &opt.kind {
            v1::schema::SessionConfigKind::Select(sel) => {
                let choices = match &sel.options {
                    v1::schema::SessionConfigSelectOptions::Ungrouped(items) => items
                        .iter()
                        .map(|item| SessionConfigChoice {
                            value: item.value.0.to_string(),
                            name: item.name.clone(),
                            description: item.description.clone(),
                            group: None,
                        })
                        .collect(),
                    v1::schema::SessionConfigSelectOptions::Grouped(groups) => groups
                        .iter()
                        .flat_map(|g| {
                            g.options.iter().map(|item| SessionConfigChoice {
                                value: item.value.0.to_string(),
                                name: item.name.clone(),
                                description: item.description.clone(),
                                group: Some(g.name.clone()),
                            })
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                (sel.current_value.0.to_string(), choices)
            }
            v1::schema::SessionConfigKind::Boolean(b) => (
                b.current_value.to_string(),
                vec![
                    SessionConfigChoice {
                        value: "true".to_string(),
                        name: "Enabled".to_string(),
                        description: None,
                        group: None,
                    },
                    SessionConfigChoice {
                        value: "false".to_string(),
                        name: "Disabled".to_string(),
                        description: None,
                        group: None,
                    },
                ],
            ),
            _ => continue,
        };
        out.push(SessionConfigOptionSummary {
            config_id: opt.id.0.to_string(),
            name: opt.name.clone(),
            description: opt.description.clone(),
            category: opt.category.as_ref().map(map_v1_config_category),
            current_value,
            choices,
        });
    }

    if let Some(mode_state) = modes {
        let has_mode_option = out
            .iter()
            .any(|o| o.category.as_deref() == Some("mode") || o.config_id == "mode");
        if !has_mode_option && !mode_state.available_modes.is_empty() {
            out.push(SessionConfigOptionSummary {
                config_id: "mode".to_string(),
                name: "Mode".to_string(),
                description: Some("Session approval / collaboration mode".to_string()),
                category: Some("mode".to_string()),
                current_value: mode_state.current_mode_id.0.to_string(),
                choices: mode_state
                    .available_modes
                    .iter()
                    .map(|m| SessionConfigChoice {
                        value: m.id.0.to_string(),
                        name: m.name.clone(),
                        description: m.description.clone(),
                        group: None,
                    })
                    .collect(),
            });
        }
    }

    out
}

/// Normalize ACP v2 `SessionConfigOption` list into `SessionConfigOptionSummary` entries.
#[must_use]
pub fn normalize_v2_config_options(
    options: &[v2::schema::SessionConfigOption],
) -> Vec<SessionConfigOptionSummary> {
    let mut out = Vec::with_capacity(options.len());
    for opt in options {
        let (current_value, choices) = match &opt.kind {
            v2::schema::SessionConfigKind::Select(sel) => {
                let choices = match &sel.options {
                    v2::schema::SessionConfigSelectOptions::Ungrouped(items) => items
                        .iter()
                        .map(|item| SessionConfigChoice {
                            value: item.value.0.to_string(),
                            name: item.name.clone(),
                            description: item.description.clone(),
                            group: None,
                        })
                        .collect(),
                    v2::schema::SessionConfigSelectOptions::Grouped(groups) => groups
                        .iter()
                        .flat_map(|g| {
                            g.options.iter().map(|item| SessionConfigChoice {
                                value: item.value.0.to_string(),
                                name: item.name.clone(),
                                description: item.description.clone(),
                                group: Some(g.name.clone()),
                            })
                        })
                        .collect(),
                    _ => Vec::new(),
                };
                (sel.current_value.0.to_string(), choices)
            }
            v2::schema::SessionConfigKind::Boolean(b) => (
                b.current_value.to_string(),
                vec![
                    SessionConfigChoice {
                        value: "true".to_string(),
                        name: "Enabled".to_string(),
                        description: None,
                        group: None,
                    },
                    SessionConfigChoice {
                        value: "false".to_string(),
                        name: "Disabled".to_string(),
                        description: None,
                        group: None,
                    },
                ],
            ),
            _ => continue,
        };
        out.push(SessionConfigOptionSummary {
            config_id: opt.config_id.0.to_string(),
            name: opt.name.clone(),
            description: opt.description.clone(),
            category: opt.category.as_ref().map(map_v2_config_category),
            current_value,
            choices,
        });
    }
    out
}

fn meta_u64(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
    keys: &[&str],
) -> Option<u64> {
    let map = meta?;
    for key in keys {
        if let Some(v) = map.get(*key).and_then(serde_json::Value::as_u64) {
            return Some(v);
        }
    }
    None
}

fn meta_string(
    meta: Option<&serde_json::Map<String, serde_json::Value>>,
    keys: &[&str],
) -> Option<String> {
    let map = meta?;
    for key in keys {
        if let Some(v) = map.get(*key).and_then(serde_json::Value::as_str) {
            return Some(v.to_string());
        }
    }
    None
}

/// Convert an ACP v1 `SessionUpdate` notification payload into `NormalizedSessionEvent`.
#[must_use]
pub fn normalize_v1_session_update(
    update: &v1::schema::SessionUpdate,
) -> Option<NormalizedSessionEvent> {
    match update {
        v1::schema::SessionUpdate::UserMessageChunk(chunk) => {
            Some(NormalizedSessionEvent::UserMessage {
                text: extract_v1_content_text(&chunk.content),
            })
        }
        v1::schema::SessionUpdate::AgentMessageChunk(chunk) => {
            Some(NormalizedSessionEvent::MessageChunk {
                text: extract_v1_content_text(&chunk.content),
            })
        }
        v1::schema::SessionUpdate::AgentThoughtChunk(chunk) => {
            Some(NormalizedSessionEvent::ThoughtChunk {
                text: extract_v1_content_text(&chunk.content),
            })
        }
        v1::schema::SessionUpdate::ToolCall(tc) => Some(NormalizedSessionEvent::ToolCallUpdate {
            tool_call_id: tc.tool_call_id.0.to_string(),
            title: Some(tc.title.clone()),
            kind: Some(v1_map::map_tool_kind(&tc.kind)),
            status: Some(v1_map::map_tool_status(&tc.status)),
            detail: extract_v1_tool_content_detail(&tc.content),
            locations: tc
                .locations
                .iter()
                .map(|loc| loc.path.display().to_string())
                .collect(),
        }),
        v1::schema::SessionUpdate::ToolCallUpdate(tcu) => {
            Some(NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id: tcu.tool_call_id.0.to_string(),
                title: tcu.fields.title.clone(),
                kind: tcu.fields.kind.as_ref().map(v1_map::map_tool_kind),
                status: tcu.fields.status.as_ref().map(v1_map::map_tool_status),
                detail: tcu
                    .fields
                    .content
                    .as_deref()
                    .and_then(extract_v1_tool_content_detail),
                locations: tcu
                    .fields
                    .locations
                    .as_ref()
                    .map(|locs| locs.iter().map(|l| l.path.display().to_string()).collect())
                    .unwrap_or_default(),
            })
        }
        v1::schema::SessionUpdate::Plan(plan) => Some(NormalizedSessionEvent::PlanUpdate {
            entries: plan.entries.iter().map(|e| e.content.clone()).collect(),
        }),
        v1::schema::SessionUpdate::AvailableCommandsUpdate(upd) => {
            Some(NormalizedSessionEvent::AvailableCommandsUpdated {
                commands: upd
                    .available_commands
                    .iter()
                    .map(|c| AvailableCommandSummary {
                        name: c.name.clone(),
                        description: c.description.clone(),
                        input_hint: c.input.as_ref().and_then(|i| match i {
                            v1::schema::AvailableCommandInput::Unstructured(u) => {
                                Some(u.hint.clone())
                            }
                            _ => None,
                        }),
                    })
                    .collect(),
            })
        }
        v1::schema::SessionUpdate::CurrentModeUpdate(mode) => {
            Some(NormalizedSessionEvent::CurrentModeUpdated {
                mode_id: ra_proto::sanitize_terminal_text(&mode.current_mode_id.0),
            })
        }
        v1::schema::SessionUpdate::ConfigOptionUpdate(upd) => {
            Some(NormalizedSessionEvent::ConfigOptionsUpdated {
                options: normalize_v1_config_options(&upd.config_options, None),
            })
        }
        v1::schema::SessionUpdate::UsageUpdate(usage) => {
            let meta = usage.meta.as_ref();
            Some(NormalizedSessionEvent::UsageUpdated {
                used_tokens: usage.used,
                context_size: usage.size,
                cost_amount: usage.cost.as_ref().map(|c| c.amount.to_string()),
                cost_currency: usage.cost.as_ref().map(|c| c.currency.clone()),
                input_tokens: meta_u64(meta, &["inputTokens", "input_tokens"]),
                output_tokens: meta_u64(meta, &["outputTokens", "output_tokens"]),
                cached_input_tokens: meta_u64(
                    meta,
                    &[
                        "cachedInputTokens",
                        "cached_input_tokens",
                        "cacheReadTokens",
                    ],
                ),
                reasoning_tokens: meta_u64(
                    meta,
                    &[
                        "reasoningTokens",
                        "reasoning_tokens",
                        "reasoningOutputTokens",
                    ],
                ),
                rate_limit_summary: meta_string(meta, &["rateLimitSummary", "rate_limit_summary"]),
            })
        }
        _ => None,
    }
}

/// Convert an ACP v1 `RequestPermissionRequest` into a `PermissionRequested` event.
#[must_use]
pub fn normalize_v1_permission_request(
    approval_id: String,
    req: &v1::schema::RequestPermissionRequest,
) -> NormalizedSessionEvent {
    let title = req
        .tool_call
        .fields
        .title
        .clone()
        .unwrap_or_else(|| "Agent permission request".to_string());
    let kind = req
        .tool_call
        .fields
        .kind
        .as_ref()
        .map(v1_map::map_tool_kind)
        .unwrap_or(ToolCallKindLite::Other);
    let locations = req
        .tool_call
        .fields
        .locations
        .as_ref()
        .map(|locs| locs.iter().map(|l| l.path.display().to_string()).collect())
        .unwrap_or_default();

    let options = req
        .options
        .iter()
        .map(|opt| PermissionOptionSummary {
            option_id: opt.option_id.0.to_string(),
            name: opt.name.clone(),
            kind: v1_map::map_permission_kind(&opt.kind),
        })
        .collect();

    NormalizedSessionEvent::PermissionRequested {
        approval_id,
        tool_call_id: req.tool_call.tool_call_id.0.to_string(),
        title,
        kind,
        locations,
        options,
    }
}

/// Convert an ACP v2 `SessionUpdate` notification payload into `NormalizedSessionEvent`.
#[must_use]
pub fn normalize_v2_session_update(
    update: &v2::schema::SessionUpdate,
) -> Option<NormalizedSessionEvent> {
    match update {
        v2::schema::SessionUpdate::UserMessageChunk(chunk) => {
            Some(NormalizedSessionEvent::UserMessage {
                text: extract_v2_content_text(&chunk.content),
            })
        }
        v2::schema::SessionUpdate::AgentMessageChunk(chunk) => {
            Some(NormalizedSessionEvent::MessageChunk {
                text: extract_v2_content_text(&chunk.content),
            })
        }
        v2::schema::SessionUpdate::AgentThoughtChunk(chunk) => {
            Some(NormalizedSessionEvent::ThoughtChunk {
                text: extract_v2_content_text(&chunk.content),
            })
        }
        v2::schema::SessionUpdate::ToolCallUpdate(tcu) => {
            Some(NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id: tcu.tool_call_id.0.to_string(),
                title: tcu.title.value().cloned(),
                kind: tcu.kind.value().map(v2_map::map_tool_kind),
                status: tcu.status.value().map(v2_map::map_tool_status),
                detail: tcu
                    .content
                    .value()
                    .and_then(|c| extract_v2_tool_content_detail(c)),
                locations: tcu
                    .locations
                    .value()
                    .map(|locs| {
                        locs.iter()
                            .map(|l| l.path.0.display().to_string())
                            .collect()
                    })
                    .unwrap_or_default(),
            })
        }
        v2::schema::SessionUpdate::ToolCallContentChunk(chunk) => match &chunk.content {
            v2::schema::ToolCallContent::Diff(diff) => Some(NormalizedSessionEvent::ToolCallDiff {
                tool_call_id: chunk.tool_call_id.0.to_string(),
                diffs: diff
                    .changes
                    .iter()
                    .map(|c| {
                        let path = match &c.operation {
                            v2::schema::DiffChangeOperation::Add(p)
                            | v2::schema::DiffChangeOperation::Delete(p)
                            | v2::schema::DiffChangeOperation::Modify(p) => {
                                p.path.0.display().to_string()
                            }
                            v2::schema::DiffChangeOperation::Move(p)
                            | v2::schema::DiffChangeOperation::Copy(p) => {
                                p.path.0.display().to_string()
                            }
                            _ => String::new(),
                        };
                        ToolCallDiffSummary {
                            path,
                            old_text: None,
                            new_text: None,
                            patch: diff.patch.as_ref().map(|p| p.text.clone()),
                        }
                    })
                    .collect(),
            }),
            v2::schema::ToolCallContent::Content(c) => {
                Some(NormalizedSessionEvent::ToolCallOutputDelta {
                    tool_call_id: chunk.tool_call_id.0.to_string(),
                    text: extract_v2_content_text(&c.content),
                })
            }
            _ => None,
        },
        v2::schema::SessionUpdate::PlanUpdate(plan) => {
            let entries = match &plan.plan {
                v2::schema::PlanUpdateContent::Items(items) => {
                    items.entries.iter().map(|e| e.content.clone()).collect()
                }
                v2::schema::PlanUpdateContent::Markdown(md) => vec![md.content.clone()],
                _ => Vec::new(),
            };
            Some(NormalizedSessionEvent::PlanUpdate { entries })
        }
        v2::schema::SessionUpdate::AvailableCommandsUpdate(upd) => {
            Some(NormalizedSessionEvent::AvailableCommandsUpdated {
                commands: upd
                    .available_commands
                    .iter()
                    .map(|c| {
                        let input_hint = match c {
                            v2::schema::AvailableCommand::Command(cmd) => {
                                cmd.input.as_ref().and_then(|i| match i {
                                    v2::schema::AvailableCommandInput::Text(t) => {
                                        Some(t.hint.clone())
                                    }
                                    _ => None,
                                })
                            }
                            _ => None,
                        };
                        AvailableCommandSummary {
                            name: c.name().to_string(),
                            description: c.description().to_string(),
                            input_hint,
                        }
                    })
                    .collect(),
            })
        }
        v2::schema::SessionUpdate::ConfigOptionUpdate(upd) => {
            Some(NormalizedSessionEvent::ConfigOptionsUpdated {
                options: normalize_v2_config_options(&upd.config_options),
            })
        }
        v2::schema::SessionUpdate::UsageUpdate(usage) => {
            let cost = usage.cost.value();
            let meta = usage.meta.value();
            Some(NormalizedSessionEvent::UsageUpdated {
                used_tokens: usage.used,
                context_size: usage.size,
                cost_amount: cost.map(|c| c.amount.to_string()),
                cost_currency: cost.map(|c| c.currency.clone()),
                input_tokens: meta_u64(meta, &["inputTokens", "input_tokens"]),
                output_tokens: meta_u64(meta, &["outputTokens", "output_tokens"]),
                cached_input_tokens: meta_u64(
                    meta,
                    &[
                        "cachedInputTokens",
                        "cached_input_tokens",
                        "cacheReadTokens",
                    ],
                ),
                reasoning_tokens: meta_u64(
                    meta,
                    &[
                        "reasoningTokens",
                        "reasoning_tokens",
                        "reasoningOutputTokens",
                    ],
                ),
                rate_limit_summary: meta_string(meta, &["rateLimitSummary", "rate_limit_summary"]),
            })
        }
        v2::schema::SessionUpdate::Notice(notice) => {
            let msg = match &notice.description {
                Some(desc) => format!("{}: {}", notice.title, desc),
                None => notice.title.clone(),
            };
            Some(NormalizedSessionEvent::Notice {
                level: format!("{:?}", notice.severity).to_ascii_lowercase(),
                message: msg,
            })
        }
        v2::schema::SessionUpdate::StateUpdate(state) => match state {
            v2::schema::StateUpdate::Running(_) => Some(NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Running,
                detail: None,
            }),
            v2::schema::StateUpdate::Idle(_) => Some(NormalizedSessionEvent::StateChanged {
                status: SessionStatus::Idle,
                detail: None,
            }),
            v2::schema::StateUpdate::RequiresAction(_) => {
                Some(NormalizedSessionEvent::StateChanged {
                    status: SessionStatus::WaitingApproval,
                    detail: None,
                })
            }
            _ => None,
        },
        _ => None,
    }
}

/// Convert an ACP v2 `RequestPermissionRequest` into a `PermissionRequested` event.
#[must_use]
pub fn normalize_v2_permission_request(
    approval_id: String,
    req: &v2::schema::RequestPermissionRequest,
) -> NormalizedSessionEvent {
    let (tool_call_id, kind, locations) = match req.subject.as_ref() {
        Some(v2::schema::RequestPermissionSubject::ToolCall(sub)) => {
            let tc = &sub.tool_call;
            let k = tc
                .kind
                .value()
                .map(v2_map::map_tool_kind)
                .unwrap_or(ToolCallKindLite::Other);
            let locs = tc
                .locations
                .value()
                .map(|l| {
                    l.iter()
                        .map(|loc| loc.path.0.display().to_string())
                        .collect()
                })
                .unwrap_or_default();
            (tc.tool_call_id.0.to_string(), k, locs)
        }
        Some(v2::schema::RequestPermissionSubject::Command(cmd)) => (
            cmd.tool_call_id
                .as_ref()
                .map(|id| id.0.to_string())
                .unwrap_or_else(|| "command".into()),
            ToolCallKindLite::Execute,
            vec![cmd.cwd.0.display().to_string()],
        ),
        _ => (
            "permission".to_string(),
            ToolCallKindLite::Other,
            Vec::new(),
        ),
    };

    let options = req
        .options
        .iter()
        .map(|opt| PermissionOptionSummary {
            option_id: opt.option_id.0.to_string(),
            name: opt.name.clone(),
            kind: v2_map::map_permission_kind(&opt.kind),
        })
        .collect();

    NormalizedSessionEvent::PermissionRequested {
        approval_id,
        tool_call_id,
        title: req.title.clone(),
        kind,
        locations,
        options,
    }
}
