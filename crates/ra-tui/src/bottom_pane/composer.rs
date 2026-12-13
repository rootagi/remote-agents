//! Multi-line composer built on Codex's real `TextArea`, `PasteBurst`, `CommandPopup`,
//! and `FileSearchPopup`.
//!
//! Features:
//! - Full Codex `TextArea` editing (Emacs/readline cursor/word/line motion, kill/yank, wrapping)
//! - `Shift+Enter` / `Ctrl+J` / `Alt+Enter` newline insertion; `Enter` submits
//! - Bracketed paste & unbracketed `PasteBurst` detection with `[Pasted Content N lines]` badges
//! - Up/Down prompt history navigation
//! - `/command` fuzzy popup (built-ins + remote ACP commands)
//! - `@file` fuzzy popup backed by remote `WorkspaceFileSearch` RPCs
//! - Queued prompts when a turn is active (`Tab` queues / steers)
//! - `[ReadOnly]` guard preserving local navigation commands (`/takeover`, `/diff`, `/sessions`)

use std::collections::HashMap;
use std::time::Duration;
use std::time::Instant;

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ra_proto::AttachmentRef;
use ra_proto::AvailableCommandSummary;
use ra_proto::RemoteFileMatch;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Style;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::StatefulWidgetRef;
use ratatui::widgets::Widget;
use ratatui::widgets::WidgetRef;

use super::command_popup::CommandItem;
use super::command_popup::CommandPopup;
use super::file_search_popup::FileSearchPopup;
use super::paste_burst::CharDecision;
use super::paste_burst::FlushResult;
use super::paste_burst::PasteBurst;
use super::textarea::TextArea;
use super::textarea::TextAreaState;
use crate::render::renderable::Renderable;
use crate::slash_command::SlashCommand;
use crate::slash_command::parse_builtin_slash_command;
use crate::style::accent_color;
use crate::style::secondary_text_style;
use crate::style::user_message_style;

const LARGE_PASTE_LINE_THRESHOLD: usize = 6;
const LARGE_PASTE_CHAR_THRESHOLD: usize = 400;
const MAX_COMPOSER_VIEWPORT_ROWS: u16 = 8;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ComposerAction {
    None,
    SubmittedPrompt(String),
    SubmittedPromptWithAttachments {
        text: String,
        attachments: Vec<AttachmentRef>,
    },
    QueuedPrompt(String),
    BuiltinCommand {
        command: SlashCommand,
        args: String,
    },
    AgentCommand {
        name: String,
        args: String,
    },
    RequestRemoteFileSearch(String),
    PasteClipboard,
    ReadOnlyBlocked,
}

enum ActivePopup {
    None,
    Command(CommandPopup),
    File(FileSearchPopup),
}

pub struct RemoteComposer {
    textarea: TextArea,
    textarea_state: TextAreaState,
    paste_burst: PasteBurst,
    paste_burst_enabled: bool,
    pasted_blocks: HashMap<String, String>,
    next_paste_id: usize,
    staged_attachments: Vec<(String, AttachmentRef)>,
    next_attachment_id: usize,
    popup: ActivePopup,
    agent_commands: Vec<AvailableCommandSummary>,
    history: Vec<String>,
    history_cursor: Option<usize>,
    draft_before_history: String,
    last_file_query: Option<String>,
    readonly: bool,
    task_running: bool,
    placeholder: String,
}

impl Default for RemoteComposer {
    fn default() -> Self {
        Self::new()
    }
}

impl RemoteComposer {
    pub fn new() -> Self {
        Self {
            textarea: TextArea::new(),
            textarea_state: TextAreaState::default(),
            paste_burst: PasteBurst::default(),
            paste_burst_enabled: cfg!(windows),
            pasted_blocks: HashMap::new(),
            next_paste_id: 1,
            staged_attachments: Vec::new(),
            next_attachment_id: 1,
            popup: ActivePopup::None,
            agent_commands: Vec::new(),
            history: Vec::new(),
            history_cursor: None,
            draft_before_history: String::new(),
            last_file_query: None,
            readonly: false,
            task_running: false,
            placeholder:
                "Message remote agent (/ for commands, @ for remote files, Shift+Enter newline)"
                    .to_string(),
        }
    }

    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
        if let ActivePopup::Command(popup) = &mut self.popup {
            popup.set_readonly(readonly);
        }
    }

    pub fn set_task_running(&mut self, running: bool) {
        self.task_running = running;
    }

    pub fn set_agent_commands(&mut self, commands: Vec<AvailableCommandSummary>) {
        self.agent_commands = commands.clone();
        if let ActivePopup::Command(popup) = &mut self.popup {
            popup.set_agent_commands(commands);
        }
    }

    pub fn set_remote_file_matches(&mut self, query: &str, matches: Vec<RemoteFileMatch>) {
        if let ActivePopup::File(popup) = &mut self.popup {
            popup.set_matches(query, matches);
        }
    }

    pub fn is_empty(&self) -> bool {
        self.textarea.is_empty()
    }

    pub fn text(&self) -> &str {
        self.textarea.text()
    }

    pub fn set_text(&mut self, text: &str) {
        self.textarea.set_text_clearing_elements(text);
        self.textarea.set_cursor(text.len());
        self.sync_popups();
    }

    pub fn has_popup(&self) -> bool {
        !matches!(self.popup, ActivePopup::None)
    }

    pub fn dismiss_popup(&mut self) -> bool {
        if self.has_popup() {
            self.popup = ActivePopup::None;
            true
        } else {
            false
        }
    }

    /// Insert a staged remote image attachment badge (`[Image #1: WxH PNG]`) into the composer.
    pub fn attach_staged_image(
        &mut self,
        remote_path: String,
        filename: String,
        mime_type: String,
        width: u32,
        height: u32,
    ) -> String {
        let id = self.next_attachment_id;
        self.next_attachment_id += 1;
        let label = format!("[Image #{id}: {width}x{height} PNG]");
        self.staged_attachments.push((
            label.clone(),
            AttachmentRef {
                remote_path,
                mime_type,
                filename,
            },
        ));
        self.textarea.insert_element(&label);
        self.textarea.insert_str(" ");
        label
    }

    /// Insert a staged remote file attachment badge (`[File #1: name]`) into the composer.
    pub fn attach_staged_file(
        &mut self,
        remote_path: String,
        filename: String,
        mime_type: String,
    ) -> String {
        let id = self.next_attachment_id;
        self.next_attachment_id += 1;
        let label = format!("[File #{id}: {filename}]");
        self.staged_attachments.push((
            label.clone(),
            AttachmentRef {
                remote_path,
                mime_type,
                filename,
            },
        ));
        self.textarea.insert_element(&label);
        self.textarea.insert_str(" ");
        label
    }

    /// Insert pasted text (from bracketed paste or `Ctrl+V`), collapsing large pastes into an atomic badge.
    pub fn handle_paste(&mut self, pasted: String) -> ComposerAction {
        let normalized = pasted.replace("\r\n", "\n").replace('\r', "\n");
        if normalized.is_empty() {
            return ComposerAction::None;
        }
        let line_count = normalized.lines().count().max(1);
        if line_count >= LARGE_PASTE_LINE_THRESHOLD
            || normalized.len() >= LARGE_PASTE_CHAR_THRESHOLD
        {
            let id = self.next_paste_id;
            self.next_paste_id += 1;
            let label = format!("[Pasted Content {line_count} lines #{id}]");
            self.pasted_blocks.insert(label.clone(), normalized);
            self.textarea.insert_element(&label);
        } else {
            self.textarea.insert_str(&normalized);
        }
        self.sync_popups()
    }

    /// Flush any pending unbracketed paste burst if its idle timeout has elapsed.
    pub fn flush_paste_burst_if_due(&mut self, now: Instant) -> ComposerAction {
        match self.paste_burst.flush_if_due(now) {
            FlushResult::Paste(text) => self.handle_paste(text),
            FlushResult::Typed(ch) => {
                self.textarea.insert_str(&ch.to_string());
                self.sync_popups()
            }
            FlushResult::None => ComposerAction::None,
        }
    }

    pub fn recommended_paste_flush_delay(&self) -> Duration {
        PasteBurst::recommended_flush_delay()
    }

    pub fn handle_key_event(&mut self, key: KeyEvent) -> ComposerAction {
        let now = Instant::now();

        // Popup navigation takes priority while open
        match &mut self.popup {
            ActivePopup::Command(popup) => match (key.code, key.modifiers) {
                (KeyCode::Up, _) => {
                    popup.move_up();
                    return ComposerAction::None;
                }
                (KeyCode::Down, _) => {
                    popup.move_down();
                    return ComposerAction::None;
                }
                (KeyCode::Esc, _) => {
                    self.popup = ActivePopup::None;
                    return ComposerAction::None;
                }
                (KeyCode::Tab, _) => {
                    if let Some(item) = popup.selected_item() {
                        let suffix = if item.supports_inline_args() { " " } else { "" };
                        let completed = format!("/{}{suffix}", item.name().trim_start_matches('/'));
                        self.textarea.set_text_clearing_elements(&completed);
                        self.textarea.set_cursor(completed.len());
                        self.popup = ActivePopup::None;
                    }
                    return ComposerAction::None;
                }
                (KeyCode::Enter, KeyModifiers::NONE) => {
                    if let Some(item) = popup.selected_item() {
                        return self.dispatch_selected_command(item);
                    }
                }
                _ => {}
            },
            ActivePopup::File(popup) => match (key.code, key.modifiers) {
                (KeyCode::Up, _) => {
                    popup.move_up();
                    return ComposerAction::None;
                }
                (KeyCode::Down, _) => {
                    popup.move_down();
                    return ComposerAction::None;
                }
                (KeyCode::Esc, _) => {
                    self.popup = ActivePopup::None;
                    return ComposerAction::None;
                }
                (KeyCode::Tab, _) | (KeyCode::Enter, KeyModifiers::NONE) => {
                    if let Some(matched) = popup.selected_match().cloned() {
                        self.complete_at_mention(&matched.path);
                        self.popup = ActivePopup::None;
                        return ComposerAction::None;
                    }
                }
                _ => {}
            },
            ActivePopup::None => {}
        }

        // Ctrl+V clipboard paste trigger
        if key.code == KeyCode::Char('v') && key.modifiers == KeyModifiers::CONTROL {
            return ComposerAction::PasteClipboard;
        }

        // Newline bindings: Shift+Enter, Alt+Enter, Ctrl+J
        if (key.code == KeyCode::Enter
            && (key.modifiers.contains(KeyModifiers::SHIFT)
                || key.modifiers.contains(KeyModifiers::ALT)))
            || (key.code == KeyCode::Char('j') && key.modifiers == KeyModifiers::CONTROL)
        {
            self.textarea.insert_str("\n");
            return self.sync_popups();
        }

        // Tab queues when a task is running and composer has text
        if key.code == KeyCode::Tab && key.modifiers == KeyModifiers::NONE && self.task_running {
            if !self.textarea.text().trim().is_empty() {
                return self.submit_current(/*queue*/ true);
            }
            return ComposerAction::None;
        }

        // Enter submits
        if key.code == KeyCode::Enter && key.modifiers == KeyModifiers::NONE {
            if self.paste_burst_enabled
                && self.paste_burst.is_active()
                && self.paste_burst.append_control_char_if_active('\n', now)
            {
                return ComposerAction::None;
            }
            return self.submit_current(/*queue*/ false);
        }

        // Prompt history Up/Down when cursor is on first/last line and no popup is active
        if key.code == KeyCode::Up
            && key.modifiers == KeyModifiers::NONE
            && !self.textarea.text().contains('\n')
            && self.navigate_history_up()
        {
            return ComposerAction::None;
        }
        if key.code == KeyCode::Down
            && key.modifiers == KeyModifiers::NONE
            && self.history_cursor.is_some()
            && self.navigate_history_down()
        {
            return ComposerAction::None;
        }

        // Unbracketed paste-burst detection for plain characters (zero-hold on Unix/non-burst typing)
        if self.paste_burst_enabled
            && let KeyCode::Char(c) = key.code
            && (key.modifiers == KeyModifiers::NONE || key.modifiers == KeyModifiers::SHIFT)
        {
            if let Some(decision) = self.paste_burst.on_plain_char_no_hold(now) {
                match decision {
                    CharDecision::BufferAppend => {
                        self.paste_burst.append_char_to_buffer(c, now);
                        return ComposerAction::None;
                    }
                    CharDecision::BeginBuffer { retro_chars } => {
                        let cursor = self.textarea.cursor();
                        let start = super::paste_burst::retro_start_index(
                            &self.textarea.text()[..cursor],
                            retro_chars as usize,
                        );
                        let mut grabbed = self.textarea.text()[start..cursor].to_string();
                        grabbed.push(c);
                        self.textarea.replace_range(start..cursor, "");
                        self.paste_burst.begin_with_retro_grabbed(grabbed, now);
                        return ComposerAction::None;
                    }
                    CharDecision::BeginBufferFromPending | CharDecision::RetainFirstChar => {
                        return ComposerAction::None;
                    }
                }
            }
        } else if self.paste_burst_enabled
            && let Some(pasted) = self.paste_burst.flush_before_modified_input()
        {
            let _ = self.handle_paste(pasted);
        }

        // Delegate editing to Codex's real TextArea
        self.textarea.input(key);
        self.history_cursor = None;
        self.sync_popups()
    }

    fn dispatch_selected_command(&mut self, item: CommandItem) -> ComposerAction {
        match item {
            CommandItem::Builtin(cmd) => {
                if cmd.supports_inline_args() {
                    let completed = format!("/{} ", cmd.command());
                    let existing = self.textarea.text().trim();
                    if let Some((parsed, args)) = parse_builtin_slash_command(existing)
                        && parsed == cmd
                        && !args.is_empty()
                    {
                        let args = args.to_string();
                        self.clear_after_submit();
                        if self.readonly && !cmd.allowed_in_readonly() {
                            return ComposerAction::ReadOnlyBlocked;
                        }
                        return ComposerAction::BuiltinCommand { command: cmd, args };
                    }
                    // Commands with interactive pickers/overlays run directly with no args
                    if matches!(
                        cmd,
                        SlashCommand::Diff
                            | SlashCommand::Sessions
                            | SlashCommand::Audit
                            | SlashCommand::Secret
                            | SlashCommand::Model
                            | SlashCommand::Reasoning
                            | SlashCommand::Mode
                            | SlashCommand::Toc
                            | SlashCommand::Copy
                            | SlashCommand::Export
                    ) {
                        self.clear_after_submit();
                        if self.readonly && !cmd.allowed_in_readonly() {
                            return ComposerAction::ReadOnlyBlocked;
                        }
                        return ComposerAction::BuiltinCommand {
                            command: cmd,
                            args: String::new(),
                        };
                    }
                    self.textarea.set_text_clearing_elements(&completed);
                    self.textarea.set_cursor(completed.len());
                    self.popup = ActivePopup::None;
                    ComposerAction::None
                } else {
                    self.clear_after_submit();
                    if self.readonly && !cmd.allowed_in_readonly() {
                        return ComposerAction::ReadOnlyBlocked;
                    }
                    ComposerAction::BuiltinCommand {
                        command: cmd,
                        args: String::new(),
                    }
                }
            }
            CommandItem::Agent(agent_cmd) => {
                if self.readonly {
                    return ComposerAction::ReadOnlyBlocked;
                }
                let name = agent_cmd.name.trim_start_matches('/').to_string();
                self.clear_after_submit();
                ComposerAction::AgentCommand {
                    name,
                    args: String::new(),
                }
            }
        }
    }

    fn submit_current(&mut self, queue: bool) -> ComposerAction {
        let expanded = self.expand_pasted_blocks(self.textarea.text());
        let trimmed = expanded.trim();
        if trimmed.is_empty() {
            return ComposerAction::None;
        }

        if let Some((cmd, args)) = parse_builtin_slash_command(trimmed) {
            let args = args.to_string();
            if self.readonly && !cmd.allowed_in_readonly() {
                return ComposerAction::ReadOnlyBlocked;
            }
            self.record_history(trimmed.to_string());
            self.clear_after_submit();
            return ComposerAction::BuiltinCommand { command: cmd, args };
        }

        if let Some(rest) = trimmed.strip_prefix('/') {
            let (name, args) = match rest.find(char::is_whitespace) {
                Some(idx) => (&rest[..idx], rest[idx..].trim()),
                None => (rest, ""),
            };
            if self
                .agent_commands
                .iter()
                .any(|c| c.name.trim_start_matches('/') == name)
            {
                if self.readonly {
                    return ComposerAction::ReadOnlyBlocked;
                }
                let name = name.to_string();
                let args = args.to_string();
                self.record_history(trimmed.to_string());
                self.clear_after_submit();
                return ComposerAction::AgentCommand { name, args };
            }
        }

        if self.readonly {
            return ComposerAction::ReadOnlyBlocked;
        }

        // Collect staged attachments whose pills are still present in the composer text.
        let mut active_attachments = Vec::new();
        let mut cleaned_prompt = trimmed.to_string();
        for (label, att) in &self.staged_attachments {
            if cleaned_prompt.contains(label) {
                active_attachments.push(att.clone());
                cleaned_prompt = cleaned_prompt.replace(label, "");
            }
        }
        let final_text = cleaned_prompt.trim().to_string();

        if !active_attachments.is_empty() {
            let prompt_text = if final_text.is_empty() {
                "Analyze the attached image(s) / file(s).".to_string()
            } else {
                final_text
            };
            self.record_history(trimmed.to_string());
            self.clear_after_submit();
            return ComposerAction::SubmittedPromptWithAttachments {
                text: prompt_text,
                attachments: active_attachments,
            };
        }

        let prompt = trimmed.to_string();
        self.record_history(prompt.clone());
        self.clear_after_submit();
        if queue || self.task_running {
            ComposerAction::QueuedPrompt(prompt)
        } else {
            ComposerAction::SubmittedPrompt(prompt)
        }
    }

    fn expand_pasted_blocks(&self, raw: &str) -> String {
        let mut out = raw.to_string();
        for (label, content) in &self.pasted_blocks {
            out = out.replace(label, content);
        }
        out
    }

    fn record_history(&mut self, entry: String) {
        if self.history.last().is_some_and(|last| last == &entry) {
            return;
        }
        self.history.push(entry);
        if self.history.len() > 200 {
            self.history.remove(0);
        }
    }

    fn clear_after_submit(&mut self) {
        self.textarea.set_text_clearing_elements("");
        self.pasted_blocks.clear();
        self.staged_attachments.clear();
        self.popup = ActivePopup::None;
        self.history_cursor = None;
        self.draft_before_history.clear();
        self.last_file_query = None;
    }

    fn navigate_history_up(&mut self) -> bool {
        if self.history.is_empty() {
            return false;
        }
        let next_idx = match self.history_cursor {
            None => {
                self.draft_before_history = self.textarea.text().to_string();
                self.history.len() - 1
            }
            Some(0) => 0,
            Some(idx) => idx - 1,
        };
        self.history_cursor = Some(next_idx);
        let text = self.history[next_idx].clone();
        self.textarea.set_text_clearing_elements(&text);
        self.textarea.set_cursor(text.len());
        true
    }

    fn navigate_history_down(&mut self) -> bool {
        let Some(idx) = self.history_cursor else {
            return false;
        };
        if idx + 1 < self.history.len() {
            let next_idx = idx + 1;
            self.history_cursor = Some(next_idx);
            let text = self.history[next_idx].clone();
            self.textarea.set_text_clearing_elements(&text);
            self.textarea.set_cursor(text.len());
        } else {
            self.history_cursor = None;
            let draft = std::mem::take(&mut self.draft_before_history);
            self.textarea.set_text_clearing_elements(&draft);
            self.textarea.set_cursor(draft.len());
        }
        true
    }

    fn current_at_token(&self) -> Option<(usize, usize, String)> {
        let text = self.textarea.text();
        let cursor = self.textarea.cursor().min(text.len());
        let before = &text[..cursor];
        let token_start = before
            .rfind(|c: char| c.is_whitespace())
            .map(|i| i + 1)
            .unwrap_or(0);
        let token = &before[token_start..];
        let query = token.strip_prefix('@')?;
        Some((token_start, cursor, query.to_string()))
    }

    fn complete_at_mention(&mut self, path: &str) {
        let Some((start, end, _)) = self.current_at_token() else {
            return;
        };
        let replacement = format!("@{path} ");
        let mut updated = self.textarea.text().to_string();
        updated.replace_range(start..end, &replacement);
        let new_cursor = start + replacement.len();
        self.textarea.set_text_clearing_elements(&updated);
        self.textarea.set_cursor(new_cursor);
    }

    fn sync_popups(&mut self) -> ComposerAction {
        let text = self.textarea.text().to_string();

        // Check leading `/command`
        if text.starts_with('/') && !text.contains('\n') && !text.contains(' ') {
            let mut popup = match std::mem::replace(&mut self.popup, ActivePopup::None) {
                ActivePopup::Command(p) => p,
                _ => {
                    let mut p = CommandPopup::new();
                    p.set_agent_commands(self.agent_commands.clone());
                    p.set_readonly(self.readonly);
                    p
                }
            };
            popup.on_composer_text_change(&text);
            self.popup = ActivePopup::Command(popup);
            self.last_file_query = None;
            return ComposerAction::None;
        }

        // Check `@file` mention at cursor
        if let Some((_, _, query)) = self.current_at_token() {
            let mut popup = match std::mem::replace(&mut self.popup, ActivePopup::None) {
                ActivePopup::File(p) => p,
                _ => FileSearchPopup::new(),
            };
            popup.set_query(&query);
            self.popup = ActivePopup::File(popup);
            if self.last_file_query.as_deref() != Some(query.as_str()) {
                self.last_file_query = Some(query.clone());
                return ComposerAction::RequestRemoteFileSearch(query);
            }
            return ComposerAction::None;
        }

        self.popup = ActivePopup::None;
        self.last_file_query = None;
        ComposerAction::None
    }

    fn popup_height(&self, width: u16) -> u16 {
        match &self.popup {
            ActivePopup::None => 0,
            ActivePopup::Command(p) => p.calculate_required_height(width),
            ActivePopup::File(p) => p.calculate_required_height(width),
        }
    }

    fn textarea_height(&self, width: u16) -> u16 {
        let inner_w = width.saturating_sub(3).max(1);
        self.textarea
            .desired_height(inner_w)
            .clamp(1, MAX_COMPOSER_VIEWPORT_ROWS)
    }

    pub fn render_with_state(&mut self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }

        let reserved_input = self.textarea_height(area.width).max(1);
        let popup_h = self
            .popup_height(area.width)
            .min(area.height.saturating_sub(reserved_input));
        let mut y = area.y;

        if popup_h > 0 {
            let popup_area = Rect::new(area.x, y, area.width, popup_h);
            match &self.popup {
                ActivePopup::Command(p) => p.render_ref(popup_area, buf),
                ActivePopup::File(p) => p.render_ref(popup_area, buf),
                ActivePopup::None => {}
            }
            y = y.saturating_add(popup_h);
        }

        let remaining = area.bottom().saturating_sub(y);
        if remaining == 0 {
            return;
        }

        let input_h = self.textarea_height(area.width).min(remaining);
        let input_band = Rect::new(area.x, y, area.width, input_h);

        // Codex-style subtle composer surface shading + accent chevron gutter
        let surface_style = user_message_style();
        for row in input_band.top()..input_band.bottom() {
            for col in input_band.left()..input_band.right() {
                buf[(col, row)].set_style(surface_style);
            }
        }

        let gutter = if self.readonly {
            Span::styled(
                "⊘ ",
                Style::default().fg(ratatui::style::Color::Yellow).bold(),
            )
        } else {
            Span::styled("› ", Style::default().fg(accent_color()).bold())
        };
        Line::from(gutter).render(
            Rect::new(input_band.x, input_band.y, 2.min(input_band.width), 1),
            buf,
        );

        let text_area = Rect::new(
            input_band.x.saturating_add(2),
            input_band.y,
            input_band.width.saturating_sub(3),
            input_band.height,
        );

        if self.textarea.is_empty() {
            let hint = if self.readonly {
                "[ReadOnly Observer] Run /takeover to send prompts (Ctrl+S sessions, Ctrl+G diff, Ctrl+T transcript)"
            } else {
                self.placeholder.as_str()
            };
            Line::from(Span::styled(hint, secondary_text_style()))
                .render(Rect::new(text_area.x, text_area.y, text_area.width, 1), buf);
        } else {
            StatefulWidgetRef::render_ref(
                &&self.textarea,
                text_area,
                buf,
                &mut self.textarea_state,
            );
        }
    }

    pub fn cursor_position(&self, area: Rect) -> Option<(u16, u16)> {
        let reserved_input = self.textarea_height(area.width).max(1);
        let popup_h = self
            .popup_height(area.width)
            .min(area.height.saturating_sub(reserved_input));
        let y = area.y.saturating_add(popup_h);
        let remaining = area.bottom().saturating_sub(y);
        if remaining == 0 {
            return None;
        }
        let input_h = self.textarea_height(area.width).min(remaining);
        let text_area = Rect::new(
            area.x.saturating_add(2),
            y,
            area.width.saturating_sub(3),
            input_h,
        );
        self.textarea
            .cursor_pos_with_state(text_area, self.textarea_state)
    }
}

impl Renderable for RemoteComposer {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let reserved_input = self.textarea_height(area.width).max(1);
        let popup_h = self
            .popup_height(area.width)
            .min(area.height.saturating_sub(reserved_input));
        let mut y = area.y;
        if popup_h > 0 {
            let popup_area = Rect::new(area.x, y, area.width, popup_h);
            match &self.popup {
                ActivePopup::Command(p) => p.render_ref(popup_area, buf),
                ActivePopup::File(p) => p.render_ref(popup_area, buf),
                ActivePopup::None => {}
            }
            y = y.saturating_add(popup_h);
        }
        let remaining = area.bottom().saturating_sub(y);
        if remaining == 0 {
            return;
        }
        let input_h = self.textarea_height(area.width).min(remaining);
        let input_band = Rect::new(area.x, y, area.width, input_h);
        let surface_style = user_message_style();
        for row in input_band.top()..input_band.bottom() {
            for col in input_band.left()..input_band.right() {
                buf[(col, row)].set_style(surface_style);
            }
        }
        let gutter = if self.readonly {
            Span::styled(
                "⊘ ",
                Style::default().fg(ratatui::style::Color::Yellow).bold(),
            )
        } else {
            Span::styled("› ", Style::default().fg(accent_color()).bold())
        };
        Line::from(gutter).render(
            Rect::new(input_band.x, input_band.y, 2.min(input_band.width), 1),
            buf,
        );
        let text_area = Rect::new(
            input_band.x.saturating_add(2),
            input_band.y,
            input_band.width.saturating_sub(3),
            input_band.height,
        );
        if self.textarea.is_empty() {
            let hint = if self.readonly {
                "[ReadOnly Observer] Run /takeover to send prompts"
            } else {
                self.placeholder.as_str()
            };
            Line::from(Span::styled(hint, secondary_text_style()))
                .render(Rect::new(text_area.x, text_area.y, text_area.width, 1), buf);
        } else {
            let mut state = self.textarea_state;
            StatefulWidgetRef::render_ref(&&self.textarea, text_area, buf, &mut state);
        }
    }

    fn desired_height(&self, width: u16) -> u16 {
        self.popup_height(width) + self.textarea_height(width)
    }

    fn cursor_pos(&self, area: Rect) -> Option<(u16, u16)> {
        self.cursor_position(area)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opens_command_and_file_popups_and_submits_prompts() {
        let mut composer = RemoteComposer::new();
        composer.handle_key_event(KeyEvent::new(KeyCode::Char('/'), KeyModifiers::NONE));
        assert!(composer.has_popup());

        composer.handle_key_event(KeyEvent::new(KeyCode::Char('d'), KeyModifiers::NONE));
        composer.handle_key_event(KeyEvent::new(KeyCode::Char('i'), KeyModifiers::NONE));
        composer.handle_key_event(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        composer.handle_key_event(KeyEvent::new(KeyCode::Char('f'), KeyModifiers::NONE));
        let action = composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            action,
            ComposerAction::BuiltinCommand {
                command: SlashCommand::Diff,
                args: String::new(),
            }
        );

        let req = composer.handle_paste("check @src/ma".into());
        assert_eq!(
            req,
            ComposerAction::RequestRemoteFileSearch("src/ma".into())
        );
        composer.set_remote_file_matches(
            "src/ma",
            vec![RemoteFileMatch {
                path: "src/main.rs".into(),
                score: 100,
                indices: None,
            }],
        );
        composer.handle_key_event(KeyEvent::new(KeyCode::Tab, KeyModifiers::NONE));
        assert_eq!(composer.text(), "check @src/main.rs ");
        let submitted =
            composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            submitted,
            ComposerAction::SubmittedPrompt("check @src/main.rs".into())
        );
    }

    #[test]
    fn collapses_large_paste_and_expands_on_submit() {
        let mut composer = RemoteComposer::new();
        let large = (0..10)
            .map(|i| format!("line {i}"))
            .collect::<Vec<_>>()
            .join("\n");
        composer.handle_paste(large.clone());
        assert!(composer.text().contains("[Pasted Content 10 lines #1]"));
        let action = composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(action, ComposerAction::SubmittedPrompt(large));
    }

    #[test]
    fn stages_clipboard_image_pill_and_submits_with_attachment_ref() {
        let mut composer = RemoteComposer::new();
        let pill = composer.attach_staged_image(
            "/home/u/.local/state/remote-agents/s1/shot.png".into(),
            "clipboard-1280x720.png".into(),
            "image/png".into(),
            1280,
            720,
        );
        assert_eq!(pill, "[Image #1: 1280x720 PNG]");
        assert!(composer.text().contains("[Image #1: 1280x720 PNG]"));
        composer.handle_paste("fix this layout bug".into());
        let action = composer.handle_key_event(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        match action {
            ComposerAction::SubmittedPromptWithAttachments { text, attachments } => {
                assert_eq!(text, "fix this layout bug");
                assert_eq!(attachments.len(), 1);
                assert_eq!(attachments[0].mime_type, "image/png");
                assert_eq!(
                    attachments[0].remote_path,
                    "/home/u/.local/state/remote-agents/s1/shot.png"
                );
            }
            other => panic!("unexpected action: {other:?}"),
        }
    }
}
