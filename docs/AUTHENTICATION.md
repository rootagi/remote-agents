# Authentication & Credential Guide

`remote-agents 2.0` eliminates the "log in again on every server" tax while supporting every coding-agent authentication workflow across **4 modes**:

1. **Teleported Mode (`--teleport`)**: Runs your **local** agent binary with your **local** login and internet connection against remote files and shells over `Mux v3`—zero remote login, zero remote install, works on airgapped servers.
2. **`LocalIdentity` (`--auth-mode=local-identity`)**: Persistent remote turns powered by your **main computer's existing OAuth/API credentials**, projected into remote kernel RAM (`tmpfs`) with bidirectional OAuth refresh-token sync and zero-trace cleanup.
3. **Model A (`--auth-mode=remote-storage`)**: Traditional remote-host OAuth (`auth login`), allowlisted environment variables, or existing remote credential files.
4. **Model B (`--auth-mode=local-broker`)**: Raw provider API keys stored exclusively in your **local OS keyring** (`remote-agents secret set`), never touching remote disk or remote RAM; proxied through an SSRF-hardened local loopback broker over `Mux v3`.

---

## Mode Comparison

| Mode | Where Agent Runs | Where Credentials Live | Remote Disk Writes | Survives Laptop Sleep? | Best For |
| :--- | :--- | :--- | :--- | :--- | :--- |
| **`--teleport`** | Main computer | Main computer only | None | No | Airgapped/minimal servers, zero remote install, untrusted hosts |
| **`LocalIdentity`** (`local_identity`) | Remote `remote-agentsd` | Main computer + remote kernel RAM (`tmpfs`) | **None** | **Yes** | Daily persistent work on trusted servers using ChatGPT/Claude/Gemini/Antigravity subscriptions without remote `auth login` |
| **Model A** (`remote_storage`) | Remote `remote-agentsd` | Remote host (`~/.codex`, `~/.claude`, env) | Managed by remote CLI | **Yes** | Servers already logged in or using IAM/Bedrock/Vertex |
| **Model B** (`local_broker`) | Remote `remote-agentsd` | Local OS Keyring only | None | **Yes** (while attached) | Raw API keys (`OPENAI_API_KEY`, etc.) on untrusted/shared servers |

---

## 1. Zero-Remote-Login with `LocalIdentity` (`--auth-mode=local-identity`)

When you run a persistent session against a remote host where the agent is not yet logged in, `remote-agents` automatically discovers your local credentials and offers to project them into remote RAM (or you can request it explicitly):

```bash
remote-agents --tui run codex gpu-box ~/repos/app --auth-mode=local-identity
```

Or make `local_identity` the default in `~/.config/remote-agents/config.toml`:

```toml
[defaults]
auth_mode = "local_identity"
```

### Local Credential Discovery (`ra-config::local_identity`)

| Agent | Local Credential Sources Checked |
| :--- | :--- |
| `codex` | `$CODEX_HOME/auth.json` (default `~/.codex/auth.json`), `CODEX_API_KEY`, `OPENAI_API_KEY` |
| `claude` | `$CLAUDE_CONFIG_DIR/.credentials.json` (default `~/.claude/.credentials.json`), macOS Keychain (`Claude Code-credentials`), `~/.claude.json`, `CLAUDE_CODE_OAUTH_TOKEN`, `ANTHROPIC_AUTH_TOKEN`, `ANTHROPIC_API_KEY` |
| `gemini` | `~/.gemini/oauth_creds.json`, `GEMINI_API_KEY`, `GOOGLE_API_KEY` |
| `antigravity` | `~/.config/agy/auth.json`, `~/.gemini/antigravity/auth.json`, `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL` |
| `opencode` | `$XDG_DATA_HOME/opencode/auth.json` (default `~/.local/share/opencode/auth.json`), `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` (prompting skipped when using free models since `login_optional = true`) |
| `goose` | `~/.config/goose/secrets.yaml`, `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GOOGLE_API_KEY` |

### How `LocalIdentity` Protects Both Disk and OAuth Tokens

1. **One-time per-host consent**: On first connect to `<host>`, `remote-agents` prompts for confirmation before sharing your local login and records approved hosts in `trusted_identity_hosts` inside `config.toml`.
2. **Kernel RAM-only projection (`statfs`)**: `remote-agentsd` creates a `0700` session directory under `/run/user/<uid>/remote-agents/ephemeral-auth/<session_id>` (or `/dev/shm`), verifies `TMPFS_MAGIC`/`RAMFS_MAGIC` via `statfs`, writes `0600` credential files, and isolates child env vars (such as `CODEX_HOME`).
3. **Bidirectional OAuth refresh-token sync**: Single-use rotating refresh tokens (such as OpenAI/ChatGPT OAuth) would break your laptop's `~/.codex/auth.json` if refreshed remotely and discarded. `remote-agentsd` watches projected files every 500 ms via SHA-256 hash and emits a live-only `NormalizedSessionEvent::IdentityBundleRefreshed` frame so `ra-cli` atomically updates your laptop's local auth file.
4. **Zero-trace cleanup**: On session stop or daemon shutdown, `remote-agentsd` overwrites projected bytes with zeroes and unlinks the `tmpfs` directory.

---

## 2. Zero-Remote-Login & Zero-Remote-Install with `--teleport`

If the remote server has **no Node.js, no agent CLIs, no outbound internet, or is untrusted**, run in Teleported mode:

```bash
remote-agents --tui run --teleport claude airgapped-box /srv/app
```

- Your local `claude` / `codex` / `gemini` / `agy` / `opencode` / `goose` binary executes on your main computer using your existing local login and internet connection.
- Only the static `musl` `remote-agentsd` binary is auto-uploaded (gzip-compressed) over SSH.
- All file reads, edits, searches, git diffs, and PTY shell commands run natively on the remote server over `Mux v3`.

---

## 3. Model A: Remote Host Authentication (`remote_storage`)

Use `remote-agents auth status [--host HOST] [--agent AGENT]` to inspect whether each agent on a remote host is authenticated:

```bash
remote-agents auth status --host gpu-box
```

### Interactive OAuth Login (`auth login`) & One-Key Install

Trigger interactive authentication for any agent explicitly, or accept the automatic re-auth / one-key remote install prompt when starting a session:

```bash
# Authenticate using positional [AGENT] [HOST] (or `--agent` / `--host`, or omit to use active context)
remote-agents auth login codex gpu-box
```

#### Automated Browser OAuth Tunnel (`-L 127.0.0.1:1455`) for Codex

1. **Desktop check + port probe**: `remote-agents` checks for a local desktop session (requiring `SSH_CONNECTION` to be unset on Linux, plus `DISPLAY`/`WAYLAND_DISPLAY`, or macOS/Windows desktop) and checks whether local port `1455` is free.
2. **Scoped SSH forward**: Opens an interactive PTY SSH session with `-t -o ExitOnForwardFailure=no -L 127.0.0.1:1455:127.0.0.1:1455` and runs `codex login`.
3. **Automatic `--device-auth` fallback**: When running headless, nested over SSH (`SSH_CONNECTION` set), or when local port `1455` is busy, automatically falls back to `codex login --device-auth`.

#### Remote Agent Binary Auto-Discovery (`_npx` & Adapters)

`auth login` discovers upstream login CLIs across remote `$PATH`, `~/.local/share/remote-agents/agents/<id>/node_modules/.bin`, `~/.local/bin`, `~/.npm/_npx/*/node_modules/.bin`, and `npx -y <package>` fallbacks:

| Agent | Upstream Login Binary & Args | Login Optional? |
| :--- | :--- | :--- |
| `codex` | `codex login` (with `-L 1455`) or `codex login --device-auth` | No |
| `claude` | `claude auth login` | No |
| `antigravity` | `agy acp --login` | No |
| `gemini` | `gemini` (or `npx -y @google/gemini-cli`) | No |
| `opencode` | `opencode auth login` | **Yes** (works with free/no-login models) |
| `goose` | `goose configure` | No |

### Remote Environment Variables (Allowlisted)

`remote-agentsd` runs a bounded login-shell probe (`$SHELL -l -i -c 'env -0'`, 5-second timeout; disable with `REMOTE_AGENTS_SKIP_ENV_PROBE=1`) and passes only base runtime variables plus keys in the agent's `env_allowlist` and `NO_BROWSER=1`:

| Agent | Allowlisted Credential & Config Env Vars |
| :--- | :--- |
| `antigravity` | `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL`, `AGY_ADC_AUTH` |
| `claude` | `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN` |
| `codex` | `CODEX_API_KEY`, `OPENAI_API_KEY`, `CODEX_PATH`, `NO_BROWSER` |
| `gemini` | `GEMINI_API_KEY`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION` |
| `opencode` | `OPENAI_API_KEY`, `ANTHROPIC_API_KEY` |
| `goose` | `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GOOGLE_API_KEY` |

All agents also allow `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY` (and lowercase equivalents), plus `SSL_CERT_FILE`, `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `LANG`, `LC_ALL`, `TERM`, `XDG_*`, and `DBUS_SESSION_BUS_ADDRESS`. Add custom variables via `[agents.<id>].env_allowlist` in [CONFIGURATION.md](CONFIGURATION.md#5-customizing-agents--overrides-agentsid).

### Remote Credential Files & Logout

| Agent | Remote Credential Paths Checked |
| :--- | :--- |
| `codex` | `~/.codex/auth.json` |
| `claude` | `~/.claude/.credentials.json`, `~/.claude.json` |
| `gemini` | `~/.gemini/oauth_creds.json`, `~/.config/gcloud/application_default_credentials.json` |
| `antigravity` | `~/.config/agy/auth.json`, `~/.gemini/antigravity/auth.json` |
| `opencode` | `~/.local/share/opencode/auth.json` |
| `goose` | `~/.config/goose/secrets.yaml` |

Revoke remote credentials with:

```bash
remote-agents auth logout --agent codex --host gpu-box
```

---

## 4. Model B: Local OS Keyring Credential Broker (`--auth-mode=local-broker`)

Use **Model B** when supplying raw provider API keys on untrusted hosts without ever sending the key to the remote machine:

```bash
# Store key via hidden TTY prompt (or pipe from a password manager)
remote-agents secret set openai
op read "op://Private/OpenAI/credential" | remote-agents secret set openai

# Check presence (never prints secret bytes) or delete
remote-agents secret status
remote-agents secret delete openai

# Launch a session using the local broker
remote-agents --tui run codex gpu-box ~/repos/app --auth-mode=local-broker
```

| Keyring Input | Canonical Provider | Injected Remote Env Vars | Enforced Upstream HTTPS Base |
| :--- | :--- | :--- | :--- |
| `openai` / `codex` | `openai` | `OPENAI_API_KEY`, `OPENAI_BASE_URL` | `https://api.openai.com` |
| `anthropic` / `claude` | `anthropic` | `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` |
| `gemini` / `antigravity` / `agy` | `gemini` | `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL` | `https://generativelanguage.googleapis.com` |

Requests from the remote agent go to an ephemeral `127.0.0.1:0` proxy on the remote host, traverse a reverse `Mux v3` channel (`DaemonBroker`) to `LocalHttpBroker` on your laptop, pass `UpstreamPolicy::ProductionStrict` SSRF checks (HTTPS-only, public IP DNS validation, no redirects), and have the real API key injected only on the final TLS request.

---

## Troubleshooting Authentication

| Symptom | Likely Cause & Fix |
| :--- | :--- |
| `LocalIdentity` says remote `tmpfs` unavailable | Remote host lacks a `tmpfs`/`ramfs` mount at `/run/user/<uid>` and `/dev/shm`. Use `--teleport` or `--auth-mode=local-broker` instead (disk fallback is intentionally refused). |
| `Codex` prompts `refresh token was revoked` | Run `remote-agents auth login codex <host>` (or re-login locally and let `LocalIdentity` sync automatically). |
| Browser OAuth callback fails on `127.0.0.1:1455` | Ensure local port `1455` is free and sshd permits loopback forwarding, or run headless (`SSH_CONNECTION` / unset `DISPLAY`) to trigger `--device-auth` automatically. |
| `Model B` fails saying key missing in keyring | Run `remote-agents secret status` locally and ensure your OS keyring (Secret Service / Keychain / Credential Manager) is unlocked. |
| `opencode` prompts for login even with free models | `opencode` is marked `login_optional = true` in 2.0—upgrade `remote-agentsd` (`remote-agents daemon restart --host gpu-box`) so the updated catalog is active. |
