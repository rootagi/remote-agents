# Security Model

`remote-agents 2.0` is built for untrusted networks, shared or locked-down servers, and multi-host workflows where minimizing credential blast radius and resisting terminal/daemon tampering are primary requirements.

---

## 1. Transport & Host Boundary

- **Zero SSH port forwarding during sessions**: Session RPCs, file/image uploads, `--teleport`/`mesh` remote FS & PTY streams, Model B API brokerage, and `/open` / `forward` TCP tunnels all multiplex over OpenSSH stdio (`Mux v3`). No remote listening port is opened on the SSH host (`AllowTcpForwarding no` is fully supported).
- **Scoped, user-initiated OAuth forwarding**: Only when the user explicitly triggers interactive remote Codex OAuth (`remote-agents auth login codex <host>`) from a local desktop session (verified via `SSH_CONNECTION` absence) does the CLI open a transient SSH local forward (`-L 127.0.0.1:1455:127.0.0.1:1455` with `-o ExitOnForwardFailure=no`). If port `1455` is busy, headless, or disallowed, login automatically falls back to `codex login --device-auth`.
- **Hardened OpenSSH invocation**:
  - `BatchMode=yes` prevents silent hangs on unexpected SSH prompts during background RPC/probe calls.
  - `ControlMaster=no`, `ControlPath=none`, `RemoteCommand=none`, `ForwardAgent=no`, and `ForwardX11=no` prevent hijacked/stale control sockets, unexpected remote commands, and SSH agent/X11 exposure.
  - `StrictHostKeyChecking` defaults to `yes` (configurable to `accept-new` in `[ssh]`, never disabled).

---

## 2. Credential Isolation Across All 4 Modes

See [docs/AUTHENTICATION.md](AUTHENTICATION.md) for setup details.

| Mode | Where Credentials Live | Remote Disk Writes | Best Threat Model |
| :--- | :--- | :--- | :--- |
| **`--teleport`** | Local machine only | None | Untrusted, airgapped, or zero-install remote hosts |
| **Model B (`local_broker`)** | Local OS keyring only | None (placeholder token only) | Untrusted remote hosts with raw API keys |
| **`LocalIdentity` (`local_identity`)** | Local machine + remote kernel RAM (`tmpfs`) | **None** (refuses non-RAM FS) | Trusted personal/team servers where persistent background turns are needed without running remote `auth login` |
| **Model A (`remote_storage`)** | Remote host disk (`~/.codex`, `~/.claude`, etc.) | Managed by remote CLI | Servers where you already manage agent logins directly |

### `AuthMode::LocalIdentity` Security Controls

- **Explicit per-host consent**: `remote-agents` never projects local credentials to an unknown host silently. On first use with a host, it prompts for confirmation and records approval in `trusted_identity_hosts` inside `config.toml` (only over `0600` local config).
- **Kernel RAM-only enforcement (`statfs`)**: `EphemeralAuthManager` creates a `0700` session directory under `/run/user/<uid>/remote-agents/ephemeral-auth/<session_id>` (or `/dev/shm`) and verifies via Linux `statfs` that the filesystem magic is `TMPFS_MAGIC` or `RAMFS_MAGIC`. If neither is available, projection fails closed rather than silently writing tokens to SSD/NVMe.
- **Zero-overwrite cleanup**: Projected `0600` credential files are overwritten with zero bytes before being unlinked on session stop or daemon shutdown.
- **Non-persisted refresh sync**: `NormalizedSessionEvent::IdentityBundleRefreshed` is emitted as a live-only (`seq=0`) control frame and is **never** written to SQLite `session_events` or `audit.jsonl`.
- **Trust boundary warning**: Because the remote agent process reads the projected credential from RAM, `root` or another process running as the same remote UID could inspect it while the session is active. For untrusted hosts, use `--teleport` or `--auth-mode=local-broker`.

### Model B (`local_broker`) SSRF Hardening

- Raw API keys stay exclusively in the local OS keyring (`OsKeyringVault`: Linux Secret Service, macOS Keychain, Windows Credential Manager) under service `remote-agents`, compiled behind the `local-keyring` Cargo feature on `ra-cli` only.
- Secrets are read via hidden TTY prompt (`rpassword`) or stdin—never CLI arguments.
- `remote-agentsd` binds a loopback-only reverse proxy on `127.0.0.1:0`, injects an ephemeral placeholder token (`ra-ephemeral-...`), and forwards requests over `Mux v3` even channels (`DaemonBroker`) to local `LocalHttpBroker`.
- **`UpstreamPolicy::ProductionStrict`**: Strips placeholder headers, enforces configured HTTPS provider origins, resolves DNS upfront, rejects private/RFC1918/loopback/link-local/CGNAT/ULA IPs, disables HTTP redirects (`redirect::Policy::none()`), and injects the real API key only into the final outbound TLS request.

---

## 3. Remote Daemon, Filesystem & Workspace Confinement

- **Unix socket authentication (`0600` + `SO_PEERCRED`)**: `remote-agentsd` binds its control socket inside a `0700` user runtime/state directory, applies `0600` permissions, and verifies peer UID via `SO_PEERCRED` (`uid == getuid()`).
- **Private local config/state permissions**: Local `config.toml`, `context*.toml`, and auto-saved `--teleport`/`mesh` transcripts (`~/.local/state/remote-agents/teleport-sessions/`) are created inside `0700` directories with `0600` permissions where supported. Auto-saved transcripts remain strictly on the main computer (never written to the SSH host), exclude `IdentityBundleRefreshed`, and can be disabled per-run via `--no-save-history` or globally via `defaults.teleport_save_history = false`.
- **Child environment hygiene**: `supervisor.rs` constructs agent environments strictly from core POSIX variables plus per-agent `env_allowlist` keys, and sets `NO_BROWSER=1` so remote headless agents never hang waiting for a GUI browser.
- **Teleport & Mesh Path Confinement**:
  - `RemoteFsRead`, `RemoteFsWrite`, `RemoteFsList`, and `RemoteFsSearch` canonicalize paths and restrict access to the session workspace (plus explicit `additional_directories`), blocking `../` traversal escapes.
  - Local `--teleport` and `mesh` agent processes run in an isolated empty local shadow directory so accidental local tool calls cannot read or modify unrelated files on your laptop unless explicitly mounted (`--mount local:<path>`), where traversal checks also apply.
- **Attachment & Snapshot Limits**:
  - Staged attachments and `Ctrl+V` PNG screenshots enforce safe filenames, a **10 MiB** cap per `ClientData` stream, and session-scoped temporary directories.
  - Shadow-Git checkpoints (`WorkspaceSnapshotter`) operate strictly in an isolated daemon-owned `GIT_DIR` and never alter the repository's `.git/index`, `HEAD`, or refs, while skipping files larger than **10 MiB**.
- **Loopback-Only `TcpTunnel`**: Both the local listener (`remote-agents forward` / `/open`) and the remote daemon dial target bind/connect strictly to `127.0.0.1` loopback addresses, preventing remote port-tunnel forwarding from exposing services on external interfaces or pivoting to arbitrary LAN IPs.

---

## 4. Pocket Mission Control (`gateway`) Security

- **Loopback by default**: `remote-agents gateway` binds to `127.0.0.1:8787` by default so it is not exposed on LAN/public interfaces unless the user explicitly passes `--bind` (intended for pairing with Tailscale, SSH tunnels, or an authenticated reverse proxy).
- **256-bit CSPRNG token & constant-time auth**: Generates a random 64-hex-character Bearer token on startup (unless `--token` is provided). Every `/api/*` endpoint requires either `Authorization: Bearer <token>` or a validated `HttpOnly; SameSite=Strict` session cookie set by visiting `/?token=<token>`, verified using constant-time byte comparison.
- **Daemon authorization preserved**: Approvals, prompts, and `/undo` actions dispatched from the gateway still pass through `remote-agentsd`'s single-writer controller lock and are recorded in `audit.jsonl`.
- **Zero third-party CDN assets**: The mobile UI is compiled inline into the binary with zero external script/CSS/font fetches.

---

## 5. Terminal & Audit Log Hygiene

- **ANSI / ECMA-48 & BiDi sanitization**: Untrusted output from remote agents, hostnames, and session banners is sanitized before rendering to block title spoofing, forged clipboard/cursor control sequences, and bidirectional Unicode overrides (`U+202A`–`U+202E`, `U+2066`–`U+2069`).
- **Clipboard write scoping**: Copy-on-select in `ra-tui` transmits sanitized plain text to the local OS clipboard / X11 `PRIMARY` / `OSC 52` only on explicit user selection.
- **Audit logging with secret redaction**: `remote-agentsd` logs structured lifecycle events (session start/stop, takeover, permission approvals, checkpoints) to `audit.jsonl`. `ra-proto` redaction guards mask tokens, Bearer headers, and query/API credentials in logs and `Debug` output.
