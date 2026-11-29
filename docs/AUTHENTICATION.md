# Authentication & Credential Guide

`remote-agents` supports **every standard coding-agent authentication workflow** across two explicit security models:

- **Model A (`remote_storage`, default)**: Agents authenticate on the remote host using subscription OAuth (`auth login`), remote environment variables, or existing remote credential files.
- **Model B (`local_broker`, `--auth-mode=local-broker`)**: API keys are stored strictly in your **local OS keyring** (`remote-agents secret set`) and never written to remote disk or environment variables; remote API traffic is proxied over SSH `Mux v3` through an SSRF-hardened loopback broker.

---

## Authentication Methods Comparison

| Method | Model | Where Credentials Live | Best For |
| :--- | :--- | :--- | :--- |
| **SSH-Tunneled Browser OAuth (`-L 1455`)** | Model A | Remote host (`~/.codex/auth.json`, etc.) | ChatGPT/Codex Pro/Plus subscriptions from a desktop machine. |
| **Headless Device-Code / TTY OAuth** | Model A | Remote host credential file | Headless SSH jump sessions, CI/bastions without localhost browser forwarding. |
| **Remote Environment Variables** | Model A | Remote login shell / service env | Remote servers already configured with `OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, etc. |
| **Pre-existing Remote Credential Files** | Model A | `~/.claude/.credentials.json`, `~/.gemini/oauth_creds.json`, etc. | Machines where you previously ran `claude`, `codex`, `agy`, or `gemini` interactively. |
| **Local OS Keyring + Loopback Broker** | Model B | Local OS Keyring only (`Secret Service` / `Keychain` / `Credential Manager`) | Shared/untrusted remote hosts where API keys must never touch remote disk. |

---

## Model A: Remote Host Authentication (Default)

Use `remote-agents auth status [HOST]` to inspect whether each agent on a remote host is currently authenticated:

```bash
remote-agents auth status gpu-box
```

### Method A1: Interactive OAuth Login (`auth login`)

Trigger interactive authentication for any agent explicitly, or accept the automatic re-auth prompt whenever an agent returns `Authentication required` or `refresh token was revoked`:

```bash
# Authenticate using positional [AGENT] [HOST] (or omit to use active context)
remote-agents auth login codex gpu-box

# Explicitly request headless device-code login for Codex
remote-agents auth login codex gpu-box --method device-code
```

#### Automated Browser OAuth Tunnel (`-L 127.0.0.1:1455`) for Codex

Standard `codex login` runs a temporary HTTP callback listener on `127.0.0.1:1455/auth/callback` on the remote machine. `remote-agents` automates this cleanly:

1. **Desktop check + port probe**: When authenticating `codex`, `remote-agents` checks if a local GUI session exists (`DISPLAY` or `WAYLAND_DISPLAY` on Linux, or macOS/Windows desktop) and if local port `1455` is unbound.
2. **Scoped SSH forward**: If available (and `--method device-code` was not forced), `remote-agents` opens an interactive PTY SSH session with:
   ```text
   -t -o ExitOnForwardFailure=no -L 127.0.0.1:1455:127.0.0.1:1455
   ```
   and executes `codex login`.
3. **Browser callback**: Open the printed authorization URL in your local browser; the redirect to `http://127.0.0.1:1455/auth/callback` seamlessly routes across SSH to the remote `codex login` listener and writes remote credentials without `scp` or manual SSH tunnels.
4. **Automatic `--device-auth` fallback**: When running headless (no `DISPLAY`/`WAYLAND_DISPLAY` over nested SSH, local port `1455` already in use, or `--method device-code`), `remote-agents` automatically runs `codex login --device-auth` so you can authenticate using a one-time code from any browser.

#### Remote Agent Binary Auto-Discovery (`_npx` & Adapters)

When executing `auth login` over SSH, agents installed only inside `npx` caches are still discovered automatically. `remote-agents` locates login binaries in order across:

1. Remote `$PATH`
2. `~/.local/share/remote-agents/agents/<id>/node_modules/.bin`
3. `~/.local/bin`
4. `~/.npm/_npx/*/node_modules/.bin`
5. Fallback `npx -y <package>` execution when supported (e.g., `@google/gemini-cli`)

> Note: Many ACP wrappers (`codex-acp`, `claude-agent-acp`) do not expose a login subcommand themselves; `remote-agents auth login` automatically invokes the upstream CLI command (`codex`, `claude`, `agy`, `gemini`, `opencode`, `goose`).

| Agent | Upstream Login Binary & Args |
| :--- | :--- |
| `codex` | `codex login` (with `-L 1455` when desktop + free port) or `codex login --device-auth` |
| `claude` | `claude auth login` |
| `antigravity` | `agy acp --login` |
| `gemini` | `gemini` (or `npx -y @google/gemini-cli`) |
| `opencode` | `opencode auth login` |
| `goose` | `goose configure` |

---

### Method A2: Remote Environment Variables (Allowlisted)

Because `remote-agentsd` often launches via `systemd --user` or non-interactive SSH without shell RC files loaded, it runs a bounded login-shell probe (`$SHELL -l -i -c 'env -0'`, controlled by `daemon.env_probe_timeout_secs = 5` and disabled via `REMOTE_AGENTS_SKIP_ENV_PROBE=1`) and passes **only** variables matching the agent's `env_allowlist` plus `NO_BROWSER=1`:

| Agent | Allowlisted Credential & API Env Vars |
| :--- | :--- |
| `antigravity` | `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_GEMINI_BASE_URL` |
| `claude` | `ANTHROPIC_API_KEY`, `ANTHROPIC_AUTH_TOKEN`, `CLAUDE_CODE_OAUTH_TOKEN`, `CLAUDE_CODE_USE_BEDROCK`, `CLAUDE_CODE_USE_VERTEX`, `ANTHROPIC_BASE_URL` |
| `codex` | `OPENAI_API_KEY`, `CODEX_API_KEY`, `OPENAI_BASE_URL` |
| `gemini` | `GEMINI_API_KEY`, `GOOGLE_API_KEY`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_APPLICATION_CREDENTIALS`, `GOOGLE_GEMINI_BASE_URL` |
| `opencode` | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `OPENROUTER_API_KEY`, `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL` |
| `goose` | `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GOOGLE_API_KEY`, `OPENAI_BASE_URL`, `ANTHROPIC_BASE_URL` |

All agents also allow `HTTP_PROXY`, `HTTPS_PROXY`, `NO_PROXY`, `ALL_PROXY` (and lowercase equivalents). Add custom variables via `[agents.<id>].env_allowlist` in [config.toml](CONFIGURATION.md#5-customizing-agents--overrides-agentsid).

---

### Method A3: Remote Credential Files & Logout

`remote-agentsd` recognizes existing OAuth/credential files on the remote host:

| Agent | Remote Credential Paths Checked |
| :--- | :--- |
| `codex` | `~/.codex/auth.json` |
| `claude` | `~/.claude/.credentials.json`, `~/.claude.json` |
| `gemini` | `~/.gemini/oauth_creds.json`, `~/.config/gcloud/application_default_credentials.json` |
| `antigravity` | `~/.config/agy/auth.json`, `~/.gemini/antigravity/auth.json` |
| `opencode` | `~/.local/share/opencode/auth.json` |
| `goose` | `~/.config/goose/secrets.yaml` |

To revoke remote credentials for an agent:

```bash
remote-agents auth logout codex gpu-box
```

`auth logout` invokes the upstream logout CLI where supported (`codex logout`, `claude auth logout`) and removes known local/home credential files for that agent on the remote host.

---

## Model B: Local OS Keyring Credential Broker (`local-broker`)

Use **Model B** when you want to supply API keys **without storing secrets on the remote SSH host**.

### 1. Store Your API Key Locally

Keys are stored in your local OS keyring (`KEYRING_SERVICE = "remote-agents"`) via hidden TTY prompt (`rpassword`) or piped stdin (never command-line arguments):

```bash
# Interactive hidden prompt
remote-agents secret set openai

# Or pipe from a password manager / file without leaving shell history
op read "op://Private/OpenAI/credential" | remote-agents secret set openai

# Verify configured providers (prints presence only, never secret material)
remote-agents secret status

# Delete a stored key
remote-agents secret delete openai
```

You can also inspect or store keys inside an active `--tui` session using `/secret` (which invokes the same keyring vault).

### Provider Aliases & Upstream Injection Mappings

| Keyring Input (`set` / `delete`) | Canonical Provider | Injected Remote Env Vars (Loopback Proxy + Ephemeral Token) | Enforced Upstream HTTPS Base |
| :--- | :--- | :--- | :--- |
| `openai` / `codex` | `openai` | `OPENAI_API_KEY`, `OPENAI_BASE_URL` | `https://api.openai.com` |
| `anthropic` / `claude` | `anthropic` | `ANTHROPIC_API_KEY`, `ANTHROPIC_BASE_URL` | `https://api.anthropic.com` |
| `gemini` / `antigravity` / `agy` | `gemini` | `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL` | `https://generativelanguage.googleapis.com` |

### 2. Run a Session with `--auth-mode=local-broker`

```bash
remote-agents --tui run codex gpu-box ~/repos/app --auth-mode=local-broker
```

Or make Model B the default in `~/.config/remote-agents/config.toml`:

```toml
[defaults]
auth_mode = "local_broker"
```

### How Model B Works Under the Hood

1. Local CLI reads the real API key from `OsKeyringVault` (memory-held locally).
2. `remote-agentsd` binds an ephemeral loopback listener on `127.0.0.1:0` on the remote host and starts the agent process with `<PROVIDER>_BASE_URL=http://127.0.0.1:<port>` and an ephemeral placeholder token (`ra-ephemeral-...`).
3. Requests sent by the remote agent traverse the reverse `Mux v3` even channel (`DaemonBroker`) back to `ra-broker` on your workstation.
4. `ra-broker` enforces `UpstreamPolicy::ProductionStrict` (HTTPS only, public DNS/IP validation blocking RFC1918/loopback/metadata IPs, `redirect::Policy::none()`), strips the placeholder token, injects the real API key, and forwards the request directly from your local machine.

> **When to use Model A vs. Model B**: Use **Model A** (`remote_storage`) for ChatGPT/Claude/Gemini subscription OAuth logins, Bedrock/Vertex IAM roles, or existing remote env vars. Use **Model B** (`local_broker`) when authenticating via raw provider API keys (`OPENAI_API_KEY`, `ANTHROPIC_API_KEY`, `GEMINI_API_KEY`) on untrusted or multi-tenant remote machines.

---

## Troubleshooting Authentication

| Symptom | Likely Cause & Fix |
| :--- | :--- |
| `Codex` prompts `refresh token was revoked` or `Authentication required` | Run `remote-agents auth login codex <host>` (or accept the interactive prompt in `run`/`start`). Wait for browser OAuth (`-L 1455`) or `--device-auth` completion. |
| Browser OAuth opens URL but callback fails to connect to `127.0.0.1:1455` | Ensure local port `1455` is free and SSH config/sshd permits local loopback forwarding, or retry with `--method device-code`. |
| `auth status` shows unauthenticated even though shell `~/.bashrc` exports API keys | Ensure keys are exported in your login profile (`~/.bash_profile` / `~/.profile`) or `env_allowlist` includes custom names, and `REMOTE_AGENTS_SKIP_ENV_PROBE` is not disabling login env probing. |
| `Model B` fails saying key missing in keyring | Run `remote-agents secret status` locally and ensure your Linux desktop session has an unlocked Secret Service daemon (e.g., `gnome-keyring` or `kwallet`), macOS Keychain, or Windows Credential Manager. |
| Headless Linux server lacks keyring for Model B | Use **Model A** (`auth login` / `--method device-code` / remote env vars) on headless jump hosts running `remote-agents`. |
