# remote-agents

Universal, production-hardened SSH-based remote AI coding agent manager written in Rust.

`remote-agents` cleanly decouples **Agent** (which ACP or native agent runtime executes), **Host** (which remote Linux workstation or container runs it), and **Workspace** (which repository or isolated Git worktree it touches) — keeping sessions durable across SSH drops, laptops sleeping, and multi-client handoffs.

## Key Capabilities

- **Durable Remote Sessions (`remote-agentsd`)**: Agent subprocesses live inside an unprivileged user-space daemon (`0600` Unix socket + `SO_PEERCRED` UID verification) backed by a SQLite WAL event journal with lossless `after_seq` replay and automatic exponential-backoff SSH reconnection (`1s..30s`, ±20% jitter).
- **Dual ACP v1/v2 + Optional Native Codex**: Auto-negotiates ACP v2 (`providers/set`, granular `state_update`, `PlanUpdate`) with seamless ACP v1 fallback (`session/load`, capability degradation), plus optional `--features native-codex` direct `codex app-server --stdio` support with zero Node.js dependency.
- **Model B Local Credential Broker (`--auth-mode=local-broker`)**: API keys (`openai`, `anthropic`, `gemini`) never leave your workstation's OS keyring (`Secret Service` / `Keychain` / `Credential Manager`). Remote HTTP LLM calls authenticate with opaque per-session ephemeral tokens over loopback and tunnel back across dedicated even `MuxFrame` channels (`BrokerHttp`), with strict SSRF egress validation.
- **Multi-Client Single-Writer Locking (`Controller` / `ReadOnly` / `--takeover`)**: Multiple CLI/TUI clients can observe the same live session safely without prompt or approval collisions. New clients default to `[ReadOnly]`; pass `--takeover`, run `session takeover`, or press `Ctrl+T` to cleanly revoke the prior controller lease (`DetachedByTakeover`).
- **Git `--worktree` Isolation & Streaming Attachments (`--attach-file`)**: Run parallel agents safely on isolated Git worktrees under `~/.local/share/remote-agents/worktrees/<repo-hash>/<name>` (propagating `.remote-agents.toml`), and stream local files/images (`<= 10 MiB`) over bounded odd mux channels (`0700` session temp staging + SHA-256 verification).
- **Interactive Split-Pane TUI (`--tui`)**: Terminal UI powered by `ratatui` + `crossterm` featuring a live header (`Controller`/`ReadOnly`, `Model A`/`Model B [Broker]`, SSH link state), scrollable ANSI-sanitized transcript, toggleable `Plan` / `Tools` / `Git` sidebar (`F2`), and modal `session/request_permission` overlay.
- **Security Hardening & Structured Audit Log (`audit.jsonl`)**: `secrecy::SecretString` + `zeroize::Zeroizing` key handling, `0600` append-only `audit.jsonl` with automatic token redaction and rotation, ECMA-48/BiDi terminal sanitizer, `PR_SET_PDEATHSIG` process-group hygiene, and optional `--features russh-transport` embedded pure-Rust SSH backend.

## Architecture

```text
+------------------------------+         SSH stdio / Unix Mux v3         +-----------------------------------+
| Local Workstation (ra-cli)   | ======================================= | Remote Host (remote-agentsd)      |
|                              |   Ch 0: Control RPC + SequencedEvent    |                                   |
|  - ratatui TUI / Plain CLI   |   Odd:  AttachmentUpload (<= 10 MiB)    |  - SQLite WAL Journal + Replay    |
|  - OsKeyringVault            |   Even: BrokerHttp (Model B HTTP/SSE)   |  - Single-Writer LockManager      |
|  - LocalHttpBroker (SSRF)    |                                         |  - Ephemeral Loopback HTTP Proxy  |
|  - OpenSSH / optional russh  |                                         |  - ACP v1/v2 & Worktree/Audit Mgr |
+------------------------------+                                         +-----------------------------------+
```

See [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) and [docs/SECURITY.md](docs/SECURITY.md) for wire framing details, security boundaries, and threat mitigations.

## Supported Agents

| ID | Runtime / Package | Protocol |
|---|---|---|
| `antigravity` | `agy acp --stdio` | Native ACP v1 |
| `claude` | `claude-agent-acp` | Official Adapter ACP v1 |
| `codex` | `@agentclientprotocol/codex-acp` (or `--native-codex`) | ACP v1/v2 / Native `app-server` |
| `gemini` | `@google/gemini-cli --acp` | Native ACP v1 |
| `opencode` | `opencode acp` | Native ACP |
| `goose` | `goose acp` | Native ACP |
| Custom | Configured via `[agents.<name>]` in `config.toml` | ACP v1/v2 |

## Installation & Build

Requirements:
- Rust toolchain `>= 1.89.0` + C compiler (`gcc`) for bundled SQLite
- Local OpenSSH (`ssh`) and `git`

```bash
# Default build (OpenSSH transport + ACP v1/v2)
cargo build --release --workspace

# Full feature build (adds embedded russh SSH + native codex app-server adapter)
cargo build --release --workspace --all-features
```

Produced binaries under `target/release/`:
- `remote-agents` — local CLI/TUI controller
- `remote-agentsd` — remote daemon (auto-bootstrapped to remote `~/.local/share/remote-agents/bin/` with SHA-256 verification)

## Quickstart & CLI Reference

### 1. Store workstation API keys (Model B) or inspect host health

```bash
# Store keys in local OS keyring (never persisted on remote hosts)
remote-agents secret set openai
remote-agents secret set anthropic
remote-agents secret status

# Initialize local config & diagnose workstation + remote host readiness
remote-agents install devbox
remote-agents doctor --host devbox
```

### 2. Run a session with isolated Git worktree, Model B broker, attachments & TUI

```bash
remote-agents --tui run codex devbox ~/projects/repo \
  --auth-mode local-broker \
  --worktree feat-stage3 \
  --branch stage3/release \
  --attach-file ./diagram.png \
  --permission ask
```

### 3. Multi-client attach, takeover & daemon management

```bash
# Attach as ReadOnly observer (safe default when another client owns write lock)
remote-agents --tui attach <SESSION_ID> --host devbox

# Explicitly claim Controller lease (or press Ctrl+T inside TUI)
remote-agents attach <SESSION_ID> --takeover --host devbox
remote-agents session takeover <SESSION_ID> --host devbox

# Worktree management
remote-agents worktree list ~/projects/repo --host devbox
remote-agents worktree remove <WORKTREE_PATH> --force --host devbox

# Model A (remote-stored auth) & daemon lifecycle
remote-agents auth status --agent claude --host devbox
remote-agents auth login --agent claude --host devbox
remote-agents daemon status --host devbox
remote-agents daemon restart --host devbox
```

### Typed CLI Exit Codes

| Code | Meaning |
|---|---|
| `0` | Success |
| `1` | Generic / internal error |
| `2` | Invalid CLI usage, config parse error, or invalid wire request |
| `10` | SSH failure or unauthorized lock/socket access |
| `11` | Daemon bootstrap or upload error |
| `12` | Authentication / keyring / Model B broker error |
| `13` | Workspace missing or path boundary violation |
| `14` | Agent unavailable or ACP protocol mismatch |
| `15` | Session not found, crashed agent (`AgentExited`), or conflict |

## Verification & Testing (`20,000+` LOC Multi-Paradigm Suite)

The workspace includes **20,059+** lines of verification code (plus inline unit tests) spanning **7 testing paradigms**:
1. **Unit & Boundary Suites**: Codec, typed errors, path confinement, sanitizer, SSH `ssh -G` parsing, CLI flags, vault isolation.
2. **Property-Based (`proptest`)**: Wire frame fuzzing, SQLite store crash-recovery state machine, ACP normalization invariants, config TOML roundtrips, POSIX shell quoting, SSRF IPv4/IPv6 filtering, keyboard cursor safety.
3. **ACP v1/v2 Conformance**: Mock ACP v1, ACP v2, and `native-codex` protocol harnesses testing capability fallback, `providers/set`, image/resource fallback, concurrent cancellations.
4. **Component Integration**: Multi-client attach/`--takeover`, Model B HTTP/SSE tunnel, Git worktrees, chunked `<= 10 MiB` attachments, `0600` `audit.jsonl` rotation/redaction.
5. **`ratatui` TUI Snapshots & Interaction**: `TestBackend` cell color/modifier verification, multi-width (`0x0`..`160x50`) layout/sidebar boundary checks, `insta` snapshots, MVU keyboard/modal reducer tests.
6. **Chaos & Fault Injection (`#[ignore]` heavy soaks)**: Abrupt controller drops, corrupt/truncated mux frames, agent SIGKILL crashes, multi-thread SQLite WAL bursts.
7. **Fuzzing, Benchmarks & Docker E2E**: 6 `libFuzzer` targets (`fuzz/`), deterministic seed-corpus regression on stable Rust, Criterion benchmarks, and Dockerized OpenSSH `AllowTcpForwarding no` + `ProxyJump` bastion E2E scripts.

```bash
# Fast default & full-feature test runs
cargo test --workspace
cargo test --workspace --all-features

# Heavy soak & 5,000-event stress suites
cargo test --workspace --all-features -- --ignored

# Strict lint & benchmark build verification
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo bench --workspace --no-run

# Dockerized OpenSSH & Bastion E2E harnesses (requires Docker)
./tests/e2e/run_docker_e2e.sh
./tests/e2e/run_bastion_e2e.sh
./tests/e2e/run_takeover_worktree_e2e.sh
```

## Contributing & License

Contributions are welcome — see [CONTRIBUTING.md](CONTRIBUTING.md).
Dual-licensed under either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE) at your option.
