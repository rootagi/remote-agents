use agent_client_protocol::{v1, v2};
use ra_proto::AgentCapabilitiesSummary;

/// Extract a normalized capability summary from an ACP v1 `InitializeResponse`.
#[must_use]
pub fn summarize_v1_capabilities(
    resp: &v1::schema::InitializeResponse,
) -> AgentCapabilitiesSummary {
    let caps = &resp.agent_capabilities;
    let resume_session = caps.session_capabilities.resume.is_some();

    AgentCapabilitiesSummary {
        protocol_version: resp.protocol_version.as_u16(),
        agent_name: resp
            .agent_info
            .as_ref()
            .map(|i| i.title.clone().unwrap_or_else(|| i.name.clone())),
        agent_version: resp.agent_info.as_ref().map(|i| i.version.clone()),
        load_session: caps.load_session,
        resume_session,
        image_prompt: caps.prompt_capabilities.image,
        embedded_context: caps.prompt_capabilities.embedded_context,
        llm_providers: caps.providers.is_some(),
        auth_methods: resp
            .auth_methods
            .iter()
            .map(|m| m.id().to_string())
            .collect(),
    }
}

/// Extract a normalized capability summary from an ACP v2 `InitializeResponse`.
#[must_use]
pub fn summarize_v2_capabilities(
    resp: &v2::schema::InitializeResponse,
) -> AgentCapabilitiesSummary {
    let session_caps = resp.capabilities.session.as_ref();
    let prompt_caps = session_caps.and_then(|s| s.prompt.as_ref());
    let has_session = session_caps.is_some();

    AgentCapabilitiesSummary {
        protocol_version: resp.protocol_version.as_u16(),
        agent_name: Some(
            resp.info
                .title
                .clone()
                .unwrap_or_else(|| resp.info.name.clone()),
        ),
        agent_version: Some(resp.info.version.clone()),
        load_session: has_session,
        resume_session: has_session,
        image_prompt: prompt_caps.and_then(|p| p.image.as_ref()).is_some(),
        embedded_context: prompt_caps
            .and_then(|p| p.embedded_context.as_ref())
            .is_some(),
        llm_providers: resp.capabilities.providers.is_some(),
        auth_methods: resp
            .auth_methods
            .iter()
            .map(|m| m.method_id().to_string())
            .collect(),
    }
}
