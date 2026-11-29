# Contributing to `remote-agents`

## Prerequisites

- **Rust toolchain** matching the workspace edition/toolchain (`cargo`, `rustfmt`, `clippy`).
- **OpenSSH client** (`ssh`) on `PATH` for remote transport and E2E SSH harness tests.
- **Docker** (optional) for containerized SSH daemon E2E integration tests (`tests/e2e_docker/`).

## Workspace Structure

```text
crates/
  ra-proto/    Wire framing (Mux v3), JSON-RPC messages, normalized events, secret redaction
  ra-config/   XDG paths, config.toml, .remote-agents.toml, agent registry, OS keyring vault
  ra-ssh/      OpenSSH transport, ~/.ssh/config + ssh -G discovery, SHA-256 daemon bootstrap
  ra-acp/      ACP v1/v2 adapter, codex app-server client, tool & config_options normalization
  ra-daemon/   Persistent remote daemon (remote-agentsd), session manager, worktrees, audit log
  ra-broker/   Local credential broker & SSRF-hardened upstream validation
  ra-tui/      Fullscreen ratatui UI, TranscriptView, pickers, overlays, clipboard
  ra-cli/      CLI binary (remote-agents), orchestrator, interactive auth & host commands
tests/
  e2e_docker/  Containerized OpenSSH + daemon integration suite
```

## Verification Before Submitting PRs

Run formatting, lints, release binary compilation, and the workspace test suite:

```bash
# Formatting & static analysis
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings

# Release binaries (local CLI + remote daemon)
cargo build --release --bins

# Workspace tests (excluding ra-tui if running separately with controlled thread pool)
cargo test --workspace --exclude ra-tui

# Full TUI suite (unit, snapshot, proptest, and mock-daemon E2E tests)
cargo test -p ra-tui -- --test-threads=8

# Criterion protocol benchmarks (optional performance check)
cargo bench -p ra-proto
```

> **Note on `ra-tui` threading**: Running `cargo test -p ra-tui -- --test-threads=8` is recommended when executing snapshot and PTY/clipboard tests concurrently on high-core-count machines.

## Containerized E2E Tests

Run the full Docker OpenSSH + `remote-agentsd` E2E test harness (requires Docker daemon access):

```bash
REMOTE_AGENTS_E2E_DOCKER=1 cargo test -p ra-cli --test e2e_docker
```

## Coding & Architecture Rules

1. **No blocking I/O on the async reactor**: Perform blocking filesystem reads, SHA-256 hashing of executables, or keyring calls via `tokio::task::spawn_blocking` (or async `tokio::fs`) when invoked inside daemon/runtime tasks.
2. **Preserve `Mux v3` protocol contracts**: Keep frame header layout and channel parity (`0` control, odd `ClientData`, even `DaemonBroker`) strictly compatible with `ra-proto` wire tests.
3. **Never leak secrets**: Route sensitive strings through `RedactOnDebug` helpers and test `audit.jsonl` / tracing output against accidental credential logging.
4. **Harden SSH arguments**: Always build OpenSSH commands through `ra-ssh`'s argument builders (`BatchMode`, `ControlMaster=no`, explicit `-L` only on user-initiated `auth login`).
5. **Respect TUI snapshot coverage**: When modifying `TranscriptView`, `/usage`, welcome cards, or overlay layouts in `ra-tui`, inspect and update insta/snapshot tests cleanly via verified behavior rather than disabling assertions.
