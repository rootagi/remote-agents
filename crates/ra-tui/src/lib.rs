#![recursion_limit = "256"]
#![allow(dead_code, unused_imports, unused_variables)]

pub(crate) mod shims;

// Vendored Codex utility modules
pub mod ansi_escape;
pub mod elapsed;
pub mod fuzzy_match;
pub mod mermaid;
pub mod terminal_detection;
pub mod text_utils;

pub(crate) use ansi_escape as codex_ansi_escape;
pub(crate) use elapsed as codex_utils_elapsed;
pub(crate) use fuzzy_match as codex_utils_fuzzy_match;
pub(crate) use mermaid as codex_mermaid;
pub(crate) use shims::analytics;
pub(crate) use shims::backend_id;
pub(crate) use shims::chatwidget;
pub(crate) use shims::codex_app_server_protocol;
pub(crate) use shims::codex_config;
pub(crate) use shims::codex_features;
pub(crate) use shims::codex_git_utils;
pub(crate) use shims::codex_protocol;
pub(crate) use shims::codex_shell_command;
pub(crate) use shims::codex_utils_absolute_path;
pub(crate) use shims::codex_utils_path;
pub(crate) use shims::codex_utils_path_uri;
pub(crate) use shims::daybreak;
pub(crate) use shims::keymap_setup;
pub(crate) use shims::local_settings;
pub(crate) use shims::session_state;
pub(crate) use shims::status;
pub(crate) use shims::thread_transcript;
pub(crate) use shims::tooltips;
pub(crate) use shims::turn_tip;
pub(crate) use shims::update_action;
pub(crate) use shims::version;
pub(crate) use terminal_detection as codex_terminal_detection;
pub(crate) use text_utils as codex_utils_string;

// Core rendering, wrapping, markdown, diff, and terminal engine (Step 3.2)
mod assistant_directives;
mod clock_format;
mod color;
pub(crate) mod custom_terminal;
mod diff_model;
mod diff_render;
mod exec_command;
mod footer_hint;
mod git_action_directives;
pub(crate) mod insert_history;
mod key_hint;
mod line_truncation;
pub(crate) mod live_wrap;
mod markdown;
mod markdown_copy;
mod markdown_render;
mod markdown_stream;
mod markdown_text_merge;
mod motion;
mod notifications;
mod render;
mod streaming;
mod style;
mod system_motion;
mod table_detect;
pub(crate) mod terminal_capabilities;
mod terminal_hyperlinks;
mod terminal_palette;
mod terminal_program_status;
mod terminal_title;
mod text_formatting;
mod thread_links;
mod tui;
mod ui_consts;
mod width;
mod wrapping;

pub use clipboard_copy::CopyStatus;
pub use custom_terminal::Terminal;
pub use insert_history::insert_history_lines;
pub use live_wrap::RowBuilder;
pub use terminal_capabilities::interactive_terminal_warning;
pub use terminal_capabilities::stdout_supports_color;
use terminal_capabilities::terminal_probe;

#[cfg(test)]
mod test_backend;

// Temporary stubs for Step 3.3 modules while verifying Step 3.2 compilation
mod activation_key_guard;
pub mod audit_view;
pub(crate) mod bottom_pane;
pub mod bridge;
mod clipboard_copy;
mod clipboard_html;
mod clipboard_paste;
mod command_output;
mod copy_input_guard;
pub(crate) mod exec_cell;
pub mod git_diff_view;
pub(crate) mod history_cell;
mod image_decode;
pub(crate) mod keymap;
pub mod outline;
pub mod outline_modal;
pub(crate) mod pager_overlay;
pub mod race_view;
pub mod readonly_banner;
pub mod remote_header;
pub mod secret_modal;
pub mod sessions_overlay;
pub mod slash_command;
mod status_indicator_widget;
mod text_selection;
pub mod toc_rail;
mod tool_output;
mod transcript_mode;
mod transcript_reflow;
mod tui_keymap;
mod vim_search;

pub(crate) use shims::app;
pub(crate) use shims::app_event;
pub(crate) use shims::app_event_sender;
pub(crate) use shims::async_question_reply;
pub(crate) use shims::config_panel;
pub(crate) use shims::inline_visualization;
pub(crate) use shims::legacy_core;
pub(crate) use shims::pets;
pub(crate) use shims::sidebar_image;
pub(crate) use shims::terminal_size_telemetry;
pub(crate) use shims::transcript_image;
pub(crate) mod transcript_view;

/// Construct a standalone `FrameRequester` for headless rendering and integration tests.
pub fn test_frame_requester() -> tui::FrameRequester {
    tui::FrameRequester::test_dummy()
}
