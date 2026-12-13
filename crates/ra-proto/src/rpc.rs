use crate::error::WireError;
use crate::events::{
    PermissionDecision, PermissionMode, PromptAck, SequencedEvent, SessionConfigOptionSummary,
    SessionSummary,
};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Preferred ACP protocol negotiation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AcpProtocolPreference {
    /// Negotiate ACP v2 when supported by the agent, otherwise fall back to ACP v1.
    #[default]
    Auto,
    /// Require ACP v1 only.
    V1,
    /// Require ACP v2 only.
    V2,
}

/// Requested client attach mode for multi-client single-writer locking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachMode {
    /// Attach as a read-only observer (receives streamed events without write access).
    #[default]
    ReadOnly,
    /// Claim controller lease if unowned; otherwise attach as read-only observer.
    Controller,
    /// Forcefully take over controller lease from any existing controller.
    Takeover,
}

/// Effective role assigned by the daemon on `SessionAttach`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentRole {
    Controller,
    Observer,
}

/// Credential authentication model selected for a session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMode {
    /// Model A: provider credentials live natively on the remote host.
    #[default]
    RemoteStorage,
    /// Model B: real API keys stay in the local OS keyring and requests tunnel over `BrokerHttp`.
    LocalBroker,
    /// Model C: main computer's existing CLI credentials projected into remote RAM (`tmpfs`, `0600`)
    /// with bidirectional refresh-token sync and zero-trace cleanup.
    LocalIdentity,
}

impl std::fmt::Display for AuthMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RemoteStorage => f.write_str("remote-storage"),
            Self::LocalBroker => f.write_str("local-broker"),
            Self::LocalIdentity => f.write_str("local-identity"),
        }
    }
}

/// SSH transport backend selection.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SshBackendKind {
    #[default]
    OpenSsh,
    Russh,
}

/// Specification for creating an isolated Git worktree for a session.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeSpec {
    pub name: Option<String>,
    pub branch: Option<String>,
    pub create_branch: bool,
}

/// Entry describing an active Git worktree on the remote host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeEntry {
    pub path: String,
    pub branch: Option<String>,
    pub head: String,
    pub locked: bool,
}

/// LLM API wire family supported by the Model B local credential broker.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BrokerLlmApi {
    OpenAi,
    Anthropic,
    Gemini,
}

impl BrokerLlmApi {
    #[must_use]
    pub const fn api_key_env(self) -> &'static str {
        match self {
            Self::OpenAi => "OPENAI_API_KEY",
            Self::Anthropic => "ANTHROPIC_API_KEY",
            Self::Gemini => "GEMINI_API_KEY",
        }
    }

    #[must_use]
    pub const fn base_url_env(self) -> &'static str {
        match self {
            Self::OpenAi => "OPENAI_BASE_URL",
            Self::Anthropic => "ANTHROPIC_BASE_URL",
            Self::Gemini => "GOOGLE_GEMINI_BASE_URL",
        }
    }

    #[must_use]
    pub const fn default_upstream_url(self) -> &'static str {
        match self {
            Self::OpenAi => "https://api.openai.com",
            Self::Anthropic => "https://api.anthropic.com",
            Self::Gemini => "https://generativelanguage.googleapis.com",
        }
    }
}

/// Provider configuration sent by `ra-cli` to register a Model B broker listener.
/// Never carries the real API key — only a per-session random ephemeral token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerProviderRequest {
    pub provider_id: String,
    pub api_type: BrokerLlmApi,
    pub ephemeral_token: String,
    pub upstream_base_url: Option<String>,
}

/// Bound remote loopback endpoint info returned by `remote-agentsd` for a broker provider.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BrokerEndpointInfo {
    pub provider_id: String,
    pub api_type: BrokerLlmApi,
    pub listen_url: String,
    pub env_var_name: String,
    pub base_url_env_var: String,
}

/// Reference to an attachment staged on the remote host for inclusion in a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentRef {
    pub remote_path: String,
    pub mime_type: String,
    pub filename: String,
}

/// Single credential file projected into remote kernel RAM (`tmpfs`, `0600`).
/// Secret bytes are redacted from `Debug` output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EphemeralAuthFile {
    /// Relative path inside the session's isolated ephemeral config directory (e.g. `auth.json`).
    pub relative_path: String,
    /// Raw credential file bytes (zeroized/unlinked on session stop).
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for EphemeralAuthFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralAuthFile")
            .field("relative_path", &self.relative_path)
            .field("bytes", &format!("[REDACTED {} bytes]", self.bytes.len()))
            .finish()
    }
}

/// Secret environment variable projected into an ephemeral remote agent process.
/// Secret value is redacted from `Debug` output.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EphemeralEnvVar {
    pub key: String,
    pub value: String,
}

impl std::fmt::Debug for EphemeralEnvVar {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("EphemeralEnvVar")
            .field("key", &self.key)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

/// Listening TCP port discovered inside a remote session's process tree.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemotePortInfo {
    pub port: u16,
    pub address: String,
    #[serde(default)]
    pub process_name: Option<String>,
    #[serde(default)]
    pub pid: Option<u32>,
}

/// Structured audit event category written to `audit.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AuditAction {
    SessionCreate,
    SessionResume,
    SessionStop,
    ClientAttach,
    Takeover,
    PermissionDecision,
    AuthStatus,
    AuthLogout,
    BrokerRegister,
    WorktreeCreate,
    WorktreeRemove,
    AttachmentStage,
    IdentityProject,
    CheckpointRestore,
    CheckpointFork,
    SessionPrune,
}

/// Append-only secret-free audit record persisted on the remote host (`0600`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuditEntry {
    pub timestamp_ms: i64,
    pub host_id: String,
    pub actor_uid: u32,
    pub client_id: String,
    pub action: AuditAction,
    pub session_id: Option<Uuid>,
    pub detail: String,
}

/// Control-plane requests sent from local `ra-cli` to remote `remote-agentsd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonRequest {
    Ping,
    Status,
    Shutdown,
    WorkspaceInspect {
        path: String,
    },
    AgentPreflight {
        agent_id: String,
        command: String,
        args: Vec<String>,
        env_allowlist: Vec<String>,
        protocol_preference: AcpProtocolPreference,
    },
    AgentInstall {
        agent_id: String,
        command: String,
        npm_package: Option<String>,
        binary_url: Option<String>,
        sha256: Option<String>,
    },
    AuthStatus {
        agent_id: String,
        command: String,
        args: Vec<String>,
        env_allowlist: Vec<String>,
    },
    AuthLogout {
        agent_id: String,
    },
    SessionCreate {
        agent_id: String,
        command: String,
        args: Vec<String>,
        cwd: String,
        additional_directories: Vec<String>,
        permission_mode: PermissionMode,
        extra_env: Vec<(String, String)>,
        protocol_preference: AcpProtocolPreference,
        #[serde(default)]
        requested_session_id: Option<Uuid>,
        #[serde(default)]
        auth_mode: AuthMode,
        #[serde(default)]
        native_codex: bool,
    },
    SessionResume {
        session_id: Uuid,
        command: String,
        args: Vec<String>,
        additional_directories: Vec<String>,
        permission_mode: PermissionMode,
        extra_env: Vec<(String, String)>,
        protocol_preference: AcpProtocolPreference,
        #[serde(default)]
        auth_mode: AuthMode,
        #[serde(default)]
        native_codex: bool,
    },
    SessionList {
        include_closed: bool,
    },
    SessionAttach {
        session_id: Uuid,
        after_seq: u64,
        #[serde(default)]
        mode: AttachMode,
    },
    SessionTakeover {
        session_id: Uuid,
    },
    SessionDetach {
        session_id: Uuid,
    },
    SessionSendPrompt {
        session_id: Uuid,
        text: String,
    },
    SessionSendPromptWithAttachments {
        session_id: Uuid,
        text: String,
        attachments: Vec<AttachmentRef>,
    },
    SessionCancel {
        session_id: Uuid,
    },
    SessionStop {
        session_id: Uuid,
    },
    SessionRespondPermission {
        session_id: Uuid,
        approval_id: String,
        decision: PermissionDecision,
    },
    WorktreeCreate {
        repo_path: String,
        spec: WorktreeSpec,
    },
    WorktreeRemove {
        worktree_path: String,
        force: bool,
    },
    WorktreeList {
        repo_path: String,
    },
    AttachmentCommit {
        session_id: Uuid,
        attachment_id: Uuid,
    },
    BrokerRegister {
        session_id: Uuid,
        providers: Vec<BrokerProviderRequest>,
    },
    WorkspaceFileSearch {
        session_id: Uuid,
        query: String,
        limit: usize,
    },
    WorkspaceGitDiff {
        session_id: Uuid,
        #[serde(default)]
        path: Option<String>,
    },
    AuditTail {
        #[serde(default)]
        session_id: Option<Uuid>,
        limit: usize,
    },
    SessionSetConfigOption {
        session_id: Uuid,
        config_id: String,
        value: String,
    },
    SessionSetMode {
        session_id: Uuid,
        mode_id: String,
    },
    /// Project main computer's local credentials into remote RAM (`tmpfs`, `0600`) for `session_id`.
    IdentityProject {
        session_id: Uuid,
        agent_id: String,
        files: Vec<EphemeralAuthFile>,
        env: Vec<EphemeralEnvVar>,
        #[serde(default)]
        allow_disk_fallback: bool,
    },
    /// Zeroize and remove ephemeral credentials projected for `session_id`.
    IdentityCleanup {
        session_id: Uuid,
    },
    /// Read a UTF-8/binary file inside a remote workspace (used by `--teleport` ACP `fs/read_text_file`).
    RemoteFsRead {
        workspace: String,
        path: String,
        #[serde(default)]
        offset: Option<u64>,
        #[serde(default)]
        limit: Option<u64>,
        #[serde(default)]
        additional_directories: Vec<String>,
        #[serde(default)]
        allow_outside: bool,
    },
    /// Atomically write a file inside a remote workspace (used by `--teleport` ACP `fs/write_text_file`).
    RemoteFsWrite {
        workspace: String,
        path: String,
        bytes: Vec<u8>,
        #[serde(default)]
        create_dirs: bool,
        #[serde(default)]
        additional_directories: Vec<String>,
    },
    /// List entries inside a remote workspace directory (used by `--teleport` MCP bridge).
    RemoteFsList {
        workspace: String,
        path: String,
        #[serde(default)]
        max_entries: usize,
    },
    /// Search files inside a remote workspace path without requiring a daemon session.
    RemoteFsSearch {
        workspace: String,
        query: String,
        limit: usize,
    },
    /// Spawn a remote PTY process inside `cwd` for `--teleport` ACP `terminal/create`.
    RemotePtySpawn {
        cwd: String,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
    },
    /// Poll buffered output and current exit status for a `--teleport` remote PTY.
    RemotePtyOutput {
        pty_id: Uuid,
    },
    /// Wait for a `--teleport` remote PTY to exit (optionally bounded by `timeout_ms`).
    RemotePtyWait {
        pty_id: Uuid,
        #[serde(default)]
        timeout_ms: Option<u64>,
    },
    /// Resize a `--teleport` remote PTY window.
    RemotePtyResize {
        pty_id: Uuid,
        cols: u16,
        rows: u16,
    },
    /// Terminate a `--teleport` remote PTY process group.
    RemotePtyKill {
        pty_id: Uuid,
    },
    /// Release and clean up a `--teleport` remote PTY handle.
    RemotePtyRelease {
        pty_id: Uuid,
    },
    /// Query currently listening localhost TCP ports owned by a session's process tree (or daemon user).
    SessionListPorts {
        #[serde(default)]
        session_id: Option<Uuid>,
    },
    /// List shadow-Git time-travel checkpoints captured for `session_id`.
    CheckpointList {
        session_id: Uuid,
    },
    /// Immediately undo the last turn by restoring the latest checkpoint for `session_id`.
    CheckpointUndo {
        session_id: Uuid,
    },
    /// Rewind the workspace for `session_id` to the exact snapshot captured before `turn_number`.
    CheckpointRewind {
        session_id: Uuid,
        turn_number: u32,
    },
    /// Preview unified diff between the current workspace and checkpoint `turn_number`.
    CheckpointDiff {
        session_id: Uuid,
        turn_number: u32,
    },
    /// Fork checkpoint `turn_number` into a fresh isolated remote Git worktree.
    CheckpointFork {
        session_id: Uuid,
        turn_number: u32,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        branch: Option<String>,
    },
    /// Prune closed/old sessions, excess SQLite event logs, and orphan shadow-Git snapshot stores.
    SessionPrune {
        #[serde(default)]
        max_age_days: Option<u32>,
        #[serde(default)]
        keep_latest: Option<usize>,
        #[serde(default)]
        max_events_per_session: Option<usize>,
        #[serde(default)]
        include_snapshots: bool,
    },
    /// Search file contents inside a remote workspace path without requiring a daemon session.
    RemoteFsGrep {
        workspace: String,
        #[serde(default)]
        path: Option<String>,
        pattern: String,
        #[serde(default)]
        glob: Option<String>,
        #[serde(default)]
        case_insensitive: bool,
        #[serde(default)]
        max_matches: usize,
        #[serde(default)]
        additional_directories: Vec<String>,
    },
    /// Spawn a workspace-confined remote PTY process inside `workspace` (+ `additional_directories`).
    RemotePtySpawnConfined {
        workspace: String,
        cwd: String,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
        #[serde(default)]
        additional_directories: Vec<String>,
    },
}

/// Metadata for a shadow-Git workspace checkpoint captured before an agent turn.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointSummary {
    pub turn_number: u32,
    pub commit_sha: String,
    pub timestamp_ms: i64,
    pub prompt_preview: String,
    pub files_changed: u32,
    pub added: u32,
    pub removed: u32,
    #[serde(default)]
    pub seq_anchor: u64,
}

/// Outcome of restoring a workspace to a prior checkpoint (`/undo` or `/rewind`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRestoreResult {
    pub turn_number: u32,
    pub commit_sha: String,
    pub restored_files: u32,
    pub removed_files: u32,
    pub summary: String,
}

/// Outcome of forking a session checkpoint into a fresh remote Git worktree (`/fork`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointForkResult {
    pub turn_number: u32,
    pub commit_sha: String,
    pub worktree_path: String,
    pub branch: String,
}

/// Summary returned by `DaemonRequest::SessionPrune`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PruneReport {
    pub sessions_deleted: usize,
    pub events_deleted: usize,
    pub snapshots_deleted: usize,
    pub reclaimed_bytes: u64,
}

/// Fuzzy file match returned by `WorkspaceFileSearch` inside a remote workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteFileMatch {
    pub path: String,
    pub score: i32,
    #[serde(default)]
    pub indices: Option<Vec<usize>>,
}

/// Content search match returned by `RemoteFsGrep` inside a remote workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGrepMatch {
    pub path: String,
    pub line: u32,
    pub text: String,
}

/// Per-file diff entry returned by `WorkspaceGitDiff`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGitFileDiff {
    pub path: String,
    pub status: String,
    pub added: u32,
    pub removed: u32,
    pub unified_diff: String,
}

/// Aggregated Git status and unified diffs for a remote session workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteGitDiffSummary {
    #[serde(default)]
    pub branch: Option<String>,
    pub changed_files: u32,
    pub added: u32,
    pub removed: u32,
    pub files: Vec<RemoteGitFileDiff>,
}

/// Enveloped request paired with a correlation ID on channel 0.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcEnvelope {
    pub request_id: u64,
    pub request: DaemonRequest,
}

/// Enveloped response paired with the originating correlation ID.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RpcReply {
    pub request_id: u64,
    pub response: Result<DaemonResponse, WireError>,
}

/// Control-plane responses from `remote-agentsd`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DaemonResponse {
    Pong {
        version: String,
    },
    Status(DaemonStatusInfo),
    ShutdownAck,
    Workspace(WorkspaceInfo),
    AgentPreflight(AgentPreflightStatus),
    AgentInstalled(AgentInstallResult),
    AuthStatus(AuthProbeResult),
    AuthLoggedOut {
        agent_id: String,
        cleared_paths: Vec<String>,
        message: String,
    },
    SessionCreated(SessionSummary),
    SessionList(Vec<SessionSummary>),
    SessionAttached {
        session: SessionSummary,
        events: Vec<SequencedEvent>,
        assigned_role: AttachmentRole,
        controller_client_id: Option<String>,
    },
    PromptAccepted(PromptAck),
    WorktreeReady {
        worktree_path: String,
        branch: String,
        head_commit: String,
    },
    WorktreeList(Vec<WorktreeEntry>),
    AttachmentStaged {
        remote_path: String,
        sha256: String,
        size_bytes: u64,
    },
    BrokerReady {
        session_id: Uuid,
        endpoints: Vec<BrokerEndpointInfo>,
    },
    WorkspaceFileSearchResult {
        matches: Vec<RemoteFileMatch>,
    },
    WorkspaceGitDiffResult(RemoteGitDiffSummary),
    AuditTailResult(Vec<AuditEntry>),
    SessionConfigOptions {
        options: Vec<SessionConfigOptionSummary>,
    },
    Ack,
    IdentityProjected {
        runtime_dir: String,
        backed_by_tmpfs: bool,
    },
    RemoteFsContent {
        bytes: Vec<u8>,
        truncated: bool,
    },
    RemoteFsEntries {
        entries: Vec<String>,
    },
    RemotePtySpawned {
        pty_id: Uuid,
    },
    RemotePtyOutputResult {
        output: String,
        truncated: bool,
        exit_code: Option<i32>,
        signal: Option<String>,
    },
    RemotePtyExit {
        exit_code: Option<i32>,
        signal: Option<String>,
    },
    ListeningPorts(Vec<RemotePortInfo>),
    CheckpointList(Vec<CheckpointSummary>),
    CheckpointRestored(CheckpointRestoreResult),
    CheckpointForked(CheckpointForkResult),
    PruneReport(PruneReport),
    RemoteFsGrepResult {
        matches: Vec<RemoteGrepMatch>,
        truncated: bool,
    },
}

/// Host and daemon health metadata returned on hello or status RPC.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusInfo {
    pub daemon_version: String,
    pub host_id: String,
    pub hostname: String,
    pub uid: u32,
    pub pid: u32,
    pub socket_path: String,
    pub active_sessions: usize,
    pub env_status: HostEnvStatus,
    #[serde(default)]
    pub binary_sha256: Option<String>,
}

/// Linux user-session persistence and runtime diagnostics.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostEnvStatus {
    pub linger_enabled: Option<bool>,
    pub kill_user_processes: Option<bool>,
    pub node_version: Option<String>,
    pub shell: String,
}

/// Remote directory, project config, and Git repository inspection result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceInfo {
    pub requested_path: String,
    pub canonical_path: String,
    pub exists: bool,
    pub is_dir: bool,
    pub readable: bool,
    pub writable: bool,
    pub git_root: Option<String>,
    pub git_branch: Option<String>,
    pub git_dirty: Option<bool>,
    pub git_ahead: Option<u32>,
    pub git_behind: Option<u32>,
    pub git_changed_files: Option<u32>,
    pub preferred_agent: Option<String>,
    pub additional_directories: Vec<String>,
    pub allow_read_outside_workspace: bool,
}

/// Capability and availability summary for an ACP agent on the remote host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentPreflightStatus {
    pub agent_id: String,
    pub command_found: bool,
    pub resolved_command: Option<String>,
    pub capabilities: Option<AgentCapabilitiesSummary>,
    pub auth_hint: Option<String>,
    pub error: Option<String>,
}

/// Outcome of `remote-agents agent install` on the remote host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentInstallResult {
    pub agent_id: String,
    pub installed: bool,
    pub method: String,
    pub resolved_command: Option<String>,
    pub message: String,
}

/// Redacted Model A provider authentication status on the remote host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AuthProbeResult {
    pub agent_id: String,
    pub authenticated: bool,
    pub summary: String,
    pub methods: Vec<String>,
    pub login_hint: String,
    pub login_command: Option<Vec<String>>,
    pub needs_tty: bool,
    /// True when the agent can operate without prior sign-in (e.g. OpenCode free/local models).
    #[serde(default)]
    pub login_optional: bool,
}

/// Normalized ACP capabilities probed from `initialize`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentCapabilitiesSummary {
    pub protocol_version: u16,
    pub agent_name: Option<String>,
    pub agent_version: Option<String>,
    pub load_session: bool,
    pub resume_session: bool,
    pub image_prompt: bool,
    pub embedded_context: bool,
    #[serde(default)]
    pub llm_providers: bool,
    pub auth_methods: Vec<String>,
}
