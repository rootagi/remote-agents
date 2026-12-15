# remote-agents 2.0

**One account, every machine — zero-login, zero-install SSH agent orchestration with Multi-Host Mesh, Time-Travel Checkpoints, Parallel Worktree Race Arena, IDE ACP Bridge, and Pocket Mission Control.**

`remote-agents` turns any Linux SSH host (even airgapped VMs, GPU nodes without outbound internet, or minimal servers with no Node.js/agent CLIs installed) into a persistent, multi-client workspace for ACP-compatible coding agents (**Codex**, **Claude Code**, **Antigravity**, **Gemini CLI**, **OpenCode**, and **Goose**). Your main computer's existing agent logins, clipboard, browser, and internet connection automatically power remote machines over hardened OpenSSH `stdio` multiplexing (`Mux v3`)—even when corporate `sshd_config` sets `AllowTcpForwarding no`.

---

## Key Capabilities

### Zero-Friction & Zero-Login Architecture
- **One Account, Every Machine (`AuthMode::LocalIdentity`)**: Reuse your main computer's existing Claude, Codex, Gemini, Antigravity, OpenCode, or Goose login on remote servers with a one-time per-host trust prompt—projected strictly into **kernel RAM (`tmpfs`/`ramfs`, `0600`)**, zeroized on teardown, with **bidirectional OAuth refresh-token sync** so single-use refresh tokens never break your laptop login.
- **Teleported Agent Mode (`--teleport`)**: Run your local agent binary on your laptop while routing all file reads/writes, searches, and PTY commands to the SSH host over `Mux v3`. Requires **zero remote login, zero remote agent install, zero Node.js**, and works on **airgapped servers with no outbound internet**.
- **Portable Static `musl` Daemon + Gzip Auto-Upgrade**: `remote-agentsd` compiles as a 100% static `musl` binary (`x86_64` & `aarch64`) that runs on every 64-bit Linux distro regardless of `GLIBC`. Uploads are `gzip`-compressed and SHA-256 verified automatically on connect.

### Capabilities `ssh + tmux` Cannot Match
- **Multi-Host Mesh (`remote-agents mesh --mount ...`)**: Drive a single AI agent across **your laptop + multiple SSH servers simultaneously** (`--mount local:. --mount api:staging:/srv/api --mount gpu:gpu-box:~/vllm`) with parallel `@alias:path` file search, grouped multi-host `/diff`, and built-in `ra-mesh` MCP tools.
- **Time-Travel Workspace Checkpoints (`/undo`, `/rewind`, `/fork`)**: Automatic fast incremental pre-turn shadow-Git snapshots (never touching your repo's real `.git/index` or history). Revert tracked edits and untracked artifacts in one command (`/undo`), pick any historical turn (`/rewind`), or branch a past turn into a fresh remote Git worktree (`/fork <turn>`).
- **Parallel Worktree Race Arena (`remote-agents race`)**: Pit multiple agents (`--agents claude,codex,opencode`) head-to-head in isolated remote Git worktrees with automatic remote `--verify "<cmd>"` checks, optional `--repair-turns`, a ranked comparison scoreboard, and 1-step winning diff merge + cleanup.
- **Laptop-to-Server Media & Port Bridge**: Paste screenshots (`Ctrl+V`) from your laptop clipboard straight into a remote agent's vision input (`[Image #1: WxH PNG]`), auto-discover remote listening dev ports (`/ports`, `/open <port>`, `remote-agents forward <port>`) tunneled over `Mux v3` with `AllowTcpForwarding no`, and receive unfocused desktop notifications (`OSC 9` / `OSC 777` / `BEL`).
- **IDE ACP Bridge (`remote-agents acp`)**: Expose any remote SSH agent as a standard local stdio ACP v1 server for **Zed, JetBrains, and Neovim** (including `session/load` replay and base64 image uploads).
- **Headless CI Runner (`remote-agents exec`) & Retention Pruning (`sessions prune`)**: Non-interactive execution with `--verify`, `--auto-undo-on-fail`, `--timeout`, `--json` NDJSON output, deterministic CI exit codes (`0` / `1` / `2` / `124`), and SQLite + shadow-Git snapshot pruning.
- **Pocket Mission Control (`remote-agents gateway`)**: Token-authenticated mobile-responsive web UI (live streams, colorized diffs, 1-tap Approve/Deny, prompt steering, 1-tap Undo) plus outbound `ntfy.sh` and Telegram push notifications.

---

## Quick Start

### 1. Install

**Linux (`x86_64`) & macOS (`x86_64` / `arm64`) — one-line installer with SHA-256 verification:**
```sh
curl -fsSL https://raw.githubusercontent.com/rootagi/remote-agents/main/install.sh | sh
```

**Windows (`x86_64`, PowerShell):**
```powershell
irm https://raw.githubusercontent.com/rootagi/remote-agents/main/install.ps1 | iex
```

**Build from source (all architectures including Linux `aarch64` & Windows `arm64`):**
```bash
cargo build --release --bins
# Optional: build portable static musl daemons for x86_64 + aarch64 into target/dist/
./scripts/build-dist.sh
```

> `remote-agents` automatically discovers bundled `share/remote-agents/remote-agentsd-linux-{arch}`, `target/dist/`, `target/{arch}-unknown-linux-musl/release/`, or sibling `target/{release,debug}/` binaries without requiring `REMOTE_AGENTS_DAEMON_BIN` (see [Configuration Guide](docs/CONFIGURATION.md#6-remote-daemon-binary-discovery--auto-upgrade)).

### 2. Connect & Run Immediately (Zero Remote Login)

Any host in `~/.ssh/config` works automatically, or register an alias explicitly:

```bash
# Optional: save a host alias + default workspace
remote-agents host add gpu-box alice@10.0.0.42 --port 2222 --workspace ~/repos/app

# Option A: Persistent remote session reusing your main computer's login in remote RAM (survives laptop sleep)
remote-agents --tui run codex gpu-box ~/repos/app

# Option B: Teleported mode — zero remote login, zero remote agent/Node install, works airgapped!
remote-agents run claude gpu-box ~/repos/app --teleport
```

### 3. Try the 2.0 Workflows

```bash
# Multi-Host Mesh across laptop + staging API + GPU worker
remote-agents mesh claude \
  --mount local:. \
  --mount api:staging:/srv/api \
  --mount gpu:gpu-box:~/vllm-worker

# Parallel Worktree Race Arena with automatic verification and winner merge
remote-agents race gpu-box ~/repos/engine \
  --agents claude,codex,opencode \
  --prompt "Fix lock ordering in cache.rs and add a regression test" \
  --verify "cargo test -p engine" \
  --repair-turns 1

# Tunnel a remote dev server (:3000) to localhost over Mux v3 (even with AllowTcpForwarding no)
remote-agents forward 3000 --host gpu-box

# Headless CI execution with automatic checkpoint rollback on test failure
remote-agents --json exec codex gpu-box ~/repos/app \
  --prompt "Fix failing lints" \
  --verify "cargo test" \
  --auto-undo-on-fail \
  --timeout 600

# Pocket Mission Control (mobile web UI + ntfy push approvals)
remote-agents gateway --host gpu-box --ntfy-url https://ntfy.sh/my-private-topic
```

### 4. Plug Into Zed, JetBrains, or Neovim (`remote-agents acp`)

Configure `remote-agents` as an external ACP stdio agent in your editor:

```json
{
  "command": "remote-agents",
  "args": ["acp", "--host", "gpu-box", "--agent", "claude", "--workspace", "/srv/app"]
}
```

---

## Documentation Map

| Guide | What It Covers |
| :--- | :--- |
| [docs/CONFIGURATION.md](docs/CONFIGURATION.md) | Host discovery (`~/.ssh/config` + `ssh -G`), `[hosts.*]`, `[ssh]`, `[defaults]` (`execution_mode`, `auto_forward_ports`, `tui`, `trusted_identity_hosts`), `[daemon]`, `[agents.*]`, `.remote-agents.toml`, profiles, `doctor`, and static `musl` / gzip daemon upgrades. |
| [docs/AUTHENTICATION.md](docs/AUTHENTICATION.md) | All 4 execution/auth models: **LocalIdentity (RAM-only `tmpfs` + OAuth refresh sync)**, **Teleport (`--teleport`)**, **Model A (`remote_storage`, `-L 1455` browser OAuth, `--device-auth`, `login_optional`)**, and **Model B (`local-broker` OS keyring + SSRF proxy)**. |
| [docs/TUI.md](docs/TUI.md) | Fullscreen owned-screen vs `--inline`, collapsible TOC side rail (`Ctrl+B`), `/toc` jump modal (`Ctrl+P`), prompt/stage hopping, granular `/copy` & `/export`, `CopyMode`/`SelectMode`, `Ctrl+F` search, `Ctrl+O` folding, `Ctrl+V` screenshot paste, `/undo`/`/rewind`/`/fork`, `/open`, `/model`, `@file` search, and shortcuts. |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Crate layout, `Mux v3` framing (`Control`, `ClientData`, `DaemonBroker`, `TcpTunnel`, `RemotePty`), `--teleport` & `ra-mesh` MCP bridges, shadow-Git `WorkspaceSnapshotter`, `race` arena, `acp` IDE bridge, and `gateway` architecture. |
| [docs/SECURITY.md](docs/SECURITY.md) | Threat model, SSH hardening, `LocalIdentity` RAM-only (`statfs` `TMPFS_MAGIC`) trust boundary & zeroization, Model B SSRF protection, Pocket Gateway 256-bit Bearer token & cookie hygiene, workspace/worktree confinement, and ANSI/audit redaction. |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Workspace structure, cross-platform CI (`Linux`, `macOS`, `Windows`, static `musl`), Docker E2E suites, release pipeline, and coding standards. |

---

## Supported Agents

Built-in presets defined in `ra-config` (`remote-agents agents` lists availability and auth status):

| Agent | Canonical ID | Aliases | Default Auth / Login Command |
| :--- | :--- | :--- | :--- |
| **Antigravity** | `antigravity` | `agy` | `agy acp --login` or `GEMINI_API_KEY` |
| **Claude Code** | `claude` | `claude-acp`, `claude-code` | `claude auth login` or `ANTHROPIC_API_KEY` |
| **OpenAI Codex** | `codex` | `codex-acp` | `codex login` (auto `-L 1455` / `--device-auth`) or `OPENAI_API_KEY` / `CODEX_API_KEY` |
| **Gemini CLI** | `gemini` | `gemini-cli` | `gemini` or `GEMINI_API_KEY` |
| **OpenCode** | `opencode` | — | `opencode auth login` (or no-login free/local models; `login_optional = true`) |
| **Goose** | `goose` | — | `goose configure` or `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` |

Agents can also be installed remotely (`remote-agents agent install <agent> --host <host>`), extended from the [ACP Registry CDN](https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json), or overridden under `[agents.<id>]` in `config.toml`.

---

## CLI Command Reference

Global flags available before or after subcommands: `--json`, `--config <PATH>`, `--batch`, `-v`/`--verbose`, `--tui`, `--no-tui`, `--inline`, `--ssh-backend <openssh|russh>`.

| Group | Command | Description |
| :--- | :--- | :--- |
| **Setup & Diagnostics** | `install` / `doctor [--host HOST]` | Check local/remote prerequisites (`ssh`, `systemd` linger, Node.js >= 22, agent binaries, auth). |
| **Hosts & Context** | `hosts` / `host add <ALIAS> <DEST>` / `host remove <ALIAS>` | Discover `~/.ssh/config` aliases and manage `[hosts.<alias>]` entries. |
| | `agent [NAME]` / `agent install <NAME>` / `agents [--host HOST]` | Select active agent, install remote agent runtimes, or probe capabilities & auth. |
| | `connect [HOST]` / `workspace [PATH]` / `disconnect` | View or set sticky profile context (`context.toml`). |
| **Sessions** | `run <AGENT> <HOST> [PATH]` / `start` | Launch a session (`--teleport`, `--no-save-history`, `--save-history-dir`, `--auth-mode`, `--worktree`, `--branch`, `--prompt`, `--attach-file`, `--permission`, `--native-codex`, `-y/--yes`). |
| | `status [--host HOST]` / `sessions [--host HOST] [--all] [--local]` | Show active context/daemon status, list remote sessions, or list locally saved `--teleport`/`mesh` transcripts (`--local`). |
| | `sessions prune [--older-than-days N] [--keep N] [--max-events N] [--local]` | Prune inactive remote sessions/SQLite/snapshots (or local `--teleport`/`mesh` transcripts with `--local`). |
| | `attach <ID>` / `resume <ID>` | Reattach to an existing session (`--readonly`, `--takeover`, `--prompt`, `--attach-file`). |
| | `session stop <ID>` / `session takeover <ID>` / `session export <ID>` | Stop a remote session, reclaim single-writer controller lock, or export a local `--teleport`/`mesh` transcript to Markdown. |
| **Time-Travel** | `session checkpoints <ID>` / `session undo <ID>` / `session rewind <ID> <TURN>` / `session fork <ID> <TURN>` | List shadow-Git pre-turn checkpoints, revert last turn, rewind to any turn, or fork a turn into a new remote Git worktree. |
| **2.0 Workflows** | `mesh <AGENT> --mount <SPEC>...` | Run one agent across localhost + multiple SSH hosts (`--mount local:.`, `--mount api:host:/path`). |
| | `race <HOST> [PATH] --agents <A,B> --prompt <TEXT>` | Compete multiple agents in isolated worktrees with `--verify`, `--repair-turns`, `--pick`, and `--auto-apply-winner`. |
| | `exec <AGENT> <HOST> [PATH] --prompt <TEXT>` | Headless CI runner with `--verify`, `--auto-undo-on-fail`, `--timeout`, `--json`, and CI exit codes (`0`/`1`/`2`/`124`). |
| | `acp --host <HOST> --agent <AGENT> [--workspace PATH]` | Local stdio ACP v1 server bridge for Zed, JetBrains, and Neovim. |
| | `gateway [--host HOST] [--bind IP:PORT] [--ntfy-url URL]` | Pocket Mission Control mobile web UI + `ntfy` / Telegram push webhook dispatcher. |
| | `forward <REMOTE_PORT> [--local-port PORT] [--host HOST]` | Tunnel a remote localhost port to `127.0.0.1` over `Mux v3` (works with `AllowTcpForwarding no`). |
| **Auth & Secrets** | `auth status [--host HOST]` / `auth login [AGENT] [HOST]` / `auth logout [--agent AGENT] [--host HOST]` | Inspect, run interactive/device OAuth login, or clear Model A remote credentials. |
| | `secret set <PROVIDER>` / `secret status` / `secret delete <PROVIDER>` | Manage API keys in your local OS keyring for Model B (`local-broker`). |
| **Worktrees & Daemon** | `worktree create\|list\|remove` / `daemon status\|restart\|stop` | Manage isolated remote Git worktrees and the persistent `remote-agentsd` lifecycle. |

---

## Workspace Crates

- **`crates/ra-proto`**: `Mux v3` binary framing, typed RPC requests/responses (`IdentityProject`, `RemoteFs*`, `RemotePty*`, `Checkpoint*`, `SessionPrune`, `SessionListPorts`), normalized events, and secret-redacting debug helpers.
- **`crates/ra-config`**: XDG paths, `config.toml` & `.remote-agents.toml` schemas, cross-platform `local_identity` credential discovery, agent registry, and feature-gated `local-keyring` `OsKeyringVault` (CLI-only, keeping `ra-daemon` musl-static).
- **`crates/ra-ssh`**: OpenSSH hardening, `~/.ssh/config` + `ssh -G` discovery, gzip-compressed SHA-256 daemon upload/auto-upgrade/restart, release `share/remote-agents/` lookup, `-L 1455` interactive TTY tunneling, and `stdio` mux bridge.
- **`crates/ra-acp`**: ACP v1/v2 adapter normalization (`config_options`, `modes`, `usage`), ACP v1 `fs/*` + `terminal/*` remote client callbacks & `mcpServers` injection, and `codex app-server` native client.
- **`crates/ra-daemon`**: Static-musl persistent user daemon (`remote-agentsd`), Unix socket (`SO_PEERCRED`), `EphemeralAuthManager` (`tmpfs` + refresh watcher), `RemotePtyManager` & workspace-confined FS RPCs, `/proc` `port_watch`, shadow-Git `WorkspaceSnapshotter`, SQLite WAL store + pruning, worktrees, and `audit.jsonl`.
- **`crates/ra-tui`**: Fullscreen `ratatui` TUI (`TranscriptView`, `SessionOutline`, collapsible TOC side rail, `/toc` fuzzy jump modal, granular `/copy` & `/export`, `CopyMode`/`SelectMode`, `ListSelectionView` pickers including `/rewind`, `Ctrl+V` clipboard PNG staging pills, `/ports` & `/open` header badges, unfocused desktop notifications, overlays, and copy-on-select).
- **`crates/ra-cli`**: Binary entrypoint (`remote-agents`), orchestrator, `LocalHttpBroker`, `--teleport` runner, `mesh` router + `ra-mesh` MCP server, `race` arena, `acp` IDE bridge, headless `exec` runner, and `gateway` Pocket Mission Control server.
