use crate::tui::app::TuiApp;
use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};
use ra_proto::{AttachmentRole, PermissionDecision, PermissionOptionKindLite};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TuiAction {
    None,
    SendPrompt(String),
    RespondPermission {
        approval_id: String,
        decision: PermissionDecision,
    },
    CancelTurn,
    Takeover,
    Detach,
}

/// Pure keyboard reducer for `TuiApp`, directly testable without a live TTY.
pub fn handle_key_event(app: &mut TuiApp, key: KeyEvent) -> TuiAction {
    // Modal permission overlay intercepts keys first.
    if app.pending_permission.is_some() {
        return handle_modal_key(app, key);
    }

    if key.modifiers.contains(KeyModifiers::CONTROL) {
        match key.code {
            KeyCode::Char('c') => {
                return if app.role == AttachmentRole::Controller {
                    TuiAction::CancelTurn
                } else {
                    TuiAction::None
                };
            }
            KeyCode::Char('d') => {
                app.should_quit = true;
                return TuiAction::Detach;
            }
            KeyCode::Char('t') => return TuiAction::Takeover,
            _ => {}
        }
    }

    match key.code {
        KeyCode::F(2) => {
            app.show_sidebar = !app.show_sidebar;
            TuiAction::None
        }
        KeyCode::PageUp => {
            app.scroll_up(5);
            TuiAction::None
        }
        KeyCode::PageDown => {
            app.scroll_down(5);
            TuiAction::None
        }
        KeyCode::Enter => {
            if app.role != AttachmentRole::Controller {
                return TuiAction::None;
            }
            match app.take_input() {
                Some(cmd) if cmd == "/detach" || cmd == "/exit" || cmd == "/quit" => {
                    app.should_quit = true;
                    TuiAction::Detach
                }
                Some(text) => TuiAction::SendPrompt(text),
                None => TuiAction::None,
            }
        }
        KeyCode::Backspace => {
            app.backspace();
            TuiAction::None
        }
        KeyCode::Char(ch) if !key.modifiers.contains(KeyModifiers::ALT) => {
            app.insert_char(ch);
            TuiAction::None
        }
        _ => TuiAction::None,
    }
}

fn handle_modal_key(app: &mut TuiApp, key: KeyEvent) -> TuiAction {
    if app.role != AttachmentRole::Controller {
        return TuiAction::None;
    }
    let Some(modal) = app.pending_permission.as_mut() else {
        return TuiAction::None;
    };
    match key.code {
        KeyCode::Up | KeyCode::Char('k') => {
            modal.select_prev();
            TuiAction::None
        }
        KeyCode::Down | KeyCode::Char('j') => {
            modal.select_next();
            TuiAction::None
        }
        KeyCode::Enter => {
            let approval_id = modal.approval_id.clone();
            let decision = modal.selected_decision();
            app.pending_permission = None;
            TuiAction::RespondPermission {
                approval_id,
                decision,
            }
        }
        KeyCode::Char('y') | KeyCode::Char('Y') => {
            let approval_id = modal.approval_id.clone();
            let decision = modal
                .options
                .iter()
                .find(|o| o.kind == PermissionOptionKindLite::AllowOnce)
                .or_else(|| {
                    modal
                        .options
                        .iter()
                        .find(|o| o.kind == PermissionOptionKindLite::AllowAlways)
                })
                .map(|o| PermissionDecision::Selected(o.option_id.clone()))
                .unwrap_or(PermissionDecision::Cancelled);
            app.pending_permission = None;
            TuiAction::RespondPermission {
                approval_id,
                decision,
            }
        }
        KeyCode::Char('a') | KeyCode::Char('A') => {
            let approval_id = modal.approval_id.clone();
            let decision = modal
                .options
                .iter()
                .find(|o| o.kind == PermissionOptionKindLite::AllowAlways)
                .or_else(|| {
                    modal
                        .options
                        .iter()
                        .find(|o| o.kind == PermissionOptionKindLite::AllowOnce)
                })
                .map(|o| PermissionDecision::Selected(o.option_id.clone()))
                .unwrap_or(PermissionDecision::Cancelled);
            app.pending_permission = None;
            TuiAction::RespondPermission {
                approval_id,
                decision,
            }
        }
        KeyCode::Char('n') | KeyCode::Char('N') => {
            let approval_id = modal.approval_id.clone();
            let decision = modal
                .options
                .iter()
                .find(|o| o.kind == PermissionOptionKindLite::RejectOnce)
                .map(|o| PermissionDecision::Selected(o.option_id.clone()))
                .unwrap_or(PermissionDecision::Cancelled);
            app.pending_permission = None;
            TuiAction::RespondPermission {
                approval_id,
                decision,
            }
        }
        KeyCode::Esc => {
            let approval_id = modal.approval_id.clone();
            app.pending_permission = None;
            TuiAction::RespondPermission {
                approval_id,
                decision: PermissionDecision::Cancelled,
            }
        }
        KeyCode::Char(c) if ('1'..='9').contains(&c) => {
            let idx = (c as usize) - ('1' as usize);
            if let Some(opt) = modal.options.get(idx) {
                let approval_id = modal.approval_id.clone();
                let decision = PermissionDecision::Selected(opt.option_id.clone());
                app.pending_permission = None;
                TuiAction::RespondPermission {
                    approval_id,
                    decision,
                }
            } else {
                TuiAction::None
            }
        }
        _ => TuiAction::None,
    }
}
