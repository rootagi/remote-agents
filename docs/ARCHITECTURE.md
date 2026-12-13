# System Architecture

`remote-agents 2.0` separates local user interaction, credentials, and multi-host orchestration from remote execution over a single multiplexed OpenSSH stdio transport (`Mux v3`).

---

## Crate Responsibilities

The Cargo workspace contains **7 crates**:

| Crate | Role |
| :--- | :--- |
| `ra-proto` | `Mux v3` binary frame codec (`StreamOpenMeta`: `AttachmentUpload`, `BrokerHttp`, `TcpTunnel`, `RemotePty`), typed `DaemonRequest`/`DaemonResponse`/`SequencedEvent`/`NormalizedSessionEvent`, checkpoint/port/identity/mesh/FS/PTY payloads, config options, telemetry, and secret redaction. |
| `ra-config` | Global `config.toml`, project `.remote-agents.toml`, sticky `context.toml`, XDG `AppPaths`, built-in + ACP CDN agent registry, cross-platform local credential discovery (`local_identity`), and optional `OsKeyringVault` (behind the `local-keyring` feature so `ra-daemon` stays 100% static `musl`). |
| `ra-ssh` | `~/.ssh/config` + `ssh -G` target discovery, hardened OpenSSH subprocess transport, interactive PTY with scoped `-L` forwarding, SHA-256 + `flate2` gzip daemon auto-upgrade, and `stdio-bridge` launch. |
| `ra-acp` | ACP v1/v2 process driver (`Client`) with bidirectional client callbacks (`fs/read_text_file`, `fs/write_text_file`, `terminal/*`), MCP stdio server injection, `codex app-server` native driver (`codex_native`), permission handling, and event/usage/config normalization. |
| `ra-daemon` | Single-user remote daemon (`remote-agentsd`, portable static `musl` binary): Unix domain socket (`SO_PEERCRED` + `0600`), SQLite session & checkpoint persistence, shadow-Git `WorkspaceSnapshotter`, RAM-only `EphemeralAuthManager` + OAuth refresh watcher, `/proc/net/tcp{,6}` `port_watch`, loopback `TcpTunnel`, remote FS/PTY handlers, single-writer control lock, worktree CRUD, Model B reverse proxy (`broker.rs`), and `audit.jsonl`. |
| `ra-tui` | Fullscreen `ratatui` terminal client (`RemoteSessionWidget`, owned-screen `TranscriptView`, semantic `SessionOutline`, collapsible `TocRailState` & fuzzy `OutlineModalState`, granular `/copy` & `/export`, `CopyMode`/`SelectMode`/incremental search, `ListSelectionView` pickers for `/model`, `/reasoning`, `/mode`, `/rewind`, and `/ports`, `Ctrl+V` clipboard PNG screenshot staging, unfocused terminal notifications, and non-blocking clipboard/OSC 52 copy-on-select). |
| `ra-cli` | CLI command parser (`clap`), session & OAuth orchestrator, Model B `LocalHttpBroker` (`broker.rs`), `--teleport` local runner + `internal-mcp-bridge`, `mesh` router + `internal-mesh-mcp-bridge`, `race` arena, `acp` IDE bridge, `exec` headless CI runner, `forward` port bridge, `gateway` Pocket Mission Control server, and `doctor` diagnostics. |

---

## Execution Architectures

`remote-agents 2.0` supports two primary execution topologies over the same `Mux v3` transport:

### 1. Persistent Remote Execution (`run`, `attach`, `exec`, `acp`, `race`, `gateway`)

The agent process lives inside `remote-agentsd` on the SSH host, so long-running turns survive laptop sleep, Wi-Fi drops, and client disconnects.

```text
+------------------------------------------+          SSH stdio (Mux v3)          +--------------------------------------------------+
| Local Machine                            | =====================================> | Remote SSH Host                                  |
|                                          |   remote-agentsd stdio-bridge          |                                                  |
|  remote-agents CLI / ra-tui / IDE / Web  |                                        |  remote-agentsd (persistent user daemon)         |
|   |- TranscriptView / Composer / Pickers | <===================================== |   |- Unix socket + SO_PEERCRED (0600)            |
|   |- LocalIdentity sync (RAM tmpfs auth) |   Ch 0: Control RPC / Events           |   |- SQLite SessionStore + Checkpoint Snapshots  |
|   |- LocalHttpBroker (Model B keyring)   |   Ch odd: ClientData (<= 10 MiB) /     |   |- EphemeralAuthManager (tmpfs + SHA-256 sync) |
|   `- Local TCP listeners (TcpTunnel)     |           TcpTunnel / RemotePty        |   |- port_watch (/proc/net/tcp{,6})              |
|                                          |   Ch even: DaemonBroker (Model B)      |   |- Controller Lock (single-writer)             |
+------------------------------------------+                                        |   `- ACP v1/v2 or codex app-server child         |
                                                                                    +--------------------------------------------------+
```

### 2. Teleported Agent Mode (`--teleport`) & Multi-Host Mesh (`mesh`)

The agent binary runs **locally** on your main computer (using your local install, local login, and local internet connection), while file I/O, search, git diff, and shell commands execute natively on one or more remote SSH hosts over `Mux v3`:

```text
+------------------------------------------+          SSH stdio (Mux v3)          +------------------------------------------+
| Local Machine                            | =====================================> | Remote SSH Host(s)                       |
|                                          |   remote-agentsd stdio-bridge          |                                          |
|  Local Agent CLI (claude / codex / ...)  |                                        |  remote-agentsd (static musl, ~4MB gz)  |
|   |- ACP v1 fs/* & terminal/* callbacks  | <===================================== |   |- RemoteFsRead / Write / List / Search|
|   `- Built-in stdio MCP bridge:          |   RemoteFs RPCs + RemotePty streams    |   `- RemotePtySpawn / Resize / Kill      |
|       * internal-mcp-bridge (--teleport) |                                        |      (Zero remote Node.js / agent / auth)|
|       * internal-mesh-mcp-bridge (mesh)  |                                        +------------------------------------------+
+------------------------------------------+
```

---

## Wire Protocol (`Mux v3`)

All communication between `remote-agents` and `remote-agentsd stdio-bridge` travels over OpenSSH standard input/output using length-delimited `Mux v3` frames (`ra-proto`):

- **9-byte header**: `[u32 payload_len_be][u32 channel_id_be][u8 frame_type]`.
- **Channel `0` (`Control`)**: `postcard`-serialized `DaemonRequest`, `DaemonResponse`, and `SequencedEvent` (`NormalizedSessionEvent`) frames (session lifecycle, attach/replay, prompts, config/mode updates, permission approvals, checkpoints, git diff, remote `@file` search, remote FS RPCs, and live-only `seq=0` notifications such as `IdentityBundleRefreshed` and `ListeningPortsChanged`).
- **Odd channels (`ClientData`)**: Client-initiated streams tagged with `StreamOpenMeta`:
  - `AttachmentUpload` — staged `--attach` files and `Ctrl+V` clipboard PNGs (bounded to **10 MiB** per stream).
  - `TcpTunnel` — bidirectional TCP byte streams forwarding local `127.0.0.1:<local_port>` connections to remote `127.0.0.1:<remote_port>` (works even when `AllowTcpForwarding no` is enforced in `sshd_config`).
  - `RemotePty` — full-duplex PTY byte streams for `--teleport` and `mesh` remote shell execution.
- **Even channels (`DaemonBroker`)**: Daemon-initiated reverse streams (`StreamOpenMeta::BrokerHttp`) proxying HTTPS API requests from remote Model B agent processes back to the local `LocalHttpBroker`.

Because `Mux v3` multiplexes control, attachments, PTYs, port tunnels, and broker traffic over standard SSH `stdin`/`stdout`, active sessions require **zero SSH `-L`/`-R` port forwards**.

---

## Core Subsystems

### 1. Remote Daemon Auto-Upgrade & Static `musl` Distribution

`ra-ssh::DaemonBootstrapper` keeps the remote daemon automatically matched to the client:

1. **Discovery**: Checks `REMOTE_AGENTS_DAEMON_BIN`, release bundle `share/remote-agents/remote-agentsd-linux-{x86_64,aarch64}`, `target/dist/`, `target/{arch}-unknown-linux-musl/{release,debug}/`, and sibling `target/{release,debug}/` paths.
2. **Remote Probe**: Queries `uname -sm`, existing `~/.local/share/remote-agents/bin/remote-agentsd` SHA-256, `gzip` availability (`GZIP`/`NOGZIP`), and live daemon state via `status --json` + `/proc/<pid>/exe`.
3. **Compressed Atomic Upload**: Compresses the static `musl` binary (~12–13 MB ELF) on the fly with `flate2` gzip when remote `gzip` is present (~4–5 MB over the wire), writes to a versioned staging file (`chmod 0755`), and atomically swaps the `remote-agentsd` symlink.
4. **Safe Restart Policy**: Automatically restarts `remote-agentsd` if its running binary SHA-256 is stale and `0` sessions are active; if sessions are running, leaves them undisturbed and recommends `remote-agents daemon restart --force <host>`.
5. **Persistence**: Prefers `systemd-run --user --scope` when systemd user lingering is active, falling back to `--daemonize`.

### 2. `EphemeralAuthManager` (`AuthMode::LocalIdentity`)

- Allocates a session-scoped `0700` directory inside kernel RAM (`/run/user/<uid>/remote-agents/ephemeral-auth/<session_id>` or `/dev/shm`), verifying `tmpfs`/`ramfs` via `statfs` before writing `0600` credential files.
- Injects isolated agent config environment variables (e.g., `CODEX_HOME`) into the child agent process.
- Watches projected files every 500 ms via SHA-256 digest; when an OAuth2 provider rotates a single-use refresh token remotely, the daemon emits a live-only `NormalizedSessionEvent::IdentityBundleRefreshed` (never persisted to SQLite) so `ra-cli` atomically updates the main computer's credential store.
- Overwrites every projected byte with zeroes before unlinking on session stop or daemon shutdown.

### 3. Time-Travel Checkpoints (`WorkspaceSnapshotter`)

- Before each remote prompt turn, `crates/ra-daemon/src/snapshots.rs` captures a shadow-Git tree snapshot using a separate `GIT_DIR` / `GIT_INDEX_FILE` under the daemon's state directory.
- **Never touches the user's real `.git/index`, `HEAD`, or commit history**, respects `.gitignore`, and skips files larger than **10 MiB** (recording warnings in checkpoint metadata).
- Stores checkpoint refs (`turn_number`, `commit_sha`, `prompt_preview`, `timestamp_ms`, `files_changed`, `added`, `removed`, `seq_anchor`) in SQLite (`session_checkpoints`).
- Supports `/undo` (revert latest turn), `/rewind <turn>` (restore tracked and untracked files to any prior turn), `/fork <turn>` (create a fresh remote Git worktree checked out to that turn), and retention pruning (`session prune` / `sessions prune` with `VACUUM` + WAL truncation).

### 4. Port Discovery & `Mux v3` Tunneling

- `crates/ra-daemon/src/port_watch.rs` scans `/proc/net/tcp` and `/proc/net/tcp6` for `LISTEN` sockets (`st == 0A`), correlates inodes to the session's descendant process tree, and broadcasts `NormalizedSessionEvent::ListeningPortsChanged`.
- `remote-agents forward <remote_port> [--local-port PORT] [--host HOST]` and TUI `/open <port>` bind `127.0.0.1:<local_port>` locally and pipe each accepted socket over a dedicated `Mux v3` `TcpTunnel` channel to remote `127.0.0.1:<remote_port>`.

### 5. Local IDE Bridge (`remote-agents acp`) & Headless Runner (`remote-agents exec`)

- **`acp` (`crates/ra-cli/src/acp_bridge.rs`)**: Exposes a compliant local stdio ACP v1 JSON-RPC 2.0 server for Zed, JetBrains, and Neovim. Translates `initialize`, `session/new`, `session/load` (with history replay), `session/prompt` (including base64 image staging), `session/cancel`, `session/set_mode`, `session/set_config_option`, and bidirectional `session/request_permission` over `Mux v3` to `remote-agentsd`.
- **`exec` (`crates/ra-cli/src/exec.rs`)**: Non-interactive automation driver supporting `--prompt` / stdin, `--verify "<cmd>"`, `--auto-undo-on-fail`, `--timeout <secs>`, `--worktree`, `--json` NDJSON event streaming with `exec_summary`, and deterministic exit codes (`0` pass, `1` error, `2` verify failed, `124` timeout).

### 6. Multi-Host Mesh (`mesh`), Race Arena (`race`), & Pocket Gateway (`gateway`)

- **Mesh (`crates/ra-cli/src/mesh.rs`)**: Deduplicates SSH `Mux v3` bridges across `--mount <alias>:<host>:<path>` and `local:<path>` targets, launches the local agent with the built-in `ra-mesh` stdio MCP server (`internal-mesh-mcp-bridge` exposing `mesh_list_mounts`, `mesh_read_file`, `mesh_write_file`, `mesh_search`, `mesh_exec`, `mesh_git_diff`), and supports cross-host `@alias:path` completion and grouped `/diff`.
- **Race Arena (`crates/ra-cli/src/race.rs`)**: Reuses a single `Mux v3` bridge to create isolated remote Git worktrees for each competing agent, runs prompts + `--verify` + optional `--repair-turns` concurrently, ranks candidates (`PASS` -> fastest), applies the winner's tracked + untracked changes via binary `git apply`, and cleans up losing worktrees.
- **Pocket Mission Control (`crates/ra-cli/src/gateway.rs`)**: Lightweight local HTTP/1.1 + zero-CDN mobile web app (`/`, `/api/health`, `/api/sessions`, `/api/sessions/:id/{events,diff,approve,prompt,undo}`) protected by a 256-bit Bearer token + `HttpOnly; SameSite=Strict` cookie, with optional `ntfy.sh` and Telegram Bot webhook alerts on `PermissionRequested` and `TurnCompleted`.

---

## Agent Runtime, Normalization & Single-Writer Control

`remote-agentsd` normalizes two agent protocols behind a single event model (`ra-acp`):

1. **ACP Driver (`ra-acp::Client`)**: Drives ACP v1/v2 agents over stdio JSON-RPC, streaming `AgentMessageChunk`, `AgentThoughtChunk`, `ToolCall`, `UsageUpdate`, and `ConfigOptionUpdate`, and supporting `session/set_config_option` / `session/set_mode`.
2. **Codex Native Driver (`ra-acp::codex_native`)**: Drives `codex app-server` directly when requested (`--native-codex`), mapping `model/list`, `thread/tokenUsage/updated`, and `account/rateLimits/updated` into identical normalized events.

- **Single-Writer Lock**: Every session tracks one active `controller_id`. Additional attached clients enter `--readonly` observer mode and can assume control via `/takeover` (`Ctrl+K`) or `session takeover`.
- **Prompt-Echo Deduplication & Config Caching**: `SessionManager` suppresses duplicate echoed `UserMessageChunk` notifications during live turns while preserving full user-prompt history on replay, and caches normalized `config_options` so reattaching clients immediately display accurate `/model`, `/reasoning`, `/mode`, and statusline state.
