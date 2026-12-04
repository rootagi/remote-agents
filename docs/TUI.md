# Terminal User Interface (TUI) Reference

`remote-agents --tui` provides an owned-screen `TranscriptView`, interactive selection pickers (`ListSelectionView`), `Ctrl+V` clipboard screenshot vision pasting, Time-Travel checkpoint rollback/forking, live remote port discovery & `Mux v3` tunneling, unfocused terminal notifications, and copy-on-select clipboard integration.

---

## 1. Display Modes: Fullscreen (Default) vs. Inline

`remote-agents --tui` renders the **exact same fullscreen owned-screen `ra-tui` engine** across every interactive command: `run`, `start`, `attach`, `resume`, `run --teleport`, `start --teleport`, `mesh`, and `race` (Race Arena scoreboard + syntax-highlighted diff previewer).

- **Fullscreen Owned-Screen (default with `--tui`)**: Enters the terminal alternate screen from row `0`, enables mouse capture, and anchors a scrollable `TranscriptView` above a fixed composer and statusline:

```bash
remote-agents --tui run codex gpu-box ~/repos/app
remote-agents --tui run --teleport codex gpu-box ~/repos/app
remote-agents --tui mesh codex --mount ui:local:. --mount api:gpu-box:/srv/api
remote-agents --tui race gpu-box ~/repos/app --agents claude,codex --prompt "..."
```

- **Default TUI Opt-In**: Set `tui = true` under `[defaults]` in `config.toml` to enable fullscreen TUI automatically for interactive TTY sessions (override per invocation with `--no-tui` or `--json`).

- **Inline Scrollback Mode (`--inline`)**: Runs directly inside your terminal's normal scrollback buffer without alternate screen switching or mouse capture:

```bash
remote-agents --tui --inline run codex gpu-box ~/repos/app
```

### Fullscreen Viewport Anatomy

1. **Session Welcome Header Card**: Displays `remote-agents` identity, active agent/model, execution mode (`remote` / `teleport` / `mesh`), remote host, workspace path, controller/observer status, live listening port badges, and shortcut hints.
2. **Scrollable Transcript (`TranscriptView`)**:
   - User prompts, rendered agent Markdown responses, dimmed italic Markdown thought blocks (`◦ ...`), grouped tool/command inspection cells, structured code diffs, checkpoint notifications, and active shimmer status during streaming.
   - Smooth scroll state with a floating `"↓ Jump to latest"` pill whenever scrolled above the tail, and transient `"Copied"` toast confirmations on drag-select copy.
3. **Fixed Bottom Pane**:
   - Multi-line composer (`>` prompt) with staged attachment/image pills (`[Image #1: 1280x720 PNG]`, `[File #1: spec.md]`), inline `/command` and `@file` (or `@alias:path` in `mesh`) popups, or bottom-pane modals (`/model`, `/reasoning`, `/mode`, `/rewind`, `/ports`, or permission approval prompt).
   - **Telemetry Statusline**: Displays `model (effort) · ctx% · ports · [Controller | Read-Only] @ host · SSH OK`.

---

## 2. Clipboard Screenshot Vision Paste (`Ctrl+V`) & File Staging

Paste screenshots straight from your laptop clipboard into any remote agent's vision input without manually saving or `scp`-ing files:

1. Take a screenshot on Linux (`xclip`/`wl-paste`/Wayland), macOS, or Windows.
2. Press **`Ctrl+V`** in the composer:
   - If the clipboard contains an image, `ra-tui` encodes it as PNG, displays an inline composer pill (`[Image #1: WxH PNG]`), and lets you type your prompt around it (press `Backspace` on an empty line or remove pills cleanly).
   - If the clipboard contains text, `Ctrl+V` pastes text normally.
3. When you press `Enter`, `ra-tui` streams the PNG over a `Mux v3` `AttachmentUpload` channel to `remote-agentsd` and attaches it as an ACP `ContentBlock::Image`.

---

## 3. Time-Travel Checkpoints (`/undo`, `/rewind`, `/fork`)

Before every remote prompt turn, `remote-agentsd` captures a shadow-Git workspace snapshot (without modifying your real `.git/index` or commit history):

- **`/undo`**: Immediately rolls back both tracked and untracked workspace changes from the latest turn.
- **`/rewind`**: Opens an interactive searchable `ListSelectionView` checkpoint picker listing each turn index, timestamp, and prompt preview. Select any checkpoint (or pass `/rewind <turn>`) to restore the remote workspace cleanly.
- **`/fork <turn> [name]`**: Branches the remote workspace as of `<turn>` into a fresh remote Git worktree so you can explore an alternative implementation path without losing your current checkout.

---

## 4. Remote Port Discovery & `Mux v3` Tunneling (`/ports`, `/open`)

When an agent starts a dev server, notebook, or preview (`:3000`, `:5173`, `:8000`, `:6006`) inside the remote session:

- `remote-agentsd` automatically detects listening sockets from the session's process tree and updates the TUI header/statusline port badges.
- **`/ports`**: Lists all active remote listening ports and currently active local forwards.
- **`/open <remote_port> [local_port]`**: Binds `127.0.0.1:<local_port>` locally and tunnels traffic over `Mux v3` (`TcpTunnel`) to remote `127.0.0.1:<remote_port>` with **zero SSH reconnects** (works even when `AllowTcpForwarding no` is set on the server).
- Set `auto_forward_ports = true` in `[defaults]` of `config.toml` to forward newly discovered ports automatically.

---

## 5. Unfocused Terminal Notifications

When your terminal window is unfocused (tracked via terminal focus-in/focus-out events) and a remote turn finishes (`TurnCompleted`) or pauses for approval (`PermissionRequested`), `ra-tui` emits terminal notifications (`OSC 9` / `OSC 777` / `BEL`) so Ghostty, Kitty, WezTerm, iTerm2, and Windows Terminal alert you immediately.

---

## 6. Mouse Interaction & Drag-Select Auto-Copy

In fullscreen owned-screen mode (`--tui` without `--inline`), `TranscriptView` handles mouse events natively:

| Mouse Action | Behavior |
| :--- | :--- |
| **Mouse Wheel Up / Down** | Smoothly scrolls transcript history; disables auto-follow until scrolling to bottom or pressing `Esc`. |
| **Left-Click + Drag** | Highlights selected transcript lines across turns and code blocks. |
| **Double-Click / Triple-Click** | Selects the clicked word (`double`) or full wrapped line (`triple`). |
| **Shift + Click** | Extends the current selection range cleanly. |
| **Mouse Release (after drag)** | Automatically copies selected text (`CopyOnSelect`) via local OS clipboard, X11 `PRIMARY`, and `OSC 52` fallback, flashing `"Copied"`. |

---

## 7. Interactive `/model`, `/reasoning`, and `/mode` Pickers

Sessions expose live ACP (`config_options`, `modes`) and Codex native (`model/list`) configuration options directly in searchable bottom-pane pickers powered by `ListSelectionView`:

| Command | Action |
| :--- | :--- |
| `/model [id]` | Opens searchable model picker (or switches directly via `/model gpt-5.4`) and chains to reasoning-effort selection if advertised. |
| `/reasoning [level]` | Opens reasoning/thinking effort picker (`low`, `medium`, `high`, `xhigh`, etc.) or switches directly (alias `/effort`). |
| `/mode [id]` | Opens operating mode picker or switches directly. |
| `/usage` | Renders a telemetry card showing active model & effort, context window usage bar, token breakdown (`input`, `cached`, `output`, `reasoning`), rate limit / cost summary, and host/session metadata. |

---

## 8. Complete Slash Command Reference

Type `/` in the composer to open fuzzy slash-command autocomplete (`Up`/`Down` + `Tab`/`Enter`):

| Command | Description |
| :--- | :--- |
| `/model [id]` | Open interactive model picker or switch model directly. |
| `/reasoning [level]` | Open reasoning-effort picker or switch effort level (alias `/effort`). |
| `/mode [id]` | Open agent operating-mode picker or switch mode directly. |
| `/usage` | Render live model, token/context bar, and rate-limit summary card. |
| `/undo` | Roll back the remote workspace (tracked + untracked files) to before the latest turn. |
| `/rewind [turn]` | Open interactive checkpoint picker (or restore directly to `<turn>`). |
| `/fork <turn> [name]` | Fork checkpoint `<turn>` into a fresh remote Git worktree. |
| `/ports` | List discovered remote listening ports and active local `Mux v3` tunnels. |
| `/open <port> [local]` | Forward remote loopback `<port>` to local `127.0.0.1` over `Mux v3`. |
| `/diff` | Fetch and open remote workspace `git diff` (or grouped multi-host diff in `mesh`) in a full-screen pager overlay. |
| `/mounts` | List active local and remote mount points in a Multi-Host Mesh session. |
| `/plan` | Inspect the current agent turn's structured execution plan checklist. |
| `/sessions` | List remote daemon sessions on the host and pick one to attach. |
| `/hosts` | Show discovered/configured SSH hosts and inspect targets. |
| `/takeover` | Reclaim single-writer controller lock when attached as a read-only observer. |
| `/readonly` | Yield write lock and downgrade your attachment to read-only observer mode. |
| `/attach <path>` | Stage a local file or image attachment for upload on prompt submit. |
| `/worktree` | Inspect the active remote workspace, git branch, and worktree context. |
| `/secret` | View local keyring status (`Model B`) without exposing raw secret bytes. |
| `/auth` | Display the session's active authentication mode (use `/secret` for `Model B`). |
| `/audit` | Open the redacted `audit.jsonl` lifecycle log from the remote daemon. |
| `/transcript` | Open the searchable transcript pager overlay (`Ctrl+T` / `Ctrl+O`). |
| `/copy` | Copy the latest assistant response directly to your local clipboard. |
| `/status` | Print connection, session ID, controller, SSH, and daemon telemetry summary. |
| `/clear` | Clear visible transcript view state locally. |
| `/detach` | Detach from the session while leaving the remote agent running on `remote-agentsd`. |
| `/quit` / `/exit` | Quit the TUI client (remote session persists if running). |

---

## 9. `@file` Remote & Multi-Host Workspace Search

- In single-host and `--teleport` sessions, typing `@query` (e.g. `@src/main`) issues a bounded remote fuzzy search against the workspace over the daemon RPC channel (`Up`/`Down`, `Tab`/`Enter` to insert).
- In Multi-Host Mesh (`remote-agents mesh`) sessions, typing `@alias:query` (e.g. `@api:handlers` or `@ui:App.tsx`) searches across mounted remote and local hosts simultaneously.

---

## 10. Keyboard Shortcuts

### Global & Navigation

| Shortcut | Context | Action |
| :--- | :--- | :--- |
| `Ctrl+C` | Turn streaming (controller) | Cancel active agent turn. |
| `Ctrl+C` | Idle or read-only observer | Exit client (remote session persists if detached). |
| `Ctrl+D` | Empty composer | Detach cleanly from remote session. |
| `Esc` | Scrolled up in owned screen | Jump back to latest transcript tail. |
| `Esc` | At latest, turn running (controller) | Cancel active turn. |
| `Ctrl+G` | Main screen | Open remote `git diff` overlay. |
| `Ctrl+S` | Main screen | Open remote sessions switcher overlay. |
| `Ctrl+T` / `Ctrl+O` | Main screen | Open searchable full transcript overlay. |
| `Ctrl+K` | Read-only observer mode | Request single-writer `/takeover` lock. |
| `Ctrl+L` | Main screen | Repaint/clear terminal screen. |
| `PgUp` / `PgDn` | Fullscreen transcript (no popup) | Scroll transcript by page. |

### Composer, History & Overlays

| Shortcut | Context | Action |
| :--- | :--- | :--- |
| `Enter` | Composer | Submit prompt (or select active `/` / `@` popup completion). |
| `Tab` | Turn streaming + non-empty composer | Queue follow-up prompt to dispatch automatically when turn completes. |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+J` | Composer | Insert literal newline without submitting. |
| `Ctrl+V` | Composer | Paste clipboard text **or** stage a clipboard screenshot PNG pill (`[Image #1: WxH PNG]`). |
| `Up` / `Down` | Single-line composer | Navigate previous prompt history. |
| `j` / `k` / `↑` / `↓` | Pager overlays (`/diff`, `/hosts`, `/mounts`, `/audit`, `/transcript`) | Scroll line by line (`PgUp`/`PgDn`, `Ctrl+U`/`Ctrl+D` half-page on static overlays, `g`/`G` top/bottom, `y` copy, `q`/`Esc` close; `/transcript` also supports `/` search and `Ctrl+O` detail toggle). |
