# Changelog

All notable changes to `remote-agents` are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

For every new version (`vX.Y.Z`), `./scripts/append-changelog.sh <version>` (and the `Release` GitHub Actions workflow on `v*` tags) appends the new release section directly below `[Unreleased]` while preserving all prior version entries.

## [Unreleased]

## [0.3.0] - 2026-12-15

### Added
- **Automatic Local Transcript Persistence (`--teleport` & `mesh`)**:
  - Added `TeleportHistoryRecorder` (`crates/ra-cli/src/teleport_history.rs`) to stream `SequencedEvent`s incrementally to private (`0700` dir / `0600` file) `.jsonl` transcripts under `~/.local/state/remote-agents/teleport-sessions/` (`AppPaths::teleport_sessions_dir()`), preserving history across crashes, `Ctrl+C`, and dropped terminals without writing any conversation history to the SSH host.
  - Automatically renders a standalone sibling `.md` transcript on session exit (`/exit`, `/quit`, `/detach`, `Ctrl+D`, `Ctrl+C`, or one-shot completion), cleans up empty 0-turn sessions, and prints the saved Markdown path when not in `--json` mode.
  - Wired into both fullscreen TUI mode (`LocalAcpTuiTransport::new_teleport` & `new_mesh`) and plain streaming mode (`PlainHistoryEmitter` in `teleport.rs` and `mesh.rs`) with prompt-echo deduplication and `IdentityBundleRefreshed` exclusion.
  - Added `defaults.teleport_save_history` (default `true`) and `defaults.teleport_history_dir` in `ra-config`, plus per-run `--no-save-history` and `--save-history-dir <DIR>` CLI flags on `start`, `run`, and `mesh`.
  - Added local transcript management commands: `remote-agents sessions --local [--host <ALIAS>]`, `remote-agents sessions prune --local [--older-than-days N] [--keep N]`, `remote-agents session prune --local`, and `remote-agents session export <ID> [-o <PATH|->]`.
- **Documentation**: Documented local transcript storage, privacy guarantees, config options, and CLI flags/commands in `README.md`, `docs/CONFIGURATION.md`, and `docs/SECURITY.md`.

## [0.2.0] - 2026-12-13

### Added
- **Teleport Remote Isolation & Context Injection** (`--teleport`):
  - Seed synthetic teleport instruction stubs (`AGENTS.md`, `CLAUDE.md`, `GEMINI.md`) and per-agent local-tool-deny configs (`.claude/settings.local.json`, `opencode.json`, `.gemini/settings.json`) into the canonicalized local shadow directory.
  - Inject a Turn-1 remote environment preamble (host alias, remote hostname, canonical workspace path, Git branch, top-level files snapshot, and mandatory `remote-workspace` MCP rules) via `AcpTeleportOptions`.
  - Add parent-hosted authenticated local IPC server (`TeleportIpcServer`, `0600` Unix socket / loopback TCP + `RA_MCP_BRIDGE_TOKEN`) and zero-SSH `internal-mcp-bridge --ipc` proxy reusing the parent's `Mux v3` connection, plus MCP handshake detection and Turn-1 telemetry warnings.
  - Expand the `remote-workspace` MCP server to a complete 7-tool suite with `remote_edit_file`, `remote_grep` (backed by new `DaemonRequest::RemoteFsGrep` RPC), and 1-based line-sliced `remote_read_file`.
  - Add `TeleportToolPolicy` / `TeleportToolGuard` in `ra-acp` to auto-reject built-in local tool permission requests and out-of-workspace local paths even under `--permission bypass`.
  - Add `TeleportAgentProfile` compatibility ratings and startup advisories in `ra-config` (`claude`, `opencode`, `gemini`, `goose`, `antigravity`, `codex`).
  - Add `DaemonRequest::RemotePtySpawnConfined` enforcing remote workspace confinement for teleported shell/PTY commands.
- **Release Changelog Automation**: Added `CHANGELOG.md`, `scripts/append-changelog.sh`, and automatic per-release changelog appending in `.github/workflows/release.yml`.
- **TUI Navigation, Table of Contents & Granular Copy/Export (`ra-tui`)**:
  - Added semantic `SessionOutline` (`outline.rs`) indexing every turn and execution stage (`Prompt`, `Thought`, `Plan`, `ToolExec`, `Diff`, `Permission`, `Response`, `Error`, `Checkpoint`), coalescing stream-continuation chunks across tool interruptions into complete turn responses and preserving raw Markdown, unified diffs, and command outputs.
  - Added collapsible right-hand **TOC Side Rail** (`Ctrl+B` / `/toc side` on terminals `≥ 110` cols) synced live to the viewport's top visible cell with mouse click-to-jump and chevron expand/collapse.
  - Added fuzzy-searchable **Session Outline / Jump Modal** (`/toc`, `/outline`, `Ctrl+P`, `Alt+T`) with Tree/Stages view toggle (`Tab`), stage filter pills (`1`–`7` / `Ctrl+F`), live viewport preview with `Esc` bookmark restore, and inline actions (`y`/`Y`/`a` copy, `r` reuse prompt, `w` rewind checkpoint).
  - Wired fast keyboard navigation (`Alt+Up`/`Alt+Down` prompt hop, `Alt+[`/`Alt+]` stage hop, `Alt+Backspace` 16-entry `TranscriptBookmark` jumplist, `Ctrl+F` incremental search, `Ctrl+O` turn detail folding) and sticky `[Turn i/N · Stage]` prompt-header + statusline badges.
  - Added contextual `/copy` picker (`Alt+Y`), inline `/copy [last|turn|turn-full|prompt|code|diff|all|all-full|select]`, `/export [path] [--full|--qa|--turn N]` with `> 100 KB` OSC 52 fallback guidance, `Alt+C` semantic `CopyMode`, `Alt+V` visual `SelectMode`, contextual `footer_with_navigation` hints, and labeled copy toasts.

### Fixed
- **TUI Response Copy Fragmentation**: Fixed `/copy` losing earlier text in tool-interrupted turns by merging all `Response` stages across the turn in `SessionOutline`.
- **Slash Command Immediate Dispatch**: Dispatched `/copy`, `/toc`, and `/export` directly on `Enter` without inline arguments instead of inserting a trailing space.
- **Teleport Environment & Path Hygiene**:
  - Clear inherited laptop `PWD`, `OLDPWD`, `INIT_CWD`, `GIT_*`, `VIRTUAL_ENV`, `CONDA_*`, and `CARGO_MANIFEST_DIR` when spawning teleported local agents and set canonical shadow `PWD` + `GIT_CEILING_DIRECTORIES`.
  - Fix macOS `/var` -> `/private/var` shadow-path mismatch, Windows `\` separator leakage, and relative `cwd` resolution via unified `TeleportPathMapper`.
  - Fix MCP JSON-RPC 2.0 compliance (`protocolVersion` negotiation, `instructions`, `ping`, `resources/list`, `resources/templates/list`, `prompts/list`, `logging/setLevel`, concurrent `tools/call` dispatch, `{ isError: true }` runtime errors, and timeout partial-output capture + PTY cleanup).
  - Harden `ra-daemon/src/remote_exec.rs`: sanitize client-supplied env vars before remote execution, enforce remote `PWD = cwd`, detect single-token POSIX shell metacharacters (`ls|wc`, `echo>out`) with `sh -c`, set controlling terminal (`TIOCSCTTY`), bound `remote_fs_read` memory via `seek` + `take`, and prevent PTY FD/writer-task leaks on exit.
  - Enforce ACP v1 in `--teleport` mode (rejecting `remote_backend` in `spawn_with_v2` and rejecting explicit `--protocol v2` / `--native-codex`), eliminate the non-TUI dual-stdin permission race, wire `--attach-file` staging in non-TUI teleport mode, and guarantee agent process-group shutdown via `AcpAgentHandle::shutdown(&self)`.
- **Documentation**: Aligned README, architecture, auth, config, and TUI documentation (`docs/TUI.md`, `README.md`, `docs/ARCHITECTURE.md`) with current CLI/daemon and TUI navigation/copy behavior.

## [0.1.0] - 2026-12-02

### Added
- **Universal SSH Remote Agent Manager (`remote-agents` + `remote-agentsd`)**:
  - Single-connection `Mux v3` binary protocol over OpenSSH (`AllowTcpForwarding=no` compatible, `ProxyJump` bastion support) and optional `russh` backend, with automatic zero-setup static musl daemon bootstrapping (`x86_64` and `aarch64`).
  - Persistent SQLite-backed remote sessions with multi-client observer/controller locking (`--takeover`, `--readonly`), crash-resilient event replay, and secret-free JSONL audit logging.
  - Three credential models: Model A (`remote-storage`), Model B (`local-broker` OS keyring HTTP proxy over `Mux v3`), and Model C (`local-identity` RAM-only `tmpfs` projection with bidirectional OAuth refresh-token sync).
  - Built-in ACP v1/v2 catalog supporting `claude`, `codex`, `gemini`, `antigravity`, `opencode`, `goose`, plus custom agents.
  - Zero-install / zero-login `--teleport` execution mode and `Mux v3` localhost port forwarding (`remote-agents forward`).
  - Shadow-Git Time-Travel Checkpoints (`/undo`, `/rewind`, `/fork`), isolated Git worktree management, and session/snapshot retention pruning.
  - Local IDE stdio ACP bridge (`remote-agents acp`), headless CI runner (`remote-agents exec --verify --auto-undo-on-fail`), Multi-Host Mesh (`remote-agents mesh --mount`), Parallel Worktree Race Arena (`remote-agents race`), and Pocket Mission Control mobile gateway (`remote-agents gateway`).
  - Unified fullscreen `ratatui` TUI across remote, teleport, mesh, and race sessions.

[Unreleased]: https://github.com/rootagi/remote-agents/compare/v0.3.0...HEAD
[0.3.0]: https://github.com/rootagi/remote-agents/compare/v0.2.0...v0.3.0
[0.2.0]: https://github.com/rootagi/remote-agents/compare/v0.1.0...v0.2.0
[0.1.0]: https://github.com/rootagi/remote-agents/releases/tag/v0.1.0
