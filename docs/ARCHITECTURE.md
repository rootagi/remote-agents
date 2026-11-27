# Architecture Overview

`remote-agents` separates **Agent** (which AI agent runtime runs), **Host** (which SSH-accessible machine executes it), and **Workspace** (which repository or isolated worktree it edits) while preserving live agent sessions across SSH disconnects and multi-client inspection.

## Workspace Crates

| Crate | Purpose |
|---|---|
| `crates/ra-proto` | Binary mux protocol v3 (`MuxFrame`), channel parity (`ChannelKind`), RPC request/response enums (`DaemonRequest`/`DaemonResponse`), normalized events (`SequencedEvent`), typed `WireErrorCode`, and terminal/control sanitizer |
| `crates/ra-config` | XDG path layout (`AppPaths`), global `config.toml` (`AppConfig`), context files, per-repo `.remote-agents.toml`, built-in ACP catalog + CDN registry parser, `SecretVault` trait + `OsKeyringVault` / `InMemorySecretVault` |
| `crates/ra-ssh` | `~/.ssh/config` host discovery, `ssh -G` target resolver, POSIX shell quoting, hardened `OpenSshTransport`, SHA-256 `remote-agentsd` bootstrapper, optional `RusshTransport` (`--features russh-transport`) |
| `crates/ra-acp` | Dual ACP v1 + v2 stdio client (`AcpAgentHandle`), capability probing & `Auto` fallback, `providers/set` broker binding, normalized tool/permission streams, optional `spawn_codex_native` (`--features native-codex`) |
| `crates/ra-daemon` | User-space `remote-agentsd`: `0600` Unix socket + `SO_PEERCRED` auth, SQLite WAL session/event journal, `LockManager` single-writer leases, Model B HTTP proxy listeners, Git worktree & attachment managers, `audit.jsonl` |
| `crates/ra-cli` | Local `remote-agents` controller CLI, `LocalHttpBroker` outbound proxy with SSRF protection, SSH exponential-backoff reconnect loop, plain stream renderer, and interactive `ratatui` split-pane TUI |

## Mux Protocol v3 Wire Framing

Single bidirectional stream (bridged over SSH stdio or local Unix domain socket) carrying length-prefixed binary frames encoded with `postcard`:

```text
+--------------------+------------------+---------------+--------------------+
| payload_len: u32BE | channel_id: u32BE| frame_type:u8 | payload: [u8; len] |
+--------------------+------------------+---------------+--------------------+
```

- **Channel `0` (`Control`)**: `Hello(v3)`, `ControlRequest(RpcEnvelope)`, `ControlResponse(RpcReply)`, `SessionEvent(SequencedEvent)`, `Ping`, `Pong`.
- **Odd channels (`1, 3, 5...`, `ClientData`)**: Local client-to-daemon bounded attachment uploads (`StreamOpenMeta::AttachmentUpload` + `<= 256 KiB` `StreamData` chunks up to `10 MiB` total + `StreamClose`/`StreamError`).
- **Even channels (`2, 4, 6...`, `DaemonBroker`)**: Daemon-to-workstation Model B LLM HTTP forwarding (`StreamOpenMeta::BrokerHttpRequest` -> `BrokerHttpResponse` + streaming SSE/JSON body chunks).

## Multi-Client Single-Writer Locking

- Every live session has at most **one** active `Controller` lease at a time.
- Subsequent `remote-agents attach` connections join as `ReadOnly` observers (`AttachMode::ReadOnly` default, or downgraded `AttachMode::Controller` when unowned/owned).
- Observers receive live + replayed `SequencedEvent`s (`after_seq`) without write access; mutating RPCs (`SessionSendPrompt`, `SessionCancel`, `SessionRespondPermission`, `SessionStop`, `BrokerRegister`) return `WireErrorCode::Conflict`.
- Passing `--takeover` (or pressing `Ctrl+T` in `--tui` / invoking `session takeover`) atomically transfers write ownership, persists a sequenced `ControllerChanged` event, and sends an out-of-band `seq = 0` `DetachedByTakeover` notification to the displaced controller.

## Model B Local Credential Broker

1. `ra-cli` reads the provider secret from the local OS keyring (`OsKeyringVault`) into a `SecretString` and generates a random opaque `ephemeral_token`.
2. `DaemonRequest::BrokerRegister` passes only `(provider_id, api_type, ephemeral_token)` to `remote-agentsd`.
3. `BrokerManager` binds an ephemeral `127.0.0.1:0` loopback HTTP listener on the remote host and pushes config via ACP `providers/set` (plus child env `OPENAI_BASE_URL` / `ANTHROPIC_BASE_URL` / `GOOGLE_GEMINI_BASE_URL` + ephemeral key).
4. Remote agent requests authenticate against the loopback listener using `constant_time_eq`, strip inbound auth headers/query keys, and tunnel the request back over an even `DaemonBroker` mux channel to `LocalHttpBroker`.
5. `LocalHttpBroker` validates the upstream URL against `UpstreamPolicy::ProductionStrict`, injects the real API key from `SecretVault` at the outbound TLS boundary, and streams response chunks (including SSE `text/event-stream`) back through the mux.
