# Terminal User Interface (TUI) Reference

`remote-agents --tui` provides an owned-screen `TranscriptView`, interactive selection pickers (`ListSelectionView`), a copy-on-select clipboard pipeline, and multi-client overlays while staying synchronized with the persistent remote daemon.

---

## 1. Display Modes: Fullscreen (Default) vs. Inline

- **Fullscreen Owned-Screen (default with `--tui`)**: Enters the terminal alternate screen from row `0`, enables terminal mouse capture, and anchors a scrollable `TranscriptView` above a fixed composer and statusline:

```bash
remote-agents --tui run codex gpu-box ~/repos/app
```

- **Inline Scrollback Mode (`--inline`)**: Runs directly inside your terminal's normal scrollback buffer without alternate screen switching or mouse capture:

```bash
remote-agents --tui --inline run codex gpu-box ~/repos/app
```

### Fullscreen Viewport Anatomy

1. **Session Welcome Header Card**: Displays `remote-agents` identity, active agent/model, remote host, workspace path, controller/observer status, and quick shortcut hints.
2. **Scrollable Transcript (`TranscriptView`)**:
   - Unified user prompts, rendered agent Markdown responses, dimmed italic Markdown thought blocks (`◦ ...`), grouped command/tool inspection cells (including `Explored` / `ListFiles`), structured code diffs, and active shimmer status when turns are streaming.
   - Smooth scroll state with a floating `"↓ Jump to latest"` pill whenever you scroll above the live tail, and transient `"Copied"` toast confirmations on selection copy.
3. **Fixed Bottom Pane**:
   - Multi-line composer (`>` prompt) with inline `/command` and `@file` popups, or active bottom-pane modal (interactive `/model` / `/reasoning` / `/mode` picker or permission approval view).
   - **Telemetry Statusline**: Displays `model (effort) · ctx% · [Controller | Read-Only] @ host · SSH OK` (or reconnect status).

---

## 2. Mouse Interaction & Drag-Select Auto-Copy

In fullscreen owned-screen mode (`--tui` without `--inline`), `TranscriptView` handles mouse events natively:

| Mouse Action | Behavior |
| :--- | :--- |
| **Mouse Wheel Up / Down** | Smoothly scrolls transcript history up and down; switches follow mode off until scrolling back to bottom or pressing `Esc`. |
| **Left-Click + Drag** | Highlights selected transcript lines across turns and code blocks. |
| **Double-Click / Triple-Click** | Selects the clicked word (`double`) or full wrapped line (`triple`). |
| **Shift + Click** | Extends the current selection range cleanly. |
| **Mouse Release (after drag)** | Automatically copies selected text (`CopyOnSelect`) using the local OS clipboard, X11 `PRIMARY`, and terminal `OSC 52` escape fallback, flashing the `"Copied"` toast. |

---

## 3. Interactive `/model`, `/reasoning`, and `/mode` Pickers

Sessions expose live ACP (`config_options`, `modes`) and Codex native (`model/list`) configuration options directly in searchable bottom-pane pickers powered by `ListSelectionView`:

| Command | Action |
| :--- | :--- |
| `/model` | Opens an interactive searchable picker listing available models (highlighting the current model). Selecting a model updates `session/set_config_option` and chains to reasoning-effort selection if advertised. |
| `/model <id>` | Directly switches model via RPC without opening the picker (for example `/model gpt-5.4`). |
| `/reasoning` or `/effort` | Opens the interactive picker for reasoning/thinking effort (`low`, `medium`, `high`, `xhigh`, etc.) or accepts an argument directly (`/reasoning high`). |
| `/mode` | Opens the interactive operating mode picker (e.g., permission/agent mode presets exposed by the agent) or accepts `/mode <id>`. |
| `/usage` | Renders a styled telemetry card inside the transcript showing active model & effort, context window usage progress bar, token breakdown (`input`, `cached`, `output`, `reasoning`), rate limit / cost summary (when reported), and host/session metadata. |

---

## 4. Complete Slash Command Reference

Type `/` in the composer to open fuzzy slash-command autocomplete (`Up`/`Down` + `Tab`/`Enter`):

| Command | Description |
| :--- | :--- |
| `/model [id]` | Open interactive model picker or switch model directly. |
| `/reasoning [level]` | Open reasoning-effort picker or switch effort level (alias `/effort`). |
| `/mode [id]` | Open agent operating-mode picker or switch mode directly. |
| `/usage` | Render live model, token/context bar, and rate-limit summary card. |
| `/diff` | Fetch and open remote workspace `git diff` in a full-screen pager overlay. |
| `/plan` | Inspect the current agent turn's structured execution plan checklist. |
| `/sessions` | List remote daemon sessions on the host and pick one to attach. |
| `/hosts` | Show discovered/configured SSH hosts and inspect targets. |
| `/takeover` | Reclaim single-writer controller lock when attached as a read-only observer. |
| `/readonly` | Yield write lock and downgrade your attachment to read-only observer mode. |
| `/attach [id]` | Attach to another session ID (or upload a file attachment when invoked cleanly via composer/CLI). |
| `/worktree` | Inspect or switch git worktree context for isolated parallel edits. |
| `/secret` | View local keyring status (`Model B`) without exposing raw secret bytes. |
| `/auth` | Check remote authentication status across agents (`Model A`). |
| `/audit` | Open the redacted `audit.jsonl` lifecycle log from the remote daemon. |
| `/transcript` | Open the searchable transcript pager overlay (`Ctrl+T` / `Ctrl+O`). |
| `/copy` | Copy the latest assistant response directly to your local clipboard. |
| `/status` | Print connection, session ID, controller, SSH, and daemon telemetry summary. |
| `/clear` | Clear visible transcript view state locally. |
| `/detach` | Detach from the session while leaving the remote agent running on `remote-agentsd`. |
| `/quit` / `/exit` | Quit the TUI client (remote session persists if running). |

---

## 5. `@file` Remote Workspace Search

Typing `@` followed by a query (for example `@src/main`) issues a bounded remote fuzzy search against the workspace over the daemon RPC channel and pops up matching remote paths directly in the composer (`Up`/`Down`, `Tab`/`Enter` to insert).

---

## 6. Keyboard Shortcuts

### Global & Navigation

| Shortcut | Context | Action |
| :--- | :--- | :--- |
| `Ctrl+C` | Turn streaming (controller) | Cancel active agent turn. |
| `Ctrl+C` | Idle or read-only observer | Exit client (remote session stays persisted if detached). |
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
| `Ctrl+V` | Composer | Paste text from local OS clipboard. |
| `Up` / `Down` | Single-line composer | Navigate previous prompt history. |
| `j` / `k` / `↑` / `↓` | Pager overlays (`/diff`, `/transcript`) | Scroll line by line (`PgUp`/`PgDn`, `Ctrl+U`/`Ctrl+D` half-page, `g`/`G` top/bottom, `/` search, `y` copy, `q`/`Esc` close). |
