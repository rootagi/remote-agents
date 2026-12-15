use clap::{Args, Parser, Subcommand, ValueEnum};
use ra_proto::{AcpProtocolPreference, AuthMode, PermissionMode, SshBackendKind};
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum PermissionArg {
    Ask,
    AcceptEdits,
    Plan,
    Bypass,
}

impl From<PermissionArg> for PermissionMode {
    fn from(value: PermissionArg) -> Self {
        match value {
            PermissionArg::Ask => Self::Ask,
            PermissionArg::AcceptEdits => Self::AcceptEdits,
            PermissionArg::Plan => Self::Plan,
            PermissionArg::Bypass => Self::Bypass,
        }
    }
}

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum ProtocolArg {
    Auto,
    V1,
    V2,
}

impl From<ProtocolArg> for AcpProtocolPreference {
    fn from(value: ProtocolArg) -> Self {
        match value {
            ProtocolArg::Auto => Self::Auto,
            ProtocolArg::V1 => Self::V1,
            ProtocolArg::V2 => Self::V2,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum AuthModeArg {
    RemoteStorage,
    LocalBroker,
    LocalIdentity,
}

impl From<AuthModeArg> for AuthMode {
    fn from(value: AuthModeArg) -> Self {
        match value {
            AuthModeArg::RemoteStorage => Self::RemoteStorage,
            AuthModeArg::LocalBroker => Self::LocalBroker,
            AuthModeArg::LocalIdentity => Self::LocalIdentity,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum SshBackendArg {
    #[value(name = "openssh")]
    OpenSsh,
    #[value(name = "russh")]
    Russh,
}

impl From<SshBackendArg> for SshBackendKind {
    fn from(value: SshBackendArg) -> Self {
        match value {
            SshBackendArg::OpenSsh => Self::OpenSsh,
            SshBackendArg::Russh => Self::Russh,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "remote-agents", version = env!("CARGO_PKG_VERSION"))]
#[command(about = "Universal SSH-based remote AI coding agent manager")]
pub struct Cli {
    /// Emit machine-readable JSON output
    #[arg(long, global = true)]
    pub json: bool,

    /// Override configuration file path
    #[arg(long, global = true)]
    pub config: Option<PathBuf>,

    /// Fail instead of prompting during OpenSSH auth or host-key verification
    #[arg(long, global = true)]
    pub batch: bool,

    /// Enable verbose diagnostic logging
    #[arg(short, long, global = true)]
    pub verbose: bool,

    /// Launch interactive split-pane ratatui terminal UI
    #[arg(long, global = true, conflicts_with = "no_tui")]
    pub tui: bool,

    /// Force plain streaming CLI mode instead of TUI
    #[arg(long = "no-tui", global = true)]
    pub no_tui: bool,

    /// Render `--tui` in inline scrollback mode instead of fullscreen owned-screen mode
    #[arg(long, global = true)]
    pub inline: bool,

    /// Select SSH transport backend (`openssh` or `russh`)
    #[arg(long, global = true, value_enum)]
    pub ssh_backend: Option<SshBackendArg>,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Initialize local config or bootstrap remote-agentsd onto a host
    Install {
        /// Optional SSH host alias or user@host to bootstrap immediately
        host: Option<String>,
    },
    /// Diagnose local OpenSSH and optional remote host/agent readiness
    Doctor {
        /// Optional SSH host to inspect
        #[arg(long)]
        host: Option<String>,
    },
    /// List supported AI agents (and optionally check remote host installation status)
    Agents {
        /// Optional SSH host to inspect remote availability
        #[arg(long)]
        host: Option<String>,
    },
    /// Select active AI agent or manage remote agent installation (`agent install <name>`)
    Agent(AgentArgs),
    /// List concrete SSH hosts discovered from ~/.ssh/config and config.toml
    Hosts,
    /// Manage saved host entries in config.toml
    Host {
        #[command(subcommand)]
        action: HostAction,
    },
    /// Resolve, connect, and verify/bootstrap remote-agentsd on a host
    Connect { host: String },
    /// Select and validate a workspace path on the active (or specified) host
    Workspace {
        path: String,
        #[arg(long)]
        host: Option<String>,
    },
    /// Start an agent session using resolved (agent, host, workspace) context
    Start(StartArgs),
    /// One-command workflow: resolve agent, host, and workspace, bootstrap, and attach
    Run(RunArgs),
    /// Show active context and remote daemon/session status
    Status {
        #[arg(long)]
        host: Option<String>,
    },
    /// List or prune persistent sessions on a remote host (or local `--teleport`/`mesh` transcripts with `--local`)
    Sessions {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        all: bool,
        /// List or prune locally saved `--teleport` and `mesh` transcripts on this machine
        #[arg(long)]
        local: bool,
        #[command(subcommand)]
        action: Option<SessionsAction>,
    },
    /// Attach or resume an existing session by ID
    Attach {
        session_id: String,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        /// Evict any existing controller client and claim write control
        #[arg(long)]
        takeover: bool,
        /// Attach strictly as read-only observer even if unowned
        #[arg(long, conflicts_with = "takeover")]
        readonly: bool,
        #[arg(long, value_enum)]
        auth_mode: Option<AuthModeArg>,
        #[arg(long = "attach-file")]
        attach_files: Vec<PathBuf>,
    },
    /// Alias for `attach`
    Resume {
        session_id: String,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        prompt: Option<String>,
        /// Evict any existing controller client and claim write control
        #[arg(long)]
        takeover: bool,
        /// Attach strictly as read-only observer even if unowned
        #[arg(long, conflicts_with = "takeover")]
        readonly: bool,
        #[arg(long, value_enum)]
        auth_mode: Option<AuthModeArg>,
        #[arg(long = "attach-file")]
        attach_files: Vec<PathBuf>,
    },
    /// Session management commands
    Session {
        #[command(subcommand)]
        action: SessionAction,
    },
    /// Clear active local host context (does not stop remote running agents)
    Disconnect,
    /// Check or manage remote agent authentication status (Model A)
    Auth {
        #[command(subcommand)]
        action: AuthAction,
    },
    /// Manage local OS keyring credentials for Model B local broker (`--auth-mode=local-broker`)
    Secret {
        #[command(subcommand)]
        action: SecretAction,
    },
    /// Create, list, or remove isolated Git worktrees on a remote host
    Worktree {
        #[command(subcommand)]
        action: WorktreeAction,
    },
    /// Forward a remote localhost port to 127.0.0.1 over Mux v3 (works with AllowTcpForwarding=no)
    Forward {
        /// Remote port listening on 127.0.0.1 on the SSH host
        remote_port: u16,
        /// Optional local port to bind (defaults to matching remote_port, or ephemeral if busy)
        #[arg(long)]
        local_port: Option<u16>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        session: Option<String>,
    },
    /// Manage the remote daemon lifecycle
    Daemon {
        #[command(subcommand)]
        action: DaemonAction,
    },
    /// Expose a remote SSH agent as a local stdio ACP v1 server (for Zed, JetBrains, Neovim)
    Acp {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
        #[arg(long, value_enum)]
        permission: Option<PermissionArg>,
        #[arg(long, value_enum)]
        protocol: Option<ProtocolArg>,
        #[arg(long, value_enum)]
        auth_mode: Option<AuthModeArg>,
        #[arg(long)]
        native_codex: bool,
    },
    /// Run a headless non-interactive remote agent turn for CI/scripts (supports `--verify`, `--json`, `--auto-undo-on-fail`)
    Exec(ExecArgs),
    /// Launch a Multi-Host Mesh session spanning localhost and multiple SSH hosts (`--mount <alias>:<host>:<path>`)
    Mesh(MeshArgs),
    /// Run multiple agents concurrently in isolated remote Git worktrees with `--verify` scoreboard and winner merge
    Race(RaceArgs),
    /// Start the Pocket Mission Control mobile web UI & push webhook gateway (ntfy / Telegram)
    Gateway(GatewayArgs),
    /// Internal stdio MCP server bridging `--teleport` local agents to remote-agentsd over Mux v3
    #[command(hide = true)]
    InternalMcpBridge {
        /// Local IPC endpoint served by the parent `--teleport` process (reuses parent Mux v3 connection).
        #[arg(long)]
        ipc: Option<String>,
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
    },
    /// Internal stdio MCP server (`ra-mesh`) bridging Multi-Host Mesh agents across local + SSH mounts
    #[command(hide = true)]
    InternalMeshMcpBridge {
        #[arg(long = "mount", required = true)]
        mounts: Vec<String>,
    },
}

#[derive(Debug, Args)]
#[command(args_conflicts_with_subcommands = true)]
pub struct AgentArgs {
    /// Agent name to select as active default
    pub name: Option<String>,

    /// List built-in agents
    #[arg(long)]
    pub list: bool,

    #[command(subcommand)]
    pub action: Option<AgentSubcommand>,
}

#[derive(Debug, Subcommand)]
pub enum AgentSubcommand {
    /// Install or verify an ACP agent runtime on a remote host
    Install {
        name: String,
        #[arg(long)]
        host: Option<String>,
        /// Override npm package spec
        #[arg(long)]
        npm: Option<String>,
        /// HTTPS URL of a standalone binary to install with optional SHA-256 verification
        #[arg(long)]
        url: Option<String>,
        /// Expected hex SHA-256 checksum for `--url`
        #[arg(long)]
        sha256: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum HostAction {
    Add {
        alias: String,
        destination: String,
        #[arg(long)]
        port: Option<u16>,
        #[arg(long)]
        identity: Option<String>,
        #[arg(long)]
        workspace: Option<String>,
    },
    Remove {
        alias: String,
    },
}

#[derive(Debug, Args)]
pub struct StartArgs {
    #[arg(long)]
    pub agent: Option<String>,
    #[arg(long)]
    pub host: Option<String>,
    #[arg(long)]
    pub workspace: Option<String>,
    #[arg(long = "add-dir")]
    pub additional_dirs: Vec<String>,
    #[arg(long, value_enum)]
    pub permission: Option<PermissionArg>,
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolArg>,
    #[arg(long, value_enum)]
    pub auth_mode: Option<AuthModeArg>,
    /// Create and enter an isolated Git worktree (`~/.local/share/remote-agents/worktrees/.../<name>`)
    #[arg(long)]
    pub worktree: Option<String>,
    /// Branch name to use or create with `--worktree`
    #[arg(long)]
    pub branch: Option<String>,
    /// Local files or images to stream securely (`<= 10 MiB`) into the remote session
    #[arg(long = "attach-file")]
    pub attach_files: Vec<PathBuf>,
    /// Use native Rust `codex app-server --stdio` adapter (requires `native-codex` feature)
    #[arg(long)]
    pub native_codex: bool,
    /// Auto-confirm interactive remote agent install / local-identity trust prompts
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Run the agent locally on this machine while executing file & terminal tools on the SSH host (zero remote login / zero remote agent install)
    #[arg(long)]
    pub teleport: bool,
    /// Disable automatic local transcript persistence for `--teleport` sessions
    #[arg(long)]
    pub no_save_history: bool,
    /// Override directory for saved `--teleport` transcripts (default: ~/.local/state/remote-agents/teleport-sessions)
    #[arg(long)]
    pub save_history_dir: Option<PathBuf>,
    /// Run a single non-interactive prompt and exit once the turn finishes
    #[arg(short, long)]
    pub prompt: Option<String>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    pub agent: String,
    pub host: String,
    pub workspace: Option<String>,
    #[arg(long = "add-dir")]
    pub additional_dirs: Vec<String>,
    #[arg(long, value_enum)]
    pub permission: Option<PermissionArg>,
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolArg>,
    #[arg(long, value_enum)]
    pub auth_mode: Option<AuthModeArg>,
    /// Create and enter an isolated Git worktree (`~/.local/share/remote-agents/worktrees/.../<name>`)
    #[arg(long)]
    pub worktree: Option<String>,
    /// Branch name to use or create with `--worktree`
    #[arg(long)]
    pub branch: Option<String>,
    /// Local files or images to stream securely (`<= 10 MiB`) into the remote session
    #[arg(long = "attach-file")]
    pub attach_files: Vec<PathBuf>,
    /// Use native Rust `codex app-server --stdio` adapter (requires `native-codex` feature)
    #[arg(long)]
    pub native_codex: bool,
    /// Auto-confirm interactive remote agent install / local-identity trust prompts
    #[arg(short = 'y', long)]
    pub yes: bool,
    /// Run the agent locally on this machine while executing file & terminal tools on the SSH host (zero remote login / zero remote agent install)
    #[arg(long)]
    pub teleport: bool,
    /// Disable automatic local transcript persistence for `--teleport` sessions
    #[arg(long)]
    pub no_save_history: bool,
    /// Override directory for saved `--teleport` transcripts (default: ~/.local/state/remote-agents/teleport-sessions)
    #[arg(long)]
    pub save_history_dir: Option<PathBuf>,
    /// Run a single non-interactive prompt and exit once the turn finishes
    #[arg(short, long)]
    pub prompt: Option<String>,
}

#[derive(Debug, Args)]
pub struct ExecArgs {
    pub agent: String,
    pub host: String,
    pub workspace: Option<String>,
    /// Prompt text (pass `-` or omit when piping prompt via stdin)
    #[arg(short, long)]
    pub prompt: Option<String>,
    /// Shell command executed remotely after the turn finishes (exits 2 if non-zero)
    #[arg(long)]
    pub verify: Option<String>,
    /// Maximum execution duration in seconds before cancelling and exiting 124
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Automatically restore the pre-turn shadow-Git checkpoint if `--verify` fails
    #[arg(long)]
    pub auto_undo_on_fail: bool,
    /// Keep the remote session alive after `exec` exits (default stops it cleanly)
    #[arg(long)]
    pub keep_session: bool,
    /// Create and enter an isolated remote Git worktree before running
    #[arg(long)]
    pub worktree: Option<String>,
    /// Branch name to use or create with `--worktree`
    #[arg(long)]
    pub branch: Option<String>,
    #[arg(long = "add-dir")]
    pub additional_dirs: Vec<String>,
    #[arg(long, value_enum)]
    pub permission: Option<PermissionArg>,
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolArg>,
    #[arg(long, value_enum)]
    pub auth_mode: Option<AuthModeArg>,
    #[arg(long = "attach-file")]
    pub attach_files: Vec<PathBuf>,
    #[arg(long)]
    pub native_codex: bool,
}

#[derive(Debug, Args)]
pub struct MeshArgs {
    /// Local agent to drive the Multi-Host Mesh session (e.g. `claude`, `codex`, `opencode`)
    pub agent: String,
    /// Mount specification (`local:.` or `<alias>:<host>:<path>`), repeatable
    #[arg(long = "mount", required = true)]
    pub mounts: Vec<String>,
    #[arg(long, value_enum)]
    pub permission: Option<PermissionArg>,
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolArg>,
    /// Disable automatic local transcript persistence for `mesh` sessions
    #[arg(long)]
    pub no_save_history: bool,
    /// Override directory for saved `mesh` transcripts (default: ~/.local/state/remote-agents/teleport-sessions)
    #[arg(long)]
    pub save_history_dir: Option<PathBuf>,
    /// Run a single non-interactive prompt across the mesh and exit
    #[arg(short, long)]
    pub prompt: Option<String>,
}

#[derive(Debug, Args)]
pub struct RaceArgs {
    /// Remote SSH host alias where isolated worktrees will run
    pub host: String,
    /// Remote Git repository path (defaults to host's default_workspace)
    pub workspace: Option<String>,
    /// Comma-separated list of competing agents (e.g. `claude,codex,opencode`)
    #[arg(long, value_delimiter = ',', required = true)]
    pub agents: Vec<String>,
    /// Prompt sent simultaneously to every contestant
    #[arg(short, long)]
    pub prompt: String,
    /// Shell command executed in each contestant's worktree after its turn finishes
    #[arg(long)]
    pub verify: Option<String>,
    /// Optional automatic self-repair turns when `--verify` fails
    #[arg(long, default_value_t = 0)]
    pub repair_turns: u8,
    /// Optional per-contestant timeout in seconds
    #[arg(long)]
    pub timeout: Option<u64>,
    /// Apply a specific contestant's diff into the main workspace without prompting
    #[arg(long)]
    pub pick: Option<String>,
    /// Automatically apply the #1 ranked passing contestant's diff into the main workspace
    #[arg(long)]
    pub auto_apply_winner: bool,
    /// Keep temporary race worktrees on disk after the race finishes
    #[arg(long)]
    pub keep_worktrees: bool,
    #[arg(long, value_enum)]
    pub permission: Option<PermissionArg>,
    #[arg(long, value_enum)]
    pub protocol: Option<ProtocolArg>,
    #[arg(long, value_enum)]
    pub auth_mode: Option<AuthModeArg>,
}

#[derive(Debug, Args)]
pub struct GatewayArgs {
    /// Remote SSH host alias to bridge
    #[arg(long)]
    pub host: Option<String>,
    /// Local or Tailscale IP:PORT bind address (defaults to loopback 127.0.0.1:8787)
    #[arg(long, default_value = "127.0.0.1:8787")]
    pub bind: String,
    /// Explicit Bearer token (auto-generates a 256-bit random hex token if omitted)
    #[arg(long)]
    pub token: Option<String>,
    /// Optional remote session UUID to attach immediately on startup
    #[arg(long)]
    pub session: Option<String>,
    /// Optional ntfy.sh (or self-hosted webhook) URL for push approvals & turn notifications
    #[arg(long)]
    pub ntfy_url: Option<String>,
    /// Optional Telegram Bot API token for push notifications
    #[arg(long)]
    pub telegram_bot_token: Option<String>,
    /// Optional Telegram chat ID paired with `--telegram-bot-token`
    #[arg(long)]
    pub telegram_chat_id: Option<String>,
}

#[derive(Debug, Subcommand)]
pub enum SessionsAction {
    /// Prune closed/old sessions, excess SQLite events, and orphan shadow-Git snapshot stores
    Prune {
        #[arg(long)]
        host: Option<String>,
        /// Prune locally saved `--teleport` and `mesh` transcripts on this machine
        #[arg(long)]
        local: bool,
        /// Delete inactive sessions older than N days
        #[arg(long)]
        older_than_days: Option<u32>,
        /// Keep at most N newest inactive sessions
        #[arg(long)]
        keep: Option<usize>,
        /// Trim event logs to the newest N events per session
        #[arg(long)]
        max_events: Option<usize>,
        /// Keep shadow-Git snapshot directories on disk
        #[arg(long)]
        skip_snapshots: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum SessionAction {
    Stop {
        session_id: String,
        #[arg(long)]
        host: Option<String>,
    },
    Takeover {
        session_id: String,
        #[arg(long)]
        host: Option<String>,
    },
    /// List shadow-Git time-travel checkpoints captured for a session
    Checkpoints {
        session_id: String,
        #[arg(long)]
        host: Option<String>,
    },
    /// Immediately undo the last turn by restoring the latest checkpoint
    Undo {
        session_id: String,
        #[arg(long)]
        host: Option<String>,
    },
    /// Rewind the remote workspace to a specific turn checkpoint
    Rewind {
        session_id: String,
        turn: u32,
        #[arg(long)]
        host: Option<String>,
    },
    /// Fork a prior turn checkpoint into a fresh remote Git worktree
    Fork {
        session_id: String,
        turn: u32,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    /// Export a locally saved `--teleport` or `mesh` session transcript to Markdown
    Export {
        /// Full or prefix UUID of the saved local session
        session_id: String,
        /// Output path (`-` for stdout; defaults to `./remote-agents-<host>-<short-id>.md`)
        #[arg(short, long)]
        output: Option<PathBuf>,
    },
    /// Prune inactive sessions, excess SQLite events, and orphan snapshots
    Prune {
        #[arg(long)]
        host: Option<String>,
        /// Prune locally saved `--teleport` and `mesh` transcripts on this machine
        #[arg(long)]
        local: bool,
        #[arg(long)]
        older_than_days: Option<u32>,
        #[arg(long)]
        keep: Option<usize>,
        #[arg(long)]
        max_events: Option<usize>,
        #[arg(long)]
        skip_snapshots: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum AuthAction {
    Status {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
    Login {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        host: Option<String>,
        /// Optional positional agent name (e.g. `remote-agents auth login codex myhost`)
        #[arg(value_name = "AGENT")]
        agent_pos: Option<String>,
        /// Optional positional SSH host alias
        #[arg(value_name = "HOST")]
        host_pos: Option<String>,
    },
    Logout {
        #[arg(long)]
        agent: Option<String>,
        #[arg(long)]
        host: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum SecretAction {
    /// Store an API key securely in the local OS keyring (prompts without echoing)
    Set { provider: String },
    /// Check which providers have credentials stored in the local OS keyring
    Status { provider: Option<String> },
    /// Remove a stored API key from the local OS keyring
    Delete { provider: String },
}

#[derive(Debug, Subcommand)]
pub enum WorktreeAction {
    /// Create an isolated Git worktree on the remote host
    Create {
        repo_path: String,
        #[arg(long)]
        name: Option<String>,
        #[arg(long)]
        branch: Option<String>,
        #[arg(long)]
        create_branch: bool,
        #[arg(long)]
        host: Option<String>,
    },
    /// List Git worktrees for a remote repository
    List {
        repo_path: String,
        #[arg(long)]
        host: Option<String>,
    },
    /// Remove an isolated remote Git worktree
    Remove {
        worktree_path: String,
        #[arg(long)]
        force: bool,
        #[arg(long)]
        host: Option<String>,
    },
}

#[derive(Debug, Subcommand)]
pub enum DaemonAction {
    Status {
        #[arg(long)]
        host: Option<String>,
    },
    Restart {
        #[arg(long)]
        host: Option<String>,
        /// Restart even if active sessions are running
        #[arg(long)]
        force: bool,
    },
    Stop {
        #[arg(long)]
        host: Option<String>,
    },
}
