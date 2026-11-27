# Contributing to `remote-agents`

Thank you for helping improve `remote-agents`!

## Development Prerequisites

- Rust `>= 1.89.0` (`rustup toolchain install stable`) with `clippy` and `rustfmt`
- C toolchain (`gcc`, `pkg-config`) for bundled `rusqlite` compilation
- OpenSSH (`ssh`) and `git` for remote integration & worktree tests
- `python3` (used for mock ACP agent protocol fixtures)
- Optional: `docker` and `docker compose` for the container E2E test scripts

## Workspace Structure

```text
crates/
  ra-proto/    # Wire framing (Mux v3), RPC types, error codes, sanitizer
  ra-config/   # XDG config, project .remote-agents.toml, agent & provider registry
  ra-ssh/      # OpenSSH / ssh -G resolver, bootstrapper, optional russh backend
  ra-acp/      # ACP v1/v2 protocol client, capability probe, optional native-codex
  ra-daemon/   # remote-agentsd binary, SQLite WAL journal, Model B proxy, worktrees
  ra-cli/      # remote-agents CLI binary, ratatui TUI, local Model B HTTP broker
fuzz/          # Standalone libFuzzer crate (excluded from default stable workspace)
tests/e2e/     # Dockerized OpenSSH, ProxyJump bastion, and multi-client E2E harnesses
```

## Verification Checklist

Before submitting a pull request, run:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --all-features --all-targets -- -D warnings
cargo test --workspace
cargo test --workspace --all-features
cargo bench --workspace --no-run
```

For heavy stress/soak tests (`#[ignore]`):

```bash
cargo test --workspace --all-features -- --ignored
```

For real containerized SSH end-to-end validation (requires Docker):

```bash
./tests/e2e/run_docker_e2e.sh
./tests/e2e/run_bastion_e2e.sh
./tests/e2e/run_takeover_worktree_e2e.sh
```

## Code Style & Safety Guidelines

- Never log, persist, or forward raw API keys inside `audit.jsonl`, `state.db`, RPC payloads, or error messages.
- Keep `cargo test --workspace` fast (`< 30s` incremental); place multi-thousand-iteration stress tests behind `#[ignore]`.
- Ensure all newly added terminal output paths sanitize untrusted agent text via `ra_proto::sanitize_terminal_text`.
- Maintain strict `-- -D warnings` cleanliness under both default features and `--all-features`.
