# Contributing to `remote-agents`

## Prerequisites

- **Rust toolchain** matching `rust-version` in root `Cargo.toml` (`cargo`, `rustfmt`, `clippy`).
- **OpenSSH client** (`ssh`) on `PATH` for remote transport and E2E SSH harness tests.
- **Docker** (optional) for containerized OpenSSH, Bastion, Airgapped, Phase 2, and Phase 3 E2E suites (`tests/e2e/`).
- **Zig + `cargo-zigbuild`** (optional, or `musl-tools`) for building portable static Linux `musl` daemons (`./scripts/build-dist.sh`).

## Workspace Structure

```text
crates/
  ra-proto/    Wire framing (Mux v3), JSON-RPC/RPC messages, normalized events, secret redaction
  ra-config/   XDG paths, config.toml, .remote-agents.toml, local_identity discovery, agent registry, feature-gated OS keyring
  ra-ssh/      OpenSSH transport, ~/.ssh/config + ssh -G discovery, gzip SHA-256 daemon bootstrap
  ra-acp/      ACP v1/v2 adapter, client-side fs/*/terminal/* callbacks, mcpServers injection, codex app-server client
  ra-daemon/   Static-musl persistent daemon (remote-agentsd), ephemeral tmpfs auth, remote_exec, port_watch, shadow-Git snapshots, SQLite WAL store, worktrees, audit log
  ra-tui/      Fullscreen ratatui UI, TranscriptView, pickers (/model, /rewind), clipboard PNG paste, desktop notifications
  ra-cli/      CLI binary (remote-agents), orchestrator, LocalHttpBroker, teleport, mesh, race, acp_bridge, exec, gateway
scripts/
  build-dist.sh   Builds and verifies static x86_64 + aarch64 musl remote-agentsd binaries + SHA256SUMS
tests/e2e/
  run_docker_e2e.sh             OpenSSH AllowTcpForwarding=no + bootstrap + ACP prompt
  run_takeover_worktree_e2e.sh  Multi-client controller takeover, read-only observer, isolated worktrees
  run_bastion_e2e.sh            ProxyJump bastion + SIGKILL recovery + lossless seq replay
  run_phase1_airgapped_e2e.sh   Outbound-internet-blocked (--internal) --teleport + Mux v3 port tunnel
  run_phase2_e2e.sh             Headless exec --verify + --auto-undo-on-fail + acp stdio IDE bridge + sessions prune
  run_phase3_e2e.sh             Multi-Host Mesh + Parallel Worktree Race Arena + Pocket Gateway & ntfy push webhook
```

## Verification Before Submitting PRs

Run formatting, lints, static `musl` daemon build, and the workspace test suite:

```bash
# Formatting & static analysis
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy --workspace --exclude ra-tui --all-features --all-targets -- -D warnings

# Workspace tests (default + optional features)
cargo test --workspace --exclude ra-tui --no-fail-fast
cargo test --workspace --exclude ra-tui --all-features --no-fail-fast

# Full TUI suite (unit, snapshot, proptest, and mock-daemon E2E tests)
cargo test -p ra-tui -- --test-threads=8

# Verify benchmarks compile
cargo check --benches -p ra-proto -p ra-daemon

# Build and verify portable static musl remote-agentsd binaries (x86_64 + aarch64)
./scripts/build-dist.sh
```

> **Note on `ra-tui` threading**: Running `cargo test -p ra-tui -- --test-threads=8` is recommended when executing snapshot and PTY/clipboard tests concurrently on high-core-count machines.

## Containerized E2E Suites

Each script in `tests/e2e/` builds and tests against real OpenSSH Docker containers:

```bash
./tests/e2e/run_docker_e2e.sh
./tests/e2e/run_takeover_worktree_e2e.sh
./tests/e2e/run_bastion_e2e.sh
./tests/e2e/run_phase1_airgapped_e2e.sh
./tests/e2e/run_phase2_e2e.sh
./tests/e2e/run_phase3_e2e.sh
```

## Cross-Platform CI & Releases

GitHub Actions (`.github/workflows/ci.yml`) validates every push across 6 jobs:
- Linux `default` and `optional-features` (`fmt`, `clippy -D warnings`, workspace tests, benchmarks)
- Static `musl` `remote-agentsd` (`x86_64-unknown-linux-musl` + `aarch64-unknown-linux-musl`)
- Client build & tests on `macos-latest` and `windows-latest`
- All 6 Docker OpenSSH / Bastion / Airgapped / Phase 2 / Phase 3 E2E suites

Tagging a release (`git tag v0.2.0 && git push origin v0.2.0`) triggers `.github/workflows/release.yml`, publishing Linux, macOS (`arm64` & `x86_64`), and Windows client archives (each bundling both static Linux daemon architectures under `share/remote-agents/`) along with `SHA256SUMS`.

## Coding & Architecture Rules

1. **Keep `ra-daemon` 100% static-musl compatible**: Never pull OS keyring / `libdbus-sys` or other dynamically linked system libraries into `ra-daemon` (keep `ra-config`'s `local-keyring` feature enabled in `ra-cli` only).
2. **Box large async subcommand futures in `ra-cli`**: Always wrap large subcommand handlers inside `orchestrator::execute` with `Box::pin(...)` so `remote-agents.exe` never exceeds Windows's 1 MiB default debug main-thread stack.
3. **Preserve `Mux v3` wire compatibility**: Append new `DaemonRequest`, `DaemonResponse`, `StreamOpenMeta`, and `NormalizedSessionEvent` variants at the end of enums and add round-trip coverage in `crates/ra-proto/tests/wire_compat.rs`.
4. **Never leak secrets**: Route sensitive fields through redacted types (`EphemeralAuthFile`, `EphemeralEnvVar`, `SecretString`), enforce kernel `tmpfs`/`ramfs` (`statfs`) on remote credential projection, and keep `audit.jsonl` secret-free.
5. **Harden SSH arguments**: Always build OpenSSH commands through `ra-ssh`'s argument builders (`BatchMode`, `ControlMaster=no`, explicit `-L` only on user-initiated `auth login`).
6. **Respect TUI snapshot coverage**: When modifying `TranscriptView`, `/usage`, welcome cards, or overlay layouts in `ra-tui`, inspect and update insta/snapshot tests cleanly via verified behavior rather than disabling assertions.
