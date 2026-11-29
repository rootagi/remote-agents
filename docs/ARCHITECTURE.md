# System Architecture

`remote-agents` separates local user interaction and optional secret storage from remote agent execution over a multiplexed OpenSSH stdio transport.

---

## Crate Responsibilities

| Crate | Role |
| :--- | :--- |
| `ra-proto` | `Mux v3` binary frame codec, typed `DaemonRequest`/`DaemonResponse`/`DaemonEvent`, normalized session events, config options, telemetry, and secret redaction. |
| `ra-config` | Global `config.toml`, project `.remote-agents.toml`, sticky `context.toml`, XDG `AppPaths`, built-in + ACP CDN agent registry, and `OsKeyringVault`. |
| `ra-ssh` | `~/.ssh/config` + `ssh -G` target discovery, hardened OpenSSH subprocess transport, interactive PTY with scoped `-L` forwarding, SHA-256 daemon auto-upgrade, and `stdio-bridge` launch. |
| `ra-acp` | ACP v1/v2 process driver (`Client`), `codex app-server` native driver (`codex_native`), permission handling, and event/usage/config normalization. |
| `ra-daemon` | Single-user remote daemon (`remote-agentsd`), Unix domain socket (`SO_PEERCRED` + `0600`), session persistence & replay log, single-writer control lock, worktree CRUD, remote auth checks/logout, and `audit.jsonl`. |
| `ra-broker` | Local ephemeral loopback HTTP proxy (Model B) enforcing `UpstreamPolicy::ProductionStrict` before injecting keyring credentials. |
| `ra-tui` | Fullscreen `ratatui` terminal client (`RemoteSessionWidget`, owned-screen `TranscriptView`, `ListSelectionView` pickers, overlays, non-blocking clipboard/OSC 52 copy-on-select). |
| `ra-cli` | CLI command parser (`clap`), remote setup & OAuth orchestrator, `doctor` diagnostics, and TUI/JSON session launcher. |

---

## High-Level Data Flow

```text
+------------------------------------------+          SSH stdio (Mux v3)          +------------------------------------------+
| Local Machine                            | =====================================> | Remote SSH Host                          |
|                                          |   remote-agentsd stdio-bridge          |                                          |
|  remote-agents CLI / ra-tui              |                                        |  remote-agentsd (persistent user daemon) |
|   |- TranscriptView / Composer / Pickers | <===================================== |   |- Unix socket + SO_PEERCRED (0600)    |
|   `- Model B: ra-broker loopback proxy   |   Ch 0: Control RPC / Events           |   |- SessionManager & Replay Event Log   |
|      + OS Keyring (never sent remotely)  |   Ch odd: ClientData (<= 10 MiB)       |   |- Controller Lock (single-writer)     |
|                                          |   Ch even: DaemonBroker (proxy)        |   |- Supervisor (login env probe)        |
+------------------------------------------+                                        |   `- ACP v1/v2 or codex app-server child   |
                                                                                    +------------------------------------------+
```

---

## Wire Protocol (`Mux v3`)

All communication between the local `remote-agents` client and `remote-agentsd stdio-bridge` travels over OpenSSH standard input/output using length-delimited `Mux v3` frames (`ra-proto`):

- **5-byte header**: `[channel_id: u32 big-endian][frame_type: u8]`.
- **Channel `0` (`Control`)**: JSON-RPC `DaemonRequest`, `DaemonResponse`, and `DaemonEvent` broadcasts (session list, attach/replay, prompt dispatch, `SessionSetConfigOption`, `SessionSetMode`, permission approval, git diff, remote `@file` search, status).
- **Odd channels (`ClientData`)**: Client-initiated streams (e.g., staged `--attach` file uploads). Bounded to **10 MiB** per stream to prevent remote memory exhaustion.
- **Even channels (`DaemonBroker`)**: Daemon-initiated reverse streams proxying HTTPS API requests from remote Model B agent processes back to the local `ra-broker` instance.

Because `Mux v3` multiplexes control, attachments, and Model B API traffic over standard SSH `stdin`/`stdout`, active sessions require **zero persistent TCP listening ports or SSH port forwards**. (Optional port forwarding `-L 127.0.0.1:1455:127.0.0.1:1455` is opened only transiently during user-initiated browser OAuth login.)

---

## Remote Daemon Lifecycle & Auto-Upgrade

`ra-ssh::DaemonBootstrapper` handles daemon verification and upgrade cleanly inside the connection bootstrap sequence:

1. **Discovery**: Locates the local `remote-agentsd` binary via `REMOTE_AGENTS_DAEMON_BIN` or sibling/ancestor `target/{release,debug}/remote-agentsd` directories, and computes its local SHA-256 digest.
2. **Remote Probe**: Runs an SSH probe checking `uname -sm`, remote `~/.local/share/remote-agents/bin/remote-agentsd`, its `sha256sum` (or `shasum -a 256`), and live daemon state via `status --json` + `/proc/<pid>/exe`.
3. **Atomic Upload**: If the remote binary is missing or its SHA-256 differs from the local binary, uploads `remote-agentsd-<version>-<short-sha>` to a staging temp file (`chmod 0755`) and atomically updates the `remote-agentsd` symlink.
4. **Safe Restart Policy**:
   - **Running PID differs from on-disk binary SHA-256 + `0` active sessions**: Automatically stops and restarts `remote-agentsd` so clients immediately talk to the upgraded daemon.
   - **Running PID differs + `> 0` active sessions**: Leaves existing sessions untouched and emits a non-fatal warning prompting `remote-agents daemon restart --force <host>` when ready.
5. **Persistence**: Prefers `systemd-run --user --scope` (or unit properties) when systemd user lingering (`Linger=yes`) is available; otherwise spawns `--daemonize` directly.

---

## Agent Runtime, Normalization & Control

`remote-agentsd` supports two protocol drivers behind a uniform normalized stream (`ra-acp`):

1. **ACP Driver (`ra-acp::Client`)**: Drives ACP v1/v2 compatible agents over stdio JSON-RPC, capturing `NewSessionResponse.config_options` and `modes`, streaming `SessionUpdate` deltas (`AgentMessageChunk`, `AgentThoughtChunk`, `ToolCall`, `UsageUpdate`, `ConfigOptionUpdate`), and invoking `session/set_config_option` / `session/set_mode`.
2. **Codex Native Driver (`ra-acp::codex_native`)**: Drives `codex app-server` directly when requested (`--native-codex` or fallback configuration), mapping `model/list`, `thread/tokenUsage/updated`, and `account/rateLimits/updated` into identical `ConfigOptionsUpdated` and `UsageUpdated` events.

### Single-Writer Locking & Prompt-Echo Deduplication

- Every running session tracks an active controller (`controller_id`). Only the controller client may send prompts, cancel turns, resolve permissions, or change `/model`, `/reasoning`, and `/mode`.
- Additional attached clients enter read-only observer mode (`--readonly`) and receive real-time event replay, takeover notifications, and can assume ownership via `/takeover` (`Ctrl+K`) or `session takeover`.
- `SessionManager` records the most recently dispatched user prompt per session to suppress duplicate echoed `UserMessageChunk` notifications emitted by ACP agents during live turns, while preserving full user-prompt history replay when reattaching to persisted sessions.
- `SessionManager` caches normalized `config_options` (models, reasoning efforts, operating modes) so reattaching clients immediately see accurate `/model`, `/reasoning`, `/mode`, and statusline state.
