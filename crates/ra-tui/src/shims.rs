//! Thin compatibility shims for Codex-derived TUI modules.
//! Keeps copied rendering, markdown, wrapping, and terminal files clean with minimal surgical edits.

#![allow(dead_code, unused_imports, unused_variables)]

use std::path::{Path, PathBuf};

pub(crate) mod codex_config {
    pub(crate) mod types {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum NotificationCondition {
            #[default]
            Unfocused,
            Always,
        }

        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum NotificationMethod {
            #[default]
            Auto,
            Osc9,
            Osc777,
            Bel,
        }

        impl std::fmt::Display for NotificationMethod {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                write!(f, "{self:?}")
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct TuiRendering {
            pub tables: bool,
            pub math: bool,
            pub mermaid: bool,
            pub lists: bool,
        }

        impl Default for TuiRendering {
            fn default() -> Self {
                Self {
                    tables: true,
                    math: true,
                    mermaid: true,
                    lists: true,
                }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct TuiEffects {
            pub shimmer: bool,
            pub progress: bool,
        }

        impl Default for TuiEffects {
            fn default() -> Self {
                Self {
                    shimmer: true,
                    progress: true,
                }
            }
        }

        pub use crate::tui_keymap::*;

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct Tui {
            pub animations: bool,
            pub effects: TuiEffects,
            pub show_tooltips: bool,
            pub keymap: TuiKeymap,
        }

        impl Default for Tui {
            fn default() -> Self {
                Self {
                    animations: true,
                    effects: TuiEffects::default(),
                    show_tooltips: false,
                    keymap: TuiKeymap::default(),
                }
            }
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum AltScreenMode {
            Auto,
            Always,
            Never,
        }

        pub const DEFAULT_TERMINAL_RESIZE_REFLOW_FALLBACK_MAX_ROWS: usize = 250;
    }
}

pub(crate) mod codex_protocol {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub struct ThreadId(pub uuid::Uuid);

    impl ThreadId {
        pub fn new() -> Self {
            Self(uuid::Uuid::new_v4())
        }
        pub fn from_string(s: &str) -> Result<Self, uuid::Error> {
            Ok(Self(uuid::Uuid::parse_str(s)?))
        }
    }

    impl std::fmt::Display for ThreadId {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.fmt(f)
        }
    }

    pub mod user_input {
        use std::ops::Range;

        pub const MAX_USER_INPUT_TEXT_CHARS: usize = 512 * 1024;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub struct ByteRange {
            pub start: usize,
            pub end: usize,
        }

        impl From<Range<usize>> for ByteRange {
            fn from(range: Range<usize>) -> Self {
                Self {
                    start: range.start,
                    end: range.end,
                }
            }
        }

        impl ByteRange {
            pub fn as_range(self) -> Range<usize> {
                self.start..self.end
            }
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct TextElement {
            pub byte_range: ByteRange,
            pub placeholder: Option<String>,
        }

        impl TextElement {
            pub fn new(byte_range: ByteRange, placeholder: Option<String>) -> Self {
                Self {
                    byte_range,
                    placeholder,
                }
            }

            pub fn placeholder<'a>(&'a self, message: &'a str) -> Option<&'a str> {
                self.placeholder
                    .as_deref()
                    .or_else(|| message.get(self.byte_range.start..self.byte_range.end))
            }
        }
    }

    pub mod parse_command {
        use std::path::PathBuf;

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub enum ParsedCommand {
            Read {
                cmd: String,
                name: String,
                path: PathBuf,
            },
            ListFiles {
                cmd: String,
                path: Option<String>,
            },
            Search {
                cmd: String,
                query: Option<String>,
                path: Option<String>,
            },
            Unknown {
                cmd: String,
            },
        }
    }

    pub mod account {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum PlanType {
            Free,
            Plus,
            Pro,
            Team,
            Enterprise,
            Edu,
            Unknown,
        }
    }

    pub mod approvals {
        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub struct ExecPolicyAmendment {
            pub command: Vec<String>,
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub struct NetworkPolicyAmendment {
            pub host: String,
            pub action: NetworkPolicyRuleAction,
        }

        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum NetworkPolicyRuleAction {
            #[default]
            Allow,
            Deny,
        }
    }

    pub mod items {
        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub struct AsyncUserInputQuestion {
            pub id: String,
            pub title: String,
        }
    }

    pub mod models {
        use std::path::PathBuf;

        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum MessagePhase {
            Commentary,
            PartialAnswer,
            FinalAnswer,
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub enum ManagedFileSystemPermissions {
            #[default]
            Restricted,
            Unrestricted,
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub enum PermissionProfile {
            #[default]
            Disabled,
            Managed {
                file_system: ManagedFileSystemPermissions,
                network: super::permissions::NetworkSandboxPolicy,
            },
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub struct NetworkPermissions {
            pub enabled: Option<bool>,
        }

        pub fn local_image_label_text(index: usize) -> String {
            format!("[Image #{index}]")
        }
    }

    pub mod openai_models {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum ReasoningEffort {
            None,
            Minimal,
            Low,
            #[default]
            Medium,
            High,
            XHigh,
        }

        impl ReasoningEffort {
            pub fn as_str(&self) -> &'static str {
                match self {
                    Self::None => "none",
                    Self::Minimal => "minimal",
                    Self::Low => "low",
                    Self::Medium => "medium",
                    Self::High => "high",
                    Self::XHigh => "xhigh",
                }
            }
        }

        impl std::fmt::Display for ReasoningEffort {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                let label = match self {
                    Self::None => "none",
                    Self::Minimal => "minimal",
                    Self::Low => "low",
                    Self::Medium => "medium",
                    Self::High => "high",
                    Self::XHigh => "xhigh",
                };
                f.write_str(label)
            }
        }
    }

    pub mod permissions {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum NetworkSandboxPolicy {
            #[default]
            Restricted,
            Enabled,
        }
    }

    pub mod plan_tool {
        #[derive(Clone, Copy, Debug, PartialEq, Eq)]
        pub enum StepStatus {
            Pending,
            InProgress,
            Completed,
        }

        #[derive(Clone, Debug, PartialEq, Eq)]
        pub struct PlanItemArg {
            pub step: String,
            pub status: StepStatus,
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub struct UpdatePlanArgs {
            pub explanation: Option<String>,
            pub plan: Vec<PlanItemArg>,
        }
    }

    pub mod protocol {
        #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
        pub enum AskForApproval {
            #[default]
            OnRequest,
            UnlessTrusted,
            OnFailure,
            Never,
        }

        #[derive(Clone, Debug, Default, PartialEq, Eq)]
        pub enum SandboxPolicy {
            #[default]
            ReadOnly,
            WorkspaceWrite,
            DangerFullAccess,
        }
    }

    pub mod num_format {
        pub fn format_with_separators(value: i64) -> String {
            let neg = value < 0;
            let s = value.unsigned_abs().to_string();
            let mut out = String::with_capacity(s.len() + s.len() / 3 + 1);
            if neg {
                out.push('-');
            }
            for (i, ch) in s.chars().enumerate() {
                if i > 0 && (s.len() - i).is_multiple_of(3) {
                    out.push(',');
                }
                out.push(ch);
            }
            out
        }
    }
}

pub(crate) mod codex_utils_absolute_path {
    use std::path::{Path, PathBuf};

    #[derive(Clone, Debug, PartialEq, Eq, Hash)]
    pub struct AbsolutePathBuf(PathBuf);

    impl AbsolutePathBuf {
        pub fn from_absolute_path(path: impl AsRef<Path>) -> std::io::Result<Self> {
            let p = path.as_ref();
            if p.is_absolute() {
                Ok(Self(p.to_path_buf()))
            } else {
                Ok(Self(std::env::current_dir()?.join(p)))
            }
        }

        pub fn as_path(&self) -> &Path {
            &self.0
        }

        pub fn to_path_buf(&self) -> PathBuf {
            self.0.clone()
        }
    }

    impl AsRef<Path> for AbsolutePathBuf {
        fn as_ref(&self) -> &Path {
            &self.0
        }
    }

    impl std::ops::Deref for AbsolutePathBuf {
        type Target = Path;
        fn deref(&self) -> &Self::Target {
            &self.0
        }
    }

    impl std::fmt::Display for AbsolutePathBuf {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.0.display().fmt(f)
        }
    }
}

pub(crate) mod codex_utils_path {
    use std::path::{Path, PathBuf};

    pub fn normalize_for_native_workdir(path: &Path) -> PathBuf {
        path.to_path_buf()
    }

    pub fn system_executable(name: &str) -> Option<PathBuf> {
        Some(PathBuf::from(name))
    }

    pub fn linux_system_executable(name: &str) -> Option<PathBuf> {
        Some(PathBuf::from(name))
    }

    pub fn system_path() -> std::io::Result<std::ffi::OsString> {
        std::env::var_os("PATH")
            .ok_or_else(|| std::io::Error::new(std::io::ErrorKind::NotFound, "PATH unset"))
    }
}

pub(crate) mod codex_utils_path_uri {
    use std::path::Path;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct LegacyAppPathString(pub String);

    impl LegacyAppPathString {
        pub fn from_string(s: String) -> Self {
            Self(s)
        }
        pub fn as_str(&self) -> &str {
            &self.0
        }
        pub fn into_string(self) -> String {
            self.0
        }
        pub fn render_for_ui(&self) -> String {
            self.0.clone()
        }
        pub fn to_inferred_path_uri(&self) -> Option<PathUri> {
            Some(PathUri(self.0.clone()))
        }
        pub fn to_inferred_abs_path(
            &self,
        ) -> Option<super::codex_utils_absolute_path::AbsolutePathBuf> {
            super::codex_utils_absolute_path::AbsolutePathBuf::from_absolute_path(&self.0).ok()
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum PathConvention {
        Posix,
        Windows,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct PathUri(String);

    impl PathUri {
        pub fn parse(raw: &str) -> Result<Self, ()> {
            let url = url::Url::parse(raw).map_err(|_| ())?;
            if url.scheme() != "file" {
                return Err(());
            }
            Ok(Self(url.path().to_string()))
        }

        pub fn from_abs_path(path: &Path) -> Result<Self, ()> {
            Ok(Self(path.display().to_string()))
        }

        pub fn basename(&self) -> Option<String> {
            Path::new(&self.0)
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
        }

        pub fn inferred_native_path_string(&self) -> String {
            urlencoding::decode(&self.0)
                .map(|c| c.into_owned())
                .unwrap_or_else(|_| self.0.clone())
        }

        pub fn infer_path_convention(&self) -> Option<PathConvention> {
            if self.0.starts_with('/') && self.0.as_bytes().get(2) == Some(&b':') {
                Some(PathConvention::Windows)
            } else {
                Some(PathConvention::Posix)
            }
        }
    }
}

pub(crate) mod codex_git_utils {
    use std::path::{Path, PathBuf};

    pub fn get_git_repo_root(path: &Path) -> Option<PathBuf> {
        let mut cur = if path.is_file() { path.parent()? } else { path };
        loop {
            if cur.join(".git").exists() {
                return Some(cur.to_path_buf());
            }
            cur = cur.parent()?;
        }
    }
}

pub(crate) mod codex_shell_command {
    pub mod parse_command {
        pub fn extract_shell_command(command: &[String]) -> Option<(&str, &str)> {
            if command.len() >= 3 && (command[1] == "-lc" || command[1] == "-c") {
                Some((&command[0], &command[2]))
            } else {
                None
            }
        }
    }

    pub mod bash {
        pub fn extract_bash_command(command: &[String]) -> Option<(&str, &str)> {
            super::parse_command::extract_shell_command(command)
        }
    }
}

pub(crate) mod pets {
    use ratatui::layout::Rect;
    use std::io::Write;

    pub const FIRST_PET_SLOT: u16 = 0;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum ImageProtocol {
        Kitty,
        KittyLocalFile,
        Sixel,
    }

    impl ImageProtocol {
        pub fn survives_history_insertion(self) -> bool {
            self == Self::Kitty
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum KittyPlacement {
        Virtual(u32),
        Cursor(u32),
    }

    #[derive(Debug, Default)]
    pub struct PetImageRenderState;

    #[derive(Debug)]
    pub enum PetImageRenderError {
        Terminal(std::io::Error),
        Asset(String),
    }

    impl std::fmt::Display for PetImageRenderError {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self {
                Self::Terminal(e) => write!(f, "{e}"),
                Self::Asset(s) => write!(f, "{s}"),
            }
        }
    }

    impl From<std::io::Error> for PetImageRenderError {
        fn from(value: std::io::Error) -> Self {
            Self::Terminal(value)
        }
    }

    pub struct AmbientPetDraw;
    impl AmbientPetDraw {
        pub fn area(&self) -> Rect {
            Rect::ZERO
        }
    }

    pub fn kitty_delete_image(_id: u32) -> String {
        String::new()
    }

    pub fn kitty_move_image(_id: u32, _area: Rect) -> String {
        String::new()
    }

    pub fn render_ambient_pet_image<W: Write>(
        _w: &mut W,
        _state: &mut PetImageRenderState,
        _req: Option<AmbientPetDraw>,
    ) -> Result<(), PetImageRenderError> {
        Ok(())
    }

    pub fn render_pet_picker_preview_image<W: Write>(
        _w: &mut W,
        _state: &mut PetImageRenderState,
        _req: Option<AmbientPetDraw>,
    ) -> Result<(), PetImageRenderError> {
        Ok(())
    }
}

pub(crate) mod transcript_image {
    use ratatui::layout::Rect;
    use std::path::Path;
    use std::sync::Arc;

    pub const FIRST_IMAGE_ID: u32 = 1;

    pub fn terminal_cell_size() -> Option<(u32, u32)> {
        None
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct TranscriptImage {
        pub protocol: super::pets::ImageProtocol,
        pub columns: u16,
        pub rows: u16,
        pub pixels: Vec<u8>,
        pub cell_width: u32,
        pub cell_height: u32,
    }

    impl TranscriptImage {
        pub fn load(
            _path: &Path,
            _width: u16,
            _protocol: super::pets::ImageProtocol,
            _kind: PreviewKind,
        ) -> Option<Self> {
            None
        }

        pub fn load_for_cells(
            _path: &Path,
            _width: u16,
            _protocol: super::pets::ImageProtocol,
            _kind: PreviewKind,
            _cell_size: Option<(u32, u32)>,
        ) -> Option<Self> {
            None
        }

        pub fn fits(&self, _width: u16, _cell_size: Option<(u32, u32)>) -> bool {
            false
        }

        pub fn kitty_transmit(&self, _id: u32, _virtual_placement: bool) -> String {
            String::new()
        }

        pub fn draw(
            &self,
            _writer: &mut impl std::io::Write,
            _area: Rect,
            _first_row: usize,
            _placement: super::pets::KittyPlacement,
        ) -> std::io::Result<Option<()>> {
            Ok(None)
        }
    }

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub struct ImagePlacement {
        pub terminal_id: Option<u32>,
        pub image: Arc<TranscriptImage>,
        pub first_row: usize,
        pub area: Rect,
        pub file: Option<()>,
    }

    impl ImagePlacement {
        pub fn kitty_placement(&self) -> super::pets::KittyPlacement {
            super::pets::KittyPlacement::Cursor(self.terminal_id.unwrap_or(0))
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum PreviewKind {
        Inspected,
        Generated,
    }
}

pub(crate) mod inline_visualization {
    use std::borrow::Cow;
    use std::collections::HashMap;
    use std::path::Path;
    use uuid::Uuid;

    pub const LINK_PLACEHOLDER_PREFIX: &str = "https://remote-agents.invalid/inline-visualization/";

    #[derive(Clone, Debug)]
    pub struct InlineVisualizationContext;

    impl InlineVisualizationContext {
        pub fn new(_home: &Path, _id: super::codex_protocol::ThreadId) -> Option<Self> {
            Some(Self)
        }
    }

    #[derive(Clone, Debug)]
    pub struct TrustedLink {
        pub destination: url::Url,
    }

    pub struct RewrittenInlineVisualizations<'a> {
        pub markdown: Cow<'a, str>,
        pub trusted_file_links: HashMap<String, TrustedLink>,
    }

    pub fn contains_inline_visualization(_input: &str) -> bool {
        false
    }

    pub fn rewrite_inline_visualizations<'a>(
        input: &'a str,
        _ctx: Option<&InlineVisualizationContext>,
    ) -> RewrittenInlineVisualizations<'a> {
        RewrittenInlineVisualizations {
            markdown: Cow::Borrowed(input),
            trusted_file_links: HashMap::new(),
        }
    }
}

pub(crate) mod terminal_size_telemetry {
    use ratatui::layout::Size;

    pub type LaunchTags = Vec<()>;

    pub fn collect_launch_tags(_config: &super::legacy_core::config::Config) -> LaunchTags {
        Vec::new()
    }

    pub fn emit(_tags: &LaunchTags, _size: Size) {}
}

pub(crate) mod clipboard_copy {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum CopyFormat {
        PlainText,
        Markdown,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum CopyStatus {
        Copied,
    }

    pub mod worker {
        use crate::tui::FrameRequester;
        use std::sync::Arc;

        pub type CopyResult = Result<super::CopyStatus, String>;

        #[derive(Clone, Debug)]
        pub enum CopyDestination {
            Primary,
            ClipboardAndPrimary(Arc<str>),
        }

        #[derive(Debug, Default)]
        pub struct ClipboardWorker;

        impl ClipboardWorker {
            pub fn new() -> Self {
                Self
            }
            pub fn copy(
                &self,
                _text: Arc<str>,
                _format: super::CopyFormat,
                _req: FrameRequester,
            ) -> CopyResult {
                Ok(super::CopyStatus::Copied)
            }
            pub fn select(
                &self,
                _text: Arc<str>,
                _format: super::CopyFormat,
                _dest: CopyDestination,
                _req: FrameRequester,
            ) -> (CopyResult, Arc<()>) {
                (Ok(super::CopyStatus::Copied), Arc::new(()))
            }
        }
    }
}

pub(crate) mod clipboard_paste {
    pub fn is_probably_wsl() -> bool {
        false
    }
}

pub(crate) mod bottom_pane {
    use crate::custom_terminal::Frame;
    use ratatui::layout::Rect;

    #[derive(Clone, Debug)]
    pub struct ShortcutHud;

    impl ShortcutHud {
        pub fn paint(&self, _frame: &mut Frame<'_>) -> Rect {
            Rect::ZERO
        }
    }
}

pub(crate) mod keymap {
    #[derive(Clone, Debug, Default)]
    pub struct PagerKeymap;

    #[derive(Clone, Debug, Default)]
    pub struct KeyChordMatcher;

    impl KeyChordMatcher {
        pub fn cancel(&mut self) -> bool {
            false
        }
    }

    #[derive(Clone, Debug, Default)]
    pub struct RuntimeKeymap {
        pub pager: PagerKeymap,
    }

    impl RuntimeKeymap {
        pub fn defaults() -> Self {
            Self::default()
        }
    }
}

pub(crate) mod history_cell {
    use crate::terminal_hyperlinks::HyperlinkLine;
    use ratatui::text::Line;

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum HistoryRenderMode {
        #[default]
        Live,
        Transcript,
        Scrollback,
    }

    pub trait HistoryCell: Send + Sync + std::fmt::Debug {
        fn display_lines(&self, width: u16) -> Vec<Line<'static>>;
    }

    pub fn new_history_cell_placeholder() -> Vec<HyperlinkLine> {
        Vec::new()
    }
}

pub(crate) mod app {
    pub mod app_server_requests {
        #[derive(Clone, Debug, Default)]
        pub struct ResolvedAppServerRequest;
    }
}

pub(crate) mod config_panel {
    #[derive(Clone, Debug, Default)]
    pub struct ConfigPanelUpdate;
}

pub(crate) mod app_event {
    #[derive(Clone, Debug)]
    pub enum AppEvent {
        TranscriptCopyClosed,
        OpenUrl(String),
        UpdateAskForApprovalPolicy(super::codex_protocol::protocol::AskForApproval),
        UpdateSandboxPolicy(super::codex_protocol::protocol::SandboxPolicy),
        SubmitUserMessage(String),
        SelectConfigOption {
            config_id: String,
            value: String,
            chain_reasoning: bool,
        },
        SelectMode(String),
        RewindToCheckpoint(u32),
        CopyPayload {
            label: String,
            text: String,
            markdown: bool,
        },
        EnterCopyMode,
        EnterSelectMode,
        ExportTranscript {
            full_trace: bool,
            turn_number: Option<usize>,
        },
    }
}

pub(crate) mod app_event_sender {
    use std::sync::{Arc, Mutex};

    #[derive(Clone, Debug, Default)]
    pub struct AppEventSender {
        queue: Option<Arc<Mutex<Vec<super::app_event::AppEvent>>>>,
    }

    impl AppEventSender {
        pub fn noop() -> Self {
            Self { queue: None }
        }

        pub fn with_queue(queue: Arc<Mutex<Vec<super::app_event::AppEvent>>>) -> Self {
            Self { queue: Some(queue) }
        }

        pub fn send(&self, event: super::app_event::AppEvent) {
            if let Some(q) = &self.queue
                && let Ok(mut guard) = q.lock()
            {
                guard.push(event);
            }
        }

        pub fn interrupt(&self) {}
    }
}

pub(crate) mod async_question_reply {
    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct AsyncQuestionReply {
        pub question_item_id: String,
        pub question: String,
        pub answer: String,
    }
}

pub(crate) mod codex_features {
    #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
    pub enum Feature {
        ApplyPatchFreeform,
        Undo,
        UnifiedExec,
        CollaborationModes,
        Connectors,
        Apps,
        Plugins,
        MemoryTool,
        Voice,
        Daybreak,
        Goal,
        Worktrees,
        RuntimeMetrics,
    }

    #[derive(Clone, Debug, Default)]
    pub struct Features;

    impl Features {
        pub fn enabled(&self, _feature: Feature) -> bool {
            false
        }
    }
}

pub(crate) mod codex_app_server_protocol {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum AskForApproval {
        #[default]
        OnRequest,
        UnlessTrusted,
        OnFailure,
        Never,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum McpAuthStatus {
        #[default]
        Unsupported,
        NotLoggedIn,
        BearerToken,
        OAuth,
    }

    #[derive(Clone, Debug, Default)]
    pub struct McpServerStatus {
        pub name: String,
        pub auth_status: McpAuthStatus,
    }

    #[derive(Clone, Debug, Default)]
    pub struct McpServerStatusDetail {
        pub name: String,
        pub auth_status: McpAuthStatus,
        pub tools: Vec<String>,
        pub resources: Vec<String>,
        pub resource_templates: Vec<String>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ToolRequestUserInputQuestion {
        pub id: String,
        pub header: String,
        pub question: String,
        pub is_other: bool,
        pub is_secret: bool,
        pub options: Option<Vec<ToolRequestUserInputOption>>,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ToolRequestUserInputOption {
        pub label: String,
        pub description: String,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct ToolRequestUserInputAnswer {
        pub answers: Vec<String>,
    }

    #[derive(Clone, Debug, Default)]
    pub struct ToolRequestUserInputParams {
        pub questions: Vec<ToolRequestUserInputQuestion>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum WebSearchAction {
        Search {
            query: Option<String>,
            queries: Option<Vec<String>>,
        },
        OpenPage {
            url: Option<String>,
        },
        FindInPage {
            url: Option<String>,
            pattern: Option<String>,
        },
        Other,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum CommandExecutionStatus {
        #[default]
        InProgress,
        Completed,
        Failed,
        Declined,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct Turn {
        pub id: String,
        pub duration_ms: Option<i64>,
        pub completed_at: Option<i64>,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum CommandExecutionSource {
        #[default]
        Agent,
        UserShell,
        UnifiedExecStartup,
        UnifiedExecInteraction,
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum CommandAction {
        Read,
        ListFiles,
        Search,
        Unknown,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum PatchApplyStatus {
        Completed,
        Failed,
        Declined,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub enum McpToolCallStatus {
        InProgress,
        Completed,
        Failed,
    }

    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct CollabAgentState {
        pub status: CollabAgentStatus,
        pub message: Option<String>,
    }

    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub enum CollabAgentStatus {
        #[default]
        PendingInit,
        Running,
        Completed,
        Errored,
        Shutdown,
        NotFound,
    }

    #[derive(Clone, Debug, Default)]
    pub struct TokenUsageBreakdown {
        pub total_tokens: i64,
        pub input_tokens: i64,
        pub cached_input_tokens: i64,
        pub output_tokens: i64,
        pub reasoning_output_tokens: i64,
    }

    #[derive(Clone, Debug, Default)]
    pub struct ThreadTokenUsage {
        pub total: TokenUsageBreakdown,
        pub last: TokenUsageBreakdown,
        pub model_context_window: Option<i64>,
    }

    #[derive(Clone, Debug, Default)]
    pub struct SkillMetadata {
        pub name: String,
        pub description: String,
        pub short_description: Option<String>,
        pub path: std::path::PathBuf,
    }
}

pub(crate) mod daybreak {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum Notice {
        Apply,
        Disabled,
        Astra,
        Enabled,
    }
}

pub(crate) mod tooltips {
    use crate::terminal_hyperlinks::HyperlinkLine;
    use std::path::Path;

    pub fn render_tooltip_lines(_tip: &str, _width: usize, _cwd: &Path) -> Vec<HyperlinkLine> {
        Vec::new()
    }

    pub fn get_tooltip(
        _plan: Option<super::codex_protocol::account::PlanType>,
        _keymap: &super::codex_config::types::TuiKeymap,
    ) -> Option<String> {
        None
    }
}

pub(crate) mod update_action {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum UpdateAction {
        NpmGlobalLatest,
        BunGlobalLatest,
        BrewUpgrade,
    }

    impl UpdateAction {
        pub fn command_str(self) -> &'static str {
            match self {
                Self::NpmGlobalLatest => "npm i -g @openai/codex@latest",
                Self::BunGlobalLatest => "bun add -g @openai/codex@latest",
                Self::BrewUpgrade => "brew upgrade codex",
            }
        }
    }
}

pub(crate) mod version {
    pub const CODEX_CLI_VERSION: &str = env!("CARGO_PKG_VERSION");
}

pub(crate) mod backend_id {
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub struct BackendId(pub String);
}

pub(crate) mod session_state {
    use super::codex_protocol::openai_models::ReasoningEffort;
    use std::path::PathBuf;

    #[derive(Clone, Debug, Default)]
    pub struct ThreadSessionState {
        pub cwd: PathBuf,
        pub model: String,
        pub reasoning_effort: Option<ReasoningEffort>,
        pub approval_policy: super::codex_app_server_protocol::AskForApproval,
        pub permission_profile: super::codex_protocol::models::PermissionProfile,
    }
}

pub(crate) mod local_settings {
    #[derive(Clone, Debug, Default)]
    pub struct LocalSettings {
        pub tui: super::codex_config::types::Tui,
    }
}

pub(crate) mod thread_transcript {
    use std::sync::Arc;
    pub fn is_hidden_activity_detail(_cell: &Arc<dyn crate::history_cell::HistoryCell>) -> bool {
        false
    }
}
pub(crate) mod turn_tip {
    #[derive(Clone, Debug, Default)]
    pub struct TurnTip;
}
pub(crate) mod analytics {}
pub(crate) mod keymap_setup {
    pub fn action_label(action: &str) -> String {
        action.replace('_', " ")
    }
}
pub(crate) mod chatwidget {
    #[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
    pub struct ActiveCellTranscriptKey {
        pub cacheable: bool,
        pub revision: u64,
        pub is_stream_continuation: bool,
    }
}
pub(crate) mod status {
    pub mod remote_connection {
        #[derive(Clone, Debug, Default)]
        pub struct ServerVersionNotice {
            pub message: String,
            pub offer_update: bool,
        }
    }
}
pub(crate) mod command_output {
    use std::time::Instant;
    pub fn command_stdout_before_deadline(
        _cmd: &mut std::process::Command,
        _deadline: Instant,
    ) -> Option<Vec<u8>> {
        None
    }
}
pub(crate) mod legacy_core {
    pub mod config {
        #[derive(Clone, Debug, Default)]
        pub struct ApprovalPolicyCell(pub super::super::codex_app_server_protocol::AskForApproval);

        impl ApprovalPolicyCell {
            pub fn value(&self) -> super::super::codex_app_server_protocol::AskForApproval {
                self.0
            }
        }

        #[derive(Clone, Debug, Default)]
        pub struct PermissionsConfig {
            pub approval_policy: ApprovalPolicyCell,
        }

        impl PermissionsConfig {
            pub fn effective_permission_profile(
                &self,
            ) -> super::super::codex_protocol::models::PermissionProfile {
                super::super::codex_protocol::models::PermissionProfile::Disabled
            }
        }

        #[derive(Clone, Debug, Default)]
        pub struct Config {
            pub cwd: std::path::PathBuf,
            pub permissions: PermissionsConfig,
        }

        #[derive(Clone, Debug, Default)]
        pub struct TerminalResizeReflowConfig {
            pub max_rows: TerminalResizeReflowMaxRows,
        }

        #[derive(Clone, Copy, Debug, Default)]
        pub enum TerminalResizeReflowMaxRows {
            #[default]
            Auto,
            Disabled,
            Limit(usize),
        }
    }
}
pub(crate) mod pager_overlay {}
pub(crate) mod sidebar_image {
    pub fn supports_path(_path: &str) -> bool {
        false
    }
}
pub(crate) mod transcript_mode {
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub enum TranscriptMode {
        Inline,
        OwnedScreen,
    }

    impl TranscriptMode {
        pub fn resolve(owned_screen: bool, _prefer_inline: bool) -> Self {
            if owned_screen {
                Self::OwnedScreen
            } else {
                Self::Inline
            }
        }

        pub fn is_owned(self) -> bool {
            self == Self::OwnedScreen
        }
    }
}
pub(crate) mod transcript_reflow {
    use std::time::Duration;
    pub const TRANSCRIPT_REFLOW_DEBOUNCE: Duration = Duration::from_millis(50);
}
