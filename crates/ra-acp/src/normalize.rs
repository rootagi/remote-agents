use agent_client_protocol::{v1, v2};
use ra_proto::{
    NormalizedSessionEvent, PermissionOptionKindLite, PermissionOptionSummary, SessionStatus,
    ToolCallKindLite, ToolCallStatusLite,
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
            detail: None,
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
                detail: None,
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
                detail: None,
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
