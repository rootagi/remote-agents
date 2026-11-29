# Configuration & Host Setup Guide

`remote-agents` works out of the box with existing OpenSSH configurations and supports layered TOML configuration, sticky context profiles, per-repository settings, and automated remote daemon deployment.

---

## 1. Host Configuration & Discovery

Hosts can be configured through standard OpenSSH files, explicit TOML entries, CLI commands, or ad-hoc `user@host` strings.

### Option A: Automatic `~/.ssh/config` Discovery (Zero Config)

On startup and during `remote-agents hosts`, `ra-ssh` parses `~/.ssh/config` (and `/etc/ssh/ssh_config` via `ssh -G`):

- Concrete `Host` aliases are automatically discovered (wildcard/negated patterns containing `*`, `?`, or `!` are skipped).
- Full connection attributes (`Hostname`, `User`, `Port`, `IdentityFile`, `ProxyJump`, `StrictHostKeyChecking`) are resolved by invoking `ssh -G` against the target destination.
- Because `remote-agents` delegates transport to OpenSSH (`backend = "openssh"`), existing bastion configs (`ProxyJump`), custom SSH keys, and `ssh-agent` (`SSH_AUTH_SOCK`) identities work immediately.

Example `~/.ssh/config`:

```sshconfig
Host local-quest
    HostName 127.0.0.1
    Port 3333
    User quest
    IdentityFile ~/.ssh/id_ed25519

Host gpu-prod
    HostName 10.24.8.15
    User alice
    ProxyJump bastion.example.com
    IdentityFile ~/.ssh/work_ed25519
```

### Option B: Manage Hosts via CLI (`remote-agents host add`)

Use `remote-agents host add` to save a host alias—and optionally a default remote workspace—into `~/.config/remote-agents/config.toml`:

```bash
# Register a host alias with custom port, key, and default workspace
remote-agents host add gpu-box alice@10.0.0.42 \
  --port 2222 \
  --identity-file ~/.ssh/id_ed25519 \
  --workspace ~/repos/service

# Inspect all discovered and explicitly configured hosts
remote-agents hosts

# Remove an explicit alias (does not modify ~/.ssh/config)
remote-agents host remove gpu-box
```

`remote-agents hosts` marks each alias by source (`ssh_config`, `remote_agents_config`, or `both` when an alias in `~/.config/remote-agents/config.toml` supplements `~/.ssh/config`).

### Option C: Explicit `[hosts.<alias>]` in `config.toml`

Add or edit `[hosts.<alias>]` directly in `~/.config/remote-agents/config.toml`:

```toml
[hosts.gpu-box]
destination = "alice@10.0.0.42"
port = 2222
identity_file = "~/.ssh/id_ed25519"
default_workspace = "/home/alice/repos/service"
```

When an explicit `[hosts.<alias>]` entry exists, its `destination`, `port`, and `identity_file` take precedence and are passed to `ssh -G` to merge remaining SSH options.

### Host Target & Precedence Rules (`run`)

`remote-agents run [AGENT] [HOST] [PATH]` resolves targets in this order:

1. **Positional arguments**: `run codex gpu-box ~/repos/app`
2. **Saved context** (`context.toml`): `agent`, `host`, and `workspace` set via `remote-agents agent|connect|workspace`
3. **`[hosts.<alias>].default_workspace`**: Fallback workspace if no `[PATH]` or sticky workspace is set
4. **`[defaults].agent`**: Default fallback agent (`"antigravity"`)

> Note: When passing a partial positional invocation (for example `remote-agents run codex` or `remote-agents run gpu-box`), host vs. agent resolution checks configured/discovered hosts and built-in agent aliases to disambiguate cleanly.

---

## 2. Global Configuration (`config.toml`)

- **Default path**: `$XDG_CONFIG_HOME/remote-agents/config.toml` (typically `~/.config/remote-agents/config.toml`)
- **Override path**: `--config <PATH>` or `REMOTE_AGENTS_CONFIG=<PATH>`

```toml
[defaults]
# Default agent when omitted on CLI and context
agent = "antigravity"
# Permission prompt behavior: "ask" | "auto_accept_edits" | "bypass"
permission_mode = "ask"
# Driver selection: "auto" | "acp_only" | "native_codex_fallback"
protocol_preference = "auto"
# Credential strategy: "remote_storage" | "local_broker"
auth_mode = "remote_storage"
# Maximum historical events replayed when attaching to an existing session
attach_replay_limit = 500

[ssh]
# Transport backend: "openssh" | "auto" | "russh"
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
# Timeout (seconds) for probing the user's remote login shell PATH/env
env_probe_timeout_secs = 5
```

---

## 3. Sticky Context & Profiles

To avoid repeating `AGENT`, `HOST`, and `PATH` on every command, save a sticky working context:

```bash
remote-agents agent codex
remote-agents connect gpu-box
remote-agents workspace ~/repos/service

# Inspect current context and live daemon status
remote-agents status

# Start a session using the sticky context
remote-agents start --tui

# Clear sticky context
remote-agents disconnect
```

To run multiple isolated contexts concurrently (for example, `work` vs. `personal` terminals), set `REMOTE_AGENTS_PROFILE`:

```bash
export REMOTE_AGENTS_PROFILE=work
# Reads/writes ~/.local/state/remote-agents/context-work.toml
```

Without `REMOTE_AGENTS_PROFILE`, context state is stored in `~/.local/state/remote-agents/context.toml` (`0600` permissions inside a `0700` directory).

---

## 4. Per-Repository Configuration (`.remote-agents.toml`)

Place an optional `.remote-agents.toml` file in the root of a remote repository to set workspace defaults:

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
| `additional_directories` | `string[]` | `[]` | Extra directories to expose alongside the workspace root. |
| `allow_read_outside_workspace` | `bool` | `false` | Whether the project opts into read access outside the workspace root. |

---

## 5. Customizing Agents & Overrides (`[agents.<id>]`)

Built-in presets cover `antigravity`, `claude`, `codex`, `gemini`, `opencode`, and `goose`. You can customize any agent's binary command, flags, or allowlisted remote environment variables in `config.toml`:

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

You can also inspect resolved binaries, ACP protocol versions, and remote auth status at any time with:

```bash
remote-agents agents gpu-box
```

---

## 6. Remote Daemon Binary Discovery & Auto-Upgrade

`remote-agents` manages `remote-agentsd` on every SSH host automatically:

1. **Local binary resolution**:
   - Uses `REMOTE_AGENTS_DAEMON_BIN` if set.
   - Otherwise searches sibling directories of the running `remote-agents` binary and ancestor `target/release/remote-agentsd` / `target/debug/remote-agentsd` paths automatically.
2. **SHA-256 verification**:
   - Compares the SHA-256 digest of the local `remote-agentsd` binary against `~/.local/share/remote-agents/bin/remote-agentsd` on the remote host inside the initial SSH probe.
   - On mismatch, atomically uploads `remote-agentsd-<version>-<short-sha>` and swaps the `remote-agentsd` symlink.
3. **Automatic idle restart vs. active session protection**:
   - Running processes expose their startup `binary_sha256` in `DaemonStatus` (plus `/proc/<pid>/exe` inspection).
   - If the running PID uses an older binary and **`0` active sessions** are running, `remote-agents` automatically restarts `remote-agentsd` on connect.
   - If active sessions exist (`> 0`), it preserves them and warns you so you can upgrade on demand:

```bash
remote-agents daemon status gpu-box
remote-agents daemon restart --force gpu-box
remote-agents daemon stop gpu-box
```

---

## 7. Host Environment Diagnostics (`doctor`) & Environment Variables

Run `remote-agents doctor [HOST]` before debugging connectivity or npm-based adapters:

```bash
remote-agents doctor gpu-box
```

`doctor` reports:
- Local `ssh -V` version, active `SSH_AUTH_SOCK`, and count of discovered hosts.
- Remote `remote-agentsd` version, systemd `Linger` (`loginctl enable-linger $USER`), and `KillUserProcesses` status (warning if background sessions may be killed on SSH exit).
- Remote Node.js version (warning when `< 22`, which is required by npm adapters such as `@agentclientprotocol/codex-acp` and `@google/gemini-cli`).
- Per-agent command resolution, ACP protocol capability version, and remote authentication status.

### Client & Daemon Environment Variables

| Variable | Scope | Purpose |
| :--- | :--- | :--- |
| `REMOTE_AGENTS_CONFIG` | Local CLI | Override path to `config.toml`. |
| `REMOTE_AGENTS_PROFILE` | Local CLI | Separate sticky `context-<profile>.toml` file per terminal/profile. |
| `REMOTE_AGENTS_DAEMON_BIN` | Local CLI | Explicit path to `remote-agentsd` binary for SSH upload. |
| `REMOTE_AGENTS_SKIP_ENV_PROBE` | Remote Daemon | Set to `1` to skip login-shell (`$SHELL -l -i -c 'env -0'`) env probing when starting agents. |
