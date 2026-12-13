pub mod error;
pub mod events;
pub mod mux;
pub mod rpc;
pub mod sanitize;

pub use error::{ProtoError, WireError, WireErrorCode};
pub use events::{
    AttachmentInput, AvailableCommandSummary, NormalizedSessionEvent, PermissionDecision,
    PermissionMode, PermissionOptionKindLite, PermissionOptionSummary, PromptAck, SequencedEvent,
    SessionConfigChoice, SessionConfigOptionSummary, SessionStatus, SessionSummary,
    ToolCallDiffSummary, ToolCallKindLite, ToolCallStatusLite,
};
pub use mux::{
    ChannelKind, FrameType, MAX_ATTACHMENT_BYTES, MAX_FRAME_LEN, MAX_STREAM_CHUNK_BYTES,
    MUX_PROTOCOL_VERSION, MuxFrame, StreamOpenMeta, read_frame, write_frame,
};
pub use rpc::{
    AcpProtocolPreference, AgentCapabilitiesSummary, AgentInstallResult, AgentPreflightStatus,
    AttachMode, AttachmentRef, AttachmentRole, AuditAction, AuditEntry, AuthMode, AuthProbeResult,
    BrokerEndpointInfo, BrokerLlmApi, BrokerProviderRequest, CheckpointForkResult,
    CheckpointRestoreResult, CheckpointSummary, DaemonRequest, DaemonResponse, DaemonStatusInfo,
    EphemeralAuthFile, EphemeralEnvVar, HostEnvStatus, PruneReport, RemoteFileMatch,
    RemoteGitDiffSummary, RemoteGitFileDiff, RemoteGrepMatch, RemotePortInfo, RpcEnvelope,
    RpcReply, SshBackendKind, WorkspaceInfo, WorktreeEntry, WorktreeSpec,
};
pub use sanitize::sanitize_terminal_text;
