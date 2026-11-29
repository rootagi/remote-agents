# remote-agents

**SSH-native remote coding agent orchestration with a fullscreen owned-screen terminal UI, automated remote daemon lifecycle, and zero-trust credential options.**

`remote-agents` turns any Linux SSH host into a persistent, multi-client workspace for ACP-compatible coding agents (**Codex**, **Claude Code**, **Antigravity**, **Gemini CLI**, **OpenCode**, and **Goose**). Sessions survive laptop sleeps and SSH disconnects on the remote host inside a user daemon (`remote-agentsd`), while local clients attach over hardened OpenSSH `stdio` multiplexing (`Mux v3`) with single-writer turn control.

---

## Key Capabilities

- **Zero-config SSH host discovery + explicit overrides**: Automatically discovers hosts from `~/.ssh/config`, resolves full SSH parameters via `ssh -G`, and supports explicit `[hosts.<alias>]` definitions or `remote-agents host add`.
- **SHA-256 verified remote daemon auto-upgrade**: On every connect, compares the SHA-256 of your local `remote-agentsd` against the remote binary, atomically uploads mismatched versions, auto-restarts idle daemons (`0` active sessions), and warns without interrupting when sessions are active.
- **Automated browser & device OAuth login**: Interactive `remote-agents auth login` (and automatic re-auth prompts on token expiry) forwards `127.0.0.1:1455` over SSH (`-L`) for local browser Codex OAuth when a desktop session is active, and falls back to `--device-auth` on headless environments.
- **Fullscreen terminal UI (`--tui`)**: Owned-screen alternate-buffer interface with mouse wheel scrolling, drag-select auto-copy (`OSC 52`, OS clipboard, X11 `PRIMARY`) with `"Copied"` toast, interactive `/model`, `/reasoning`, and `/mode` pickers, live `/usage` telemetry card, `@file` remote fuzzy search, and git diff/session overlays. Use `--inline` to run in terminal scrollback instead.
- **Dual security models for credentials**: Use existing agent credentials/OAuth on the remote host (**Model A: Remote Storage**, default) or keep raw API keys exclusively in your local OS keyring and inject short-lived loopback proxies over the SSH mux channel (**Model B: Local Broker**).
- **Persistent sessions & multi-client observation**: Detach and reattach cleanly across disconnects; assume write control (`takeover`) or inspect live turns safely as a read-only observer (`--readonly`).

---

## Quick Start

### 1. Install or Build

Build both the local CLI (`remote-agents`) and the remote daemon (`remote-agentsd`):

```bash
cargo build --release --bins
```

To install the local CLI on your `PATH` (optional) and set up `remote-agentsd` for uploads:

```bash
cargo install --path crates/ra-cli
# Keep target/release/remote-agentsd built, or set REMOTE_AGENTS_DAEMON_BIN
```

> `remote-agents` automatically discovers sibling `target/release/remote-agentsd` or `target/debug/remote-agentsd` binaries in ancestor directories without requiring `REMOTE_AGENTS_DAEMON_BIN` (see [Configuration Guide](docs/CONFIGURATION.md#6-remote-daemon-binary-discovery--auto-upgrade)).

### 2. Configure or Verify a Host

Any host in `~/.ssh/config` works automatically, or you can register an alias explicitly:

```bash
# Optional: register a host alias in ~/.config/remote-agents/config.toml
remote-agents host add gpu-box alice@10.0.0.42 --port 2222 --workspace ~/repos/app

# List discovered (~/.ssh/config) + configured hosts
remote-agents hosts

# Verify OpenSSH, systemd user linger, Node.js (>= 22 for npm ACP adapters), agents, and auth
remote-agents doctor gpu-box
```

See the [Configuration Guide](docs/CONFIGURATION.md) for `ssh -G` resolution, jump hosts (`ProxyJump`), identity files, and per-project `.remote-agents.toml`.

### 3. Authenticate an Agent

```bash
# Check credential status across agents on the remote host
remote-agents auth status gpu-box

# Interactive login (tunnels localhost:1455 for Codex browser OAuth when desktop is present)
remote-agents auth login codex gpu-box
```

See the [Authentication Guide](docs/AUTHENTICATION.md) for all authentication methods: browser OAuth (`-L 1455`), headless `--device-auth`, remote environment variables, remote credential files, and OS-keyring `local-broker` API keys (`remote-agents secret set`).

### 4. Start or Attach to an Interactive Session

```bash
# Launch fullscreen TUI in one command (auto-upgrades remote-agentsd if needed)
remote-agents --tui run codex gpu-box ~/repos/app

# Set sticky active context so subsequent commands omit agent/host/workspace
remote-agents agent codex
remote-agents connect gpu-box
remote-agents workspace ~/repos/app
remote-agents start --tui
```

Need scrollback instead of the alternate screen? Add `--inline`:

```bash
remote-agents --tui --inline run codex gpu-box ~/repos/app
```

---

## Documentation Map

| Guide | What It Covers |
| :--- | :--- |
| [docs/CONFIGURATION.md](docs/CONFIGURATION.md) | Host discovery (`~/.ssh/config` + `ssh -G`), `[hosts.*]`, `[ssh]`, `[defaults]`, `[daemon]`, `[agents.*]`, `.remote-agents.toml`, profiles, context commands, `doctor`, and SHA-256 daemon upgrades. |
| [docs/AUTHENTICATION.md](docs/AUTHENTICATION.md) | All auth methods: Model A browser OAuth (`-L 1455`), headless `--device-auth`, `_npx` auto-discovery, env-var allowlists, credential files, and Model B local OS keyring broker + SSRF-hardened proxy. |
| [docs/TUI.md](docs/TUI.md) | Fullscreen owned-screen vs `--inline`, mouse wheel/drag auto-copy, `/model`, `/reasoning`, `/mode`, `/usage` card, `@file` remote search, overlays, and keyboard shortcuts. |
| [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) | Crate layout, `Mux v3` framing, ACP v1/v2 & `codex app-server` bridge, single-writer session locks, prompt-echo deduplication, and daemon lifecycle. |
| [docs/SECURITY.md](docs/SECURITY.md) | Threat model, SSH hardening (`BatchMode`, `ControlMaster=no`), optional `-L 1455` OAuth tunnel guarantees, Model B SSRF checks, path/worktree confinement, and ANSI/audit redaction. |
| [CONTRIBUTING.md](CONTRIBUTING.md) | Workspace structure, build/lint/test commands, snapshot testing, and coding standards. |

---

## Supported Agents

Built-in presets defined in `ra-config` (`remote-agents agents` lists availability and auth status):

| Agent | Canonical ID | Aliases | Default Auth / Login Command |
| :--- | :--- | :--- | :--- |
| **Antigravity** | `antigravity` | `agy` | `agy acp --login` or `GEMINI_API_KEY` |
| **Claude Code** | `claude` | `claude-acp`, `claude-code` | `claude auth login` or `ANTHROPIC_API_KEY` |
| **OpenAI Codex** | `codex` | `codex-acp` | `codex login` (auto `-L 1455` / `--device-auth`) or `OPENAI_API_KEY` / `CODEX_API_KEY` |
| **Gemini CLI** | `gemini` | `gemini-cli` | `gemini` or `GEMINI_API_KEY` |
| **OpenCode** | `opencode` | — | `opencode auth login` or provider env keys |
| **Goose** | `goose` | — | `goose configure` or `OPENAI_API_KEY` / `ANTHROPIC_API_KEY` |

Agents can also be extended from the [ACP Registry CDN](https://cdn.agentclientprotocol.com/registry/v1/latest/registry.json) or overridden locally per agent under `[agents.<id>]` in `config.toml`.

---

## CLI Command Reference

Global flags available before or after subcommands: `--json`, `--config <PATH>`, `--batch`, `-v`/`--verbose`, `--tui`, `--no-tui`, `--inline`, `--ssh-backend <openssh|auto|russh>`.

| Group | Command | Description |
| :--- | :--- | :--- |
| **Setup & Diagnostics** | `install` / `doctor [HOST]` | Check local/remote prerequisites (`ssh`, `systemd` linger, Node.js >= 22, agent binaries, auth). |
| **Hosts & Context** | `hosts` / `host add <ALIAS> <DEST>` / `host remove <ALIAS>` | Discover `~/.ssh/config` aliases and manage `[hosts.<alias>]` entries. |
| | `agent [NAME]` / `connect [HOST]` / `workspace [PATH]` / `disconnect` | View or set active profile context (`context.toml`). |
| | `agents [HOST]` | List built-in and custom agent configurations (and probe remote availability if host given). |
| **Sessions** | `run [AGENT] [HOST] [PATH]` | Run a new session on `[AGENT]` at `[HOST]` in `[PATH]` (with `--prompt`, `--tui`, `--inline`, `--worktree`, `--auth-mode`, `--permission`, `--attach`, `--native-codex`, `--no-resume`, `--force`). |
| | `start` / `status` | Start using sticky active context, or show active daemon + context status. |
| | `sessions [HOST]` | List persisted/active remote sessions. |
| | `attach <SESSION_ID> [HOST]` / `resume [HOST]` | Attach TUI/CLI to an existing session (`--readonly`, `--takeover`, `--since <SEQ>`, `--limit <N>`) or resume the latest session. |
| | `session stop <ID> [HOST]` / `session takeover <ID> [HOST]` | Terminate a remote session or reclaim single-writer control. |
| **Authentication & Secrets** | `auth status [HOST]` | Probe remote credential files/env/CLI auth state across agents. |
| | `auth login [AGENT] [HOST]` | Authenticate remote agent (`--method interactive\|device-code\|api-key`). Accepts positional `AGENT`/`HOST` or active context. |
| | `auth logout <AGENT> [HOST]` | Run agent logout CLI and clean known remote credential files. |
| | `secret set <PROVIDER>` / `secret status` / `secret delete <PROVIDER>` | Manage API keys in your local OS keyring for Model B (`local-broker`). |
| **Git Worktrees** | `worktree create <HOST> <REPO> <BRANCH>` / `worktree list` / `worktree remove` | Isolate concurrent agent sessions on separate git worktrees. |
| **Remote Daemon** | `daemon status [HOST]` / `daemon restart [HOST] [--force]` / `daemon stop [HOST]` | Inspect daemon PID, version, startup SHA-256, active sessions, or restart/stop `remote-agentsd`. |

---

## Workspace Crates

- **`crates/ra-proto`**: Wire protocol (`Mux v3` frames, JSON-RPC over length-prefixed frames, normalized session events, config options, telemetry, and secret-redacting debug helpers).
- **`crates/ra-config`**: XDG paths, `config.toml` & `.remote-agents.toml` schemas, agent registry & env allowlists, and `OsKeyringVault`.
- **`crates/ra-ssh`**: OpenSSH hardening, `~/.ssh/config` + `ssh -G` discovery, SHA-256 daemon upload/auto-upgrade/restart, `-L 1455` interactive TTY tunneling, and `stdio` mux bridge.
- **`crates/ra-acp`**: ACP v1/v2 adapter normalization (`config_options`, `modes`, `usage`), `codex app-server` native client, and session lifecycle traits.
- **`crates/ra-daemon`**: Persistent user daemon (`remote-agentsd`), Unix socket (`SO_PEERCRED`), single-writer session manager, prompt-echo deduplication, remote auth status/logout, worktrees, and `audit.jsonl`.
- **`crates/ra-broker`**: Local ephemeral HTTP credential-injecting loopback proxy with `UpstreamPolicy::ProductionStrict` SSRF validation.
- **`crates/ra-tui`**: Fullscreen `ratatui` TUI (`TranscriptView`, `ListSelectionView`, copy-on-select clipboard worker, overlays, markdown renderer, and diff/usage views).
- **`crates/ra-cli`**: Binary entrypoint (`remote-agents`), orchestrator, interactive setup prompts, and CLI presentation.
