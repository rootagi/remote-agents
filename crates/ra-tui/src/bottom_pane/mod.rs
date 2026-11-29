//! Curated bottom-pane widgets built directly on Codex's copied editor and popup primitives.

pub(crate) mod approval_view;
pub(crate) mod bottom_pane_view;
pub(crate) mod command_popup;
pub(crate) mod composer;
pub(crate) mod file_search_popup;
pub(crate) mod list_selection_view;
pub(crate) mod paste_burst;
pub(crate) mod picker_option;
pub(crate) mod picker_rows;
pub(crate) mod picker_style;
pub(crate) mod popup_consts;
pub(crate) mod scroll_state;
pub(crate) mod selection_picker_layout;
pub(crate) mod selection_popup_common;
pub(crate) mod selection_row_layout;
pub(crate) mod selection_tabs;
pub(crate) mod shortcut_hud;
pub(crate) mod textarea;

pub(crate) use approval_view::ApprovalOutcome;
pub(crate) use approval_view::ApprovalView;
pub(crate) use approval_view::PendingPermissionRequest;
pub(crate) use bottom_pane_view::BottomPaneView;
pub(crate) use bottom_pane_view::ViewCompletion;
pub(crate) use bottom_pane_view::ViewPresentation;
pub(crate) use command_popup::CommandItem;
pub(crate) use command_popup::CommandPopup;
pub(crate) use composer::ComposerAction;
pub(crate) use composer::RemoteComposer;
pub(crate) use file_search_popup::FileSearchPopup;
pub(crate) use list_selection_view::ListSelectionView;
pub(crate) use list_selection_view::SelectionAction;
pub(crate) use list_selection_view::SelectionItem;
pub(crate) use list_selection_view::SelectionToggleState;
pub(crate) use list_selection_view::SelectionViewParams;
pub(crate) use picker_style::active_tab_style;
pub(crate) use shortcut_hud::ShortcutHud;
pub(crate) use textarea::TextArea;
pub(crate) use textarea::TextAreaState;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct TranscriptFooter {
    pub(crate) text: ratatui::text::Text<'static>,
    pub(crate) cursor_column: Option<u16>,
    pub(crate) is_interactive: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CancellationEvent {
    Handled,
    NotHandled,
}

#[derive(Clone, Debug, Default)]
pub(crate) struct ApprovalRequest;

#[derive(Clone, Debug, Default)]
pub(crate) struct ApplyPatchApprovalRequest;

#[derive(Clone, Debug, Default)]
pub(crate) struct McpServerElicitationFormRequest;
