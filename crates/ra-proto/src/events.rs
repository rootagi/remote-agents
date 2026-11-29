use crate::rpc::{CheckpointSummary, EphemeralAuthFile, RemotePortInfo};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Lifecycle state of a managed remote session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum SessionStatus {
    Initializing,
    Idle,
    Running,
    WaitingApproval,
    Interrupted,
    Failed,
    Closed,
}

/// Execution / permission preset requested by the user for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionMode {
    #[default]
    Ask,
    AcceptEdits,
    Plan,
    Bypass,
}

impl std::fmt::Display for PermissionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let s = match self {
            Self::Ask => "ask",
            Self::AcceptEdits => "accept_edits",
            Self::Plan => "plan",
            Self::Bypass => "bypass",
        };
        f.write_str(s)
    }
}

/// Summary metadata for a persisted or live session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub ra_session_id: Uuid,
    pub agent_id: String,
    pub upstream_session_id: Option<String>,
    pub workspace_cwd: String,
    pub title: Option<String>,
    pub status: SessionStatus,
    pub permission_mode: PermissionMode,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub last_seq: u64,
}

/// Normalized tool call classification.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallKindLite {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    Other,
}

/// Normalized tool call status.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolCallStatusLite {
    Pending,
    InProgress,
    Completed,
    Failed,
    Cancelled,
}

/// Normalized permission option category.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PermissionOptionKindLite {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    Unknown,
}

/// User-selectable option in a tool permission prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PermissionOptionSummary {
    pub option_id: String,
    pub name: String,
    pub kind: PermissionOptionKindLite,
}

/// User's response to a pending `PermissionRequested` event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PermissionDecision {
    Selected(String),
    Cancelled,
}

/// Optional attachment staged on the remote workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentInput {
    pub filename: String,
    pub mime_type: String,
    pub data_base64: String,
}

/// Slash/agent command advertised dynamically over ACP `AvailableCommandsUpdate`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AvailableCommandSummary {
    pub name: String,
    pub description: String,
    #[serde(default)]
    pub input_hint: Option<String>,
}

/// Selectable choice within an ACP session configuration option (model, reasoning effort, mode, etc.).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionConfigChoice {
    pub value: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub group: Option<String>,
}

/// Normalized ACP session configuration option advertised via `session/new`, `session/load`,
/// `config_option_update`, or `codex app-server` `model/list`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionConfigOptionSummary {
    pub config_id: String,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub category: Option<String>,
    pub current_value: String,
    #[serde(default)]
    pub choices: Vec<SessionConfigChoice>,
}

/// File modification diff emitted inside a tool call update.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolCallDiffSummary {
    pub path: String,
    #[serde(default)]
    pub old_text: Option<String>,
    #[serde(default)]
    pub new_text: Option<String>,
    #[serde(default)]
    pub patch: Option<String>,
}

/// Acknowledgement returned when a prompt is accepted for execution.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PromptAck {
    pub ra_session_id: Uuid,
    pub accepted_seq: u64,
}

/// Monotonically sequenced session event persisted by `remote-agentsd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SequencedEvent {
    pub session_id: Uuid,
    pub seq: u64,
    pub timestamp_ms: i64,
    pub event: NormalizedSessionEvent,
}

/// Version-agnostic session event stream emitted to attached clients.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum NormalizedSessionEvent {
    SessionCreated {
        agent_id: String,
        upstream_session_id: String,
        cwd: String,
    },
    StateChanged {
        status: SessionStatus,
        detail: Option<String>,
    },
    UserMessage {
        text: String,
    },
    MessageChunk {
        text: String,
    },
    ThoughtChunk {
        text: String,
    },
    ToolCallUpdate {
        tool_call_id: String,
        title: Option<String>,
        kind: Option<ToolCallKindLite>,
        status: Option<ToolCallStatusLite>,
        detail: Option<String>,
        locations: Vec<String>,
    },
    PlanUpdate {
        entries: Vec<String>,
    },
    PermissionRequested {
        approval_id: String,
        tool_call_id: String,
        title: String,
        kind: ToolCallKindLite,
        locations: Vec<String>,
        options: Vec<PermissionOptionSummary>,
    },
    PermissionResolved {
        approval_id: String,
        decision: PermissionDecision,
    },
    TurnCompleted {
        stop_reason: String,
    },
    Notice {
        level: String,
        message: String,
    },
    AuthRequired {
        message: String,
    },
    AgentExited {
        exit_code: Option<i32>,
        stderr_tail: String,
    },
    ControllerChanged {
        new_controller: Option<String>,
        reason: String,
    },
    DetachedByTakeover {
        by_client: String,
    },
    BrokerDisconnected {
        message: String,
    },
    AvailableCommandsUpdated {
        commands: Vec<AvailableCommandSummary>,
    },
    CurrentModeUpdated {
        mode_id: String,
    },
    ConfigOptionsUpdated {
        options: Vec<SessionConfigOptionSummary>,
    },
    UsageUpdated {
        used_tokens: u64,
        context_size: u64,
        #[serde(default)]
        cost_amount: Option<String>,
        #[serde(default)]
        cost_currency: Option<String>,
        #[serde(default)]
        input_tokens: Option<u64>,
        #[serde(default)]
        output_tokens: Option<u64>,
        #[serde(default)]
        cached_input_tokens: Option<u64>,
        #[serde(default)]
        reasoning_tokens: Option<u64>,
        #[serde(default)]
        rate_limit_summary: Option<String>,
    },
    ToolCallDiff {
        tool_call_id: String,
        diffs: Vec<ToolCallDiffSummary>,
    },
    ToolCallOutputDelta {
        tool_call_id: String,
        text: String,
    },
    /// Live-only (`seq = 0`, never persisted to SQLite): rotated OAuth credentials from remote `tmpfs`
    /// synced back to the main computer so single-use refresh tokens stay valid locally.
    IdentityBundleRefreshed {
        agent_id: String,
        files: Vec<EphemeralAuthFile>,
    },
    /// Live-only (`seq = 0`): listening localhost ports detected inside the remote session's process tree.
    ListeningPortsChanged {
        ports: Vec<RemotePortInfo>,
    },
    /// Emitted when a pre-turn shadow-Git workspace checkpoint is captured.
    CheckpointCaptured {
        checkpoint: CheckpointSummary,
    },
}
