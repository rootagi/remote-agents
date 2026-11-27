# Security Model

`remote-agents` is designed for running AI coding agents across remote SSH hosts without opening persistent inbound TCP ports or leaking credentials onto shared hosts.

## 1. Transport & Host Boundary

- **Zero persistent listening TCP ports for control RPC**: `remote-agents` delegates SSH authentication, `ProxyJump`, hardware keys, and `known_hosts` verification to OpenSSH (`ssh`) — or optionally pure-Rust `russh` (`--features russh-transport`).
- **`remote-agentsd stdio-bridge`**: Bridges SSH stdin/stdout directly to a `0600` Unix domain socket inside `$XDG_STATE_HOME/remote-agents/<host-id>/daemon.sock`. Linux connections enforce `SO_PEERCRED` UID equality so no other local user can connect.
- **Hardened OpenSSH flags**: `ControlMaster=no`, `ForwardAgent=no`, `ForwardX11=no`, `RemoteCommand=none`, `BatchMode` support, and configurable `StrictHostKeyChecking`.
- **No silent port forwarding dependency**: Works seamlessly behind OpenSSH bastion hosts with `AllowTcpForwarding no` and `PermitOpen none`.

## 2. Credential Isolation: Model A vs Model B

### Model A (`--auth-mode=remote-storage`)
- Provider tokens/logins live natively on the remote host.
- `auth login` invokes `ssh -t` directly to the remote TTY so interactive OAuth/device flows never relay secrets through local wrappers.
- `auth status` probes only key *presence* and credential file existence, never printing raw keys.

### Model B (`--auth-mode=local-broker`)
- Real API keys (`openai`, `anthropic`, `gemini`) stay inside the workstation's **OS keyring** (`Secret Service` on Linux, `Keychain` on macOS, `Credential Manager` on Windows) wrapped in `secrecy::SecretString` / `zeroize::Zeroizing`.
- `remote-agentsd` exposes ephemeral per-session loopback (`127.0.0.1:0`) HTTP proxies requiring a random per-session `ephemeral_token` validated with `constant_time_eq`.
- Outbound proxy hops travel back over dedicated **even mux channel IDs (`2, 4, 6...`)** to the local `LocalHttpBroker`.
- The daemon scrubs inbound `authorization`, `x-api-key`, `x-goog-api-key`, and `?key=` query parameters before sending frames across the wire; the local workstation injects the real credential only after validating the upstream destination against strict SSRF policy (`UpstreamPolicy::ProductionStrict`):
  - Enforces `https://` scheme only.
  - Rejects userinfo (`user:pass@host`).
  - Blocks loopback (`127.0.0.0/8`, `::1`, `localhost`), RFC 1918 private networks, CGNAT (`100.64.0.0/10`), link-local / cloud metadata endpoints (`169.254.169.254`, `fe80::/10`, `metadata.google.internal`), and IPv4-mapped IPv6 bypasses.

## 3. Workspace, Worktree & Attachment Confinement

- **Symlink-aware path boundary checking**: `is_within_roots` canonicalizes existing ancestor paths before allowing session workspaces, worktrees, or prompt attachments. Symlink escapes pointing outside configured workspace/session directories are rejected with `WorkspaceBoundaryViolation` (`exit 13`).
- **Git `--worktree` isolation**: Names and branch refs are validated against strict allowlists rejecting `-` flag prefixes, `..` traversal, whitespace, and shell metacharacters; commands pass explicit arrays directly to `git` without shell interpolation.
- **Bounded attachment uploads**: Local files uploaded over odd mux channels (`1, 3, 5...`) are capped at `10 MiB` (`MAX_ATTACHMENT_BYTES`), staged into `0700` session-scoped temp directories with `0600` files, verified for byte length and SHA-256 checksum, and restricted strictly to the owning session.

## 4. Terminal & Log Hardening

- **ECMA-48 / BiDi Sanitization**: Every streamed agent chunk, tool title, path, notice, or TUI transcript line is scrubbed by `ra_proto::sanitize_terminal_text` to strip CSI, OSC (including OSC-52 clipboard writes), DCS/SOS/PM/APC, C0/C1 control codes, and Unicode BiDi override/isolate characters (`U+202A..U+202E`, `U+2066..U+2069`).
- **Audit Log (`audit.jsonl`)**: Append-only JSON Lines ledger created with `0600` permissions, automatically rotating at threshold while sanitizing newlines/control characters and redacting `sk-*`, `AIza*`, `ghp_*`, `Bearer *`, and `?key=` tokens before writing to disk.

## Reporting Security Issues

If you discover a security vulnerability, please open a private security advisory on GitHub rather than filing a public issue with exploit details.
