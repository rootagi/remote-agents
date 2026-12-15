# Configuration & Host Setup Guide

`remote-agents 2.0` works out of the box with existing OpenSSH configurations and supports layered TOML configuration, sticky context profiles, per-repository settings, and automated static `musl` daemon deployment.

---

## 1. Host Configuration & Discovery

Hosts can be configured through standard OpenSSH files, explicit TOML entries, CLI commands, or ad-hoc `user@host` strings.

### Option A: Automatic `~/.ssh/config` Discovery (Zero Config)

On startup and during `remote-agents hosts`, `ra-ssh` parses `~/.ssh/config` (and `/etc/ssh/ssh_config` via `ssh -G`):

- Concrete `Host` aliases are automatically discovered (wildcard/negated patterns containing `*`, `?`, or `!` are skipped).
- Full connection attributes (`Hostname`, `User`, `Port`, `IdentityFile`, `ProxyJump`, `StrictHostKeyChecking`) are resolved by invoking `ssh -G` against the target destination.
- Existing bastion configs (`ProxyJump`), custom SSH keys, and `ssh-agent` (`SSH_AUTH_SOCK`) identities work immediately.

Example `~/.ssh/config`:

```sshconfig
Host gpu-prod
    HostName 10.24.8.15
    User alice
    ProxyJump bastion.example.com
    IdentityFile ~/.ssh/work_ed25519
```

### Option B: Manage Hosts via CLI (`remote-agents host add`)

Save a host alias—and optionally a default remote workspace—into `~/.config/remote-agents/config.toml`:

```bash
# Register a host alias with custom port, key, and default workspace
remote-agents host add gpu-box alice@10.0.0.42 \
  --port 2222 \
  --identity ~/.ssh/id_ed25519 \
  --workspace ~/repos/service

# Inspect all discovered and explicitly configured hosts
remote-agents hosts

# Remove an explicit alias (does not modify ~/.ssh/config)
remote-agents host remove gpu-box
```

`remote-agents hosts` marks each alias by source (`ssh_config`, `remote_agents_config`, or `both`).

### Option C: Explicit `[hosts.<alias>]` in `config.toml`

```toml
[hosts.gpu-box]
destination = "alice@10.0.0.42"
port = 2222
identity_file = "~/.ssh/id_ed25519"
default_workspace = "/home/alice/repos/service"
```

### Host Target & Precedence Rules (`run`)

`remote-agents run [AGENT] [HOST] [PATH]` resolves targets in this order:

1. **Positional arguments**: `run codex gpu-box ~/repos/app`
2. **Saved context** (`context.toml`): `agent`, `host`, and `workspace` set via `remote-agents agent|connect|workspace`
3. **`[hosts.<alias>].default_workspace`**: Fallback workspace if no `[PATH]` or sticky workspace is set
4. **`[defaults].agent`**: Default fallback agent (`"antigravity"`)

---

## 2. Global Configuration (`config.toml`)

- **Default path**: `$XDG_CONFIG_HOME/remote-agents/config.toml` (typically `~/.config/remote-agents/config.toml`, or `%APPDATA%\remote-agents\config.toml` on Windows)
- **Override path**: `--config <PATH>` or `REMOTE_AGENTS_CONFIG=<PATH>`

```toml
version = 1

# Hosts approved for RAM-only LocalIdentity credential projection (managed interactively or edited manually)
trusted_identity_hosts = ["gpu-box"]

[defaults]
# Default agent when omitted on CLI and context
agent = "antigravity"
# Permission prompt behavior: "ask" | "accept_edits" | "plan" | "bypass"
permission_mode = "ask"
# ACP protocol preference: "auto" | "v1" | "v2"
protocol_preference = "auto"
# Credential strategy: "remote_storage" | "local_broker" | "local_identity"
auth_mode = "remote_storage"
# Execution topology: "remote" (persistent daemon) | "teleport" (local agent, remote FS/PTY)
execution_mode = "remote"
# Automatically forward newly discovered remote listening ports over Mux v3
auto_forward_ports = false
# Enable fullscreen TUI by default on interactive TTYs (override with --no-tui / --json)
tui = false
# Automatically persist local `--teleport` and `mesh` session transcripts on the main host (`~/.local/state/remote-agents/teleport-sessions/`)
teleport_save_history = true
# Optional override directory for saved `--teleport` and `mesh` transcripts (supports `~/`)
# teleport_history_dir = "~/Documents/remote-agent-transcripts"
# Maximum historical events replayed when attaching (config schema field; daemon runtime currently replays full tail unless capped)
attach_replay_limit = 500

[ssh]
# Transport backend: "openssh" | "russh"
backend = "openssh"
# OpenSSH executable name or path
binary = "ssh"
# Connection & keepalive settings
connect_timeout_secs = 15
server_alive_interval_secs = 15
server_alive_count_max = 3
# Host key policy: "yes" (strict, fail unknown) | "accept-new" (TOFU)
strict_host_key_checking = "yes"

[daemon]
# Seconds of inactivity before remote-agentsd exits (0 = stay running)
idle_timeout_secs = 0
# Prefer `systemd-run --user` when user lingering is enabled
prefer_systemd_user = true
# Timeout schema field (seconds); runtime login-shell env probe uses a fixed 5s timeout unless REMOTE_AGENTS_SKIP_ENV_PROBE=1
env_probe_timeout_secs = 5
```

---

## 3. Sticky Context & Profiles

Save a sticky working context to avoid repeating `AGENT`, `HOST`, and `PATH`:

```bash
remote-agents agent codex
remote-agents connect gpu-box
remote-agents workspace ~/repos/service

remote-agents status
remote-agents start --tui
remote-agents disconnect
```

Run isolated contexts per terminal with `REMOTE_AGENTS_PROFILE`:

```bash
export REMOTE_AGENTS_PROFILE=work
# Reads/writes ~/.local/state/remote-agents/context-work.toml
```

---

## 4. Per-Repository Configuration (`.remote-agents.toml`)

Place an optional `.remote-agents.toml` file in the root of a remote repository:

```toml
version = 1
preferred_agent = "codex"
additional_directories = ["../shared-proto", "../docs"]
allow_read_outside_workspace = false
```

| Field | Type | Default | Description |
| :--- | :--- | :--- | :--- |
| `version` | `u32` | `1` | Schema version (`1`). |
| `preferred_agent` | `string?` | `null` | Suggested default agent for this repository. |
| `additional_directories` | `string[]` | `[]` | Extra directories permitted alongside the workspace root (enforced in remote FS / `--teleport` / `mesh` path checks). |
| `allow_read_outside_workspace` | `bool` | `false` | Opt into read access outside the workspace root. |

---

## 5. Customizing Agents & Overrides (`[agents.<id>]`)

Built-in presets cover `antigravity`, `claude`, `codex`, `gemini`, `opencode`, and `goose`. Customize binaries, flags, or allowlisted env vars in `config.toml`:

```toml
[agents.codex]
command = "/home/alice/.local/bin/codex-acp"
args = []
env_allowlist = [
  "OPENAI_API_KEY",
  "CODEX_API_KEY",
  "OPENAI_BASE_URL",
  "HTTP_PROXY",
  "HTTPS_PROXY",
  "NO_PROXY",
]

[agents.custom-acp]
command = "my-custom-acp-agent"
args = ["--stdio"]
env_allowlist = ["MY_AGENT_TOKEN"]
```

Inspect resolved binaries, ACP capabilities, and auth status on any host with:

```bash
remote-agents agents --host gpu-box
```

---

## 6. Remote Daemon Binary Discovery & Auto-Upgrade

`remote-agents 2.0` ships portable **static `musl`** builds of `remote-agentsd` (`x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`) that run on any Linux server regardless of glibc version (Alpine, Debian, Ubuntu, RHEL, NixOS, HPC nodes, Raspberry Pi).

1. **Local binary resolution** (in order, matched to remote `uname -m`):
   - `REMOTE_AGENTS_DAEMON_BIN` if explicitly set.
   - Installed release bundle `<prefix>/share/remote-agents/remote-agentsd-linux-{x86_64,aarch64}` (created by `install.sh` / `install.ps1`).
   - Workspace dist bundle `target/dist/remote-agentsd-linux-{arch}` (created by `./scripts/build-dist.sh`).
   - Static musl build outputs `target/{arch}-unknown-linux-musl/{release,debug}/remote-agentsd`.
   - Sibling / ancestor `target/{release,debug}/remote-agentsd` (same-arch fallback).
2. **SHA-256 verification & gzip compressed upload**:
   - The initial SSH probe checks remote `uname -sm`, existing `~/.local/share/remote-agents/bin/remote-agentsd` SHA-256, and whether remote `gzip` is available (`GZIP`/`NOGZIP`).
   - On mismatch, `ra-ssh` compresses the daemon on the fly with `flate2` gzip, streams it atomically to `remote-agentsd-<version>-<short-sha>` (`0755`), and swaps the `remote-agentsd` symlink.
3. **Safe restart policy**:
   - If the live PID has a stale SHA-256 and `0` active sessions, `remote-agents` restarts the daemon automatically.
   - If active sessions exist (`> 0`), it preserves them and prints a reminder to run `remote-agents daemon restart --host <host> --force` when convenient.

```bash
remote-agents daemon status --host gpu-box
remote-agents daemon restart --host gpu-box --force
remote-agents daemon stop --host gpu-box
```

---

## 7. Diagnostics (`doctor`) & Environment Variables

Run `remote-agents doctor [--host HOST]` to inspect local and remote readiness:

```bash
remote-agents doctor --host gpu-box
```

`doctor` reports:
- Local `ssh -V`, active `SSH_AUTH_SOCK`, and count of discovered hosts.
- Remote `remote-agentsd` version, systemd `Linger` (`loginctl enable-linger $USER`), and `KillUserProcesses` status.
- Remote Node.js version (warning when `< 22` for npm-based adapters—not required when using `--teleport`).
- Per-agent command resolution, ACP capability version, and remote authentication status.

### Environment Variables

| Variable | Scope | Purpose |
| :--- | :--- | :--- |
| `REMOTE_AGENTS_CONFIG` | Local CLI | Override path to `config.toml`. |
| `REMOTE_AGENTS_PROFILE` | Local CLI | Separate sticky `context-<profile>.toml` file per terminal/profile. |
| `REMOTE_AGENTS_DAEMON_BIN` | Local CLI | Explicit path to `remote-agentsd` binary for SSH upload. |
| `REMOTE_AGENTS_SKIP_ENV_PROBE` | Remote Daemon | Set to `1` to skip login-shell (`$SHELL -l -i -c 'env -0'`) env probing when starting agents. |
| `REMOTE_AGENTS_REPO` | Installer (`install.sh` / `install.ps1`) | Override GitHub repository (`owner/repo`) for release downloads. |
| `REMOTE_AGENTS_VERSION` | Installer | Pin a specific release tag (default `latest`). |
| `REMOTE_AGENTS_PREFIX` | Installer | Override installation prefix (default `~/.local` on Unix, `%LOCALAPPDATA%\remote-agents` on Windows). |
