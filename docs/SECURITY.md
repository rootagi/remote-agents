# Security Model

`remote-agents` is built for untrusted networks and remote developer workstations where minimizing credential blast radius and resisting terminal/daemon tampering are primary requirements.

---

## 1. Transport & Host Boundary

- **Zero persistent port forwarding during sessions**: All session RPC, file staging, and Model B API brokerage multiplex over OpenSSH stdio (`Mux v3`). No daemon TCP port is bound on localhost or the remote host during sessions (`AllowTcpForwarding no` is compatible with normal session execution).
- **Scoped, user-initiated OAuth forwarding**: Only when the user explicitly triggers interactive Codex OAuth (`remote-agents auth login codex <host>` or confirms the re-auth prompt in a local desktop session) does the CLI open a transient SSH local forward (`-L 127.0.0.1:1455:127.0.0.1:1455` with `-o ExitOnForwardFailure=no`) to receive the localhost callback on the remote CLI. If port `1455` is busy, headless, or disallowed, login automatically falls back to `codex login --device-auth`.
- **Hardened OpenSSH invocation**:
  - `BatchMode=yes` prevents silent hangs on unexpected SSH prompts during background RPC/probe calls.
  - `ControlMaster=no`, `ControlPath=none`, `RemoteCommand=none`, `ForwardAgent=no`, and `ForwardX11=no` prevent hijacked/stale control sockets, unexpected remote commands, and SSH agent/X11 exposure.
  - `StrictHostKeyChecking` defaults to `yes` (configurable to `accept-new` in `[ssh]`, never disabled).

---

## 2. Credential Isolation (Model A vs. Model B)

See [docs/AUTHENTICATION.md](AUTHENTICATION.md) for setup details.

- **Model A (`remote_storage`, default)**: Agents read their own remote OAuth tokens (`~/.codex/auth.json`, `~/.claude/.credentials.json`, etc.) or explicitly allowlisted environment variables on the SSH host. No local secrets are stored in `remote-agents` or transmitted over the wire.
- **Model B (`local-broker`, `--auth-mode=local-broker`)**: Raw API keys stay exclusively in the local OS keyring (`OsKeyringVault`: Linux Secret Service, macOS Keychain, Windows Credential Manager) under service `remote-agents`.
  - Secrets are prompted interactively via hidden TTY input (`rpassword`) or piped stdin—never passed as CLI arguments where they would leak into shell history or `ps`.
  - When a remote Model B session starts, `remote-agentsd` starts a loopback-only HTTP proxy bound to `127.0.0.1:0`, injects a per-session ephemeral placeholder token (`ra-ephemeral-...`) into the agent child environment, and forwards HTTPS API traffic over `Mux v3` even channels (`DaemonBroker`) to the local `ra-broker`.
  - **SSRF enforcement (`UpstreamPolicy::ProductionStrict`)**: `ra-broker` strips placeholder headers, verifies that requests target configured HTTPS provider origins only, resolves DNS upfront, rejects non-public/RFC1918/link-local/loopback/CGNAT/ULA IPs, disables HTTP redirects (`redirect::Policy::none()`), and injects the real API key solely inside the final TLS request.

---

## 3. Remote Daemon & Filesystem Confinement

- **Unix socket authentication (`0600` + `SO_PEERCRED`)**: `remote-agentsd` binds its control socket inside a `0700` user runtime/state directory, applies `0600` permissions, and verifies peer UID via `SO_PEERCRED` (`uid == getuid()`).
- **Private local config/state permissions**: Local configuration (`config.toml`) and context (`context*.toml`) files are created inside `0700` directories with `0600` file permissions where supported.
- **Child environment hygiene**: `supervisor.rs` constructs agent environments strictly from core POSIX variables plus per-agent `env_allowlist` keys (and optional login-shell probe unless `REMOTE_AGENTS_SKIP_ENV_PROBE` is set), and explicitly exports `NO_BROWSER=1` so remote headless agents do not hang waiting for a GUI browser outside user-initiated `auth login`.
- **Workspace & Attachment Limits**:
  - Staging attachments from local `--attach` paths restricts filenames, enforces size limits (**10 MiB** max per `ClientData` stream), and confines staged uploads inside session-scoped temporary directories.
  - Worktree helpers validate repository roots and target paths against workspace canonical prefixes to resist path traversal (`../` escapes).

---

## 4. Terminal & Audit Log Hygiene

- **ANSI / ECMA-48 & BiDi sanitization**: Untrusted output from remote agents, hostnames, and session banners passes through terminal sanitization before rendering so remote output cannot spoof titles, forge clipboard/cursor control sequences, or abuse bidirectional Unicode overrides (`U+202A`–`U+202E`, `U+2066`–`U+2069`).
- **Clipboard write scoping**: Copy-on-select in `ra-tui` transmits sanitized plain text to the local OS clipboard / X11 `PRIMARY` / `OSC 52` only on explicit user drag/key selection.
- **Audit logging with secret redaction**: `remote-agentsd` records structured lifecycle events (session start/stop, takeover, permission approvals) to `audit.jsonl`. `ra-proto` redaction guards mask tokens, Bearer headers, and query/API credentials in logs and `Debug` output.
