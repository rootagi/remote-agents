//! Permission approval overlay for remote agent permission requests.
//!
//! Renders Codex-styled approval options using `selection_popup_common` with
//! support for `Approve`, `Approve for session`, `Deny`, and `Deny with feedback`
//! (so the user can reject an action and immediately steer the agent).

use crossterm::event::KeyCode;
use crossterm::event::KeyEvent;
use crossterm::event::KeyModifiers;
use ra_proto::PermissionDecision;
use ra_proto::PermissionOptionSummary;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::Stylize;
use ratatui::text::Line;
use ratatui::text::Span;
use ratatui::widgets::Paragraph;
use ratatui::widgets::Widget;
use ratatui::widgets::Wrap;

use super::scroll_state::ScrollState;
use super::selection_popup_common::GenericDisplayRow;
use super::selection_popup_common::measure_rows_height;
use super::selection_popup_common::render_menu_surface;
use super::selection_popup_common::render_rows;
use crate::render::renderable::Renderable;
use crate::style::accent_color;
use crate::style::secondary_text_style;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingPermissionRequest {
    pub request_id: String,
    pub tool_call_id: String,
    pub tool_title: String,
    pub tool_detail: Option<String>,
    pub options: Vec<PermissionOptionSummary>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    Selected {
        request_id: String,
        decision: PermissionDecision,
    },
    DeniedWithFeedback {
        request_id: String,
        feedback: String,
    },
}

#[derive(Clone, Debug)]
enum ApprovalChoice {
    Option {
        option_id: String,
        label: String,
        shortcut: Option<char>,
    },
    DenyWithFeedback,
    Cancel,
}

pub struct ApprovalView {
    request: PendingPermissionRequest,
    choices: Vec<ApprovalChoice>,
    state: ScrollState,
    feedback_mode: bool,
    feedback_input: String,
    readonly: bool,
}

impl ApprovalView {
    pub fn new(request: PendingPermissionRequest, readonly: bool) -> Self {
        let mut choices = Vec::new();
        for (idx, opt) in request.options.iter().enumerate() {
            let shortcut = match idx {
                0 => Some('y'),
                1 => Some('a'),
                2 => Some('n'),
                _ => None,
            };
            choices.push(ApprovalChoice::Option {
                option_id: opt.option_id.clone(),
                label: opt.name.clone(),
                shortcut,
            });
        }
        choices.push(ApprovalChoice::DenyWithFeedback);
        if request.options.is_empty() {
            choices.push(ApprovalChoice::Cancel);
        }

        let mut state = ScrollState::new();
        state.clamp_selection(choices.len());

        Self {
            request,
            choices,
            state,
            feedback_mode: false,
            feedback_input: String::new(),
            readonly,
        }
    }

    pub fn request(&self) -> &PendingPermissionRequest {
        &self.request
    }

    pub fn set_readonly(&mut self, readonly: bool) {
        self.readonly = readonly;
    }

    pub fn is_feedback_mode(&self) -> bool {
        self.feedback_mode
    }

    pub fn handle_key(&mut self, key: KeyEvent) -> Option<ApprovalOutcome> {
        if self.readonly {
            return None;
        }
        if self.feedback_mode {
            match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    self.feedback_mode = false;
                    self.feedback_input.clear();
                }
                (KeyCode::Enter, _) => {
                    let feedback = self.feedback_input.trim().to_string();
                    let request_id = self.request.request_id.clone();
                    if feedback.is_empty() {
                        return Some(ApprovalOutcome::Selected {
                            request_id,
                            decision: PermissionDecision::Cancelled,
                        });
                    }
                    return Some(ApprovalOutcome::DeniedWithFeedback {
                        request_id,
                        feedback,
                    });
                }
                (KeyCode::Backspace, _) => {
                    self.feedback_input.pop();
                }
                (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                    self.feedback_input.clear();
                }
                (KeyCode::Char(c), m) if !m.contains(KeyModifiers::CONTROL) => {
                    self.feedback_input.push(c);
                }
                _ => {}
            }
            return None;
        }

        match (key.code, key.modifiers) {
            (KeyCode::Up, _) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                self.state.move_up_wrap(self.choices.len());
            }
            (KeyCode::Down, _) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                self.state.move_down_wrap(self.choices.len());
            }
            (KeyCode::Esc, _) => {
                return Some(ApprovalOutcome::Selected {
                    request_id: self.request.request_id.clone(),
                    decision: PermissionDecision::Cancelled,
                });
            }
            (KeyCode::Enter, _) => {
                if let Some(idx) = self.state.selected_idx {
                    return self.activate_choice(idx);
                }
            }
            (KeyCode::Char(c), KeyModifiers::NONE) => {
                let lower = c.to_ascii_lowercase();
                if lower == 'e' {
                    self.feedback_mode = true;
                    return None;
                }
                if let Some(digit) = lower.to_digit(10) {
                    let idx = (digit as usize).saturating_sub(1);
                    if idx < self.choices.len() {
                        return self.activate_choice(idx);
                    }
                }
                for (idx, choice) in self.choices.iter().enumerate() {
                    if let ApprovalChoice::Option {
                        shortcut: Some(sc), ..
                    } = choice
                        && *sc == lower
                    {
                        return self.activate_choice(idx);
                    }
                }
            }
            _ => {}
        }
        None
    }

    fn activate_choice(&mut self, idx: usize) -> Option<ApprovalOutcome> {
        match self.choices.get(idx)? {
            ApprovalChoice::Option { option_id, .. } => Some(ApprovalOutcome::Selected {
                request_id: self.request.request_id.clone(),
                decision: PermissionDecision::Selected(option_id.clone()),
            }),
            ApprovalChoice::DenyWithFeedback => {
                self.feedback_mode = true;
                None
            }
            ApprovalChoice::Cancel => Some(ApprovalOutcome::Selected {
                request_id: self.request.request_id.clone(),
                decision: PermissionDecision::Cancelled,
            }),
        }
    }

    fn rows(&self) -> Vec<GenericDisplayRow> {
        self.choices
            .iter()
            .enumerate()
            .map(|(idx, choice)| match choice {
                ApprovalChoice::Option {
                    label, shortcut, ..
                } => {
                    let key_hint = shortcut
                        .map(|c| format!("[{c}]"))
                        .unwrap_or_else(|| format!("[{}]", idx + 1));
                    GenericDisplayRow {
                        name: format!("{}. {label}", idx + 1),
                        description: Some(key_hint),
                        is_disabled: self.readonly,
                        disabled_reason: self
                            .readonly
                            .then(|| "read-only; use /takeover".to_string()),
                        ..Default::default()
                    }
                }
                ApprovalChoice::DenyWithFeedback => GenericDisplayRow {
                    name: format!("{}. No, tell the agent what to do instead", idx + 1),
                    description: Some("[e]".to_string()),
                    is_disabled: self.readonly,
                    disabled_reason: self
                        .readonly
                        .then(|| "read-only; use /takeover".to_string()),
                    ..Default::default()
                },
                ApprovalChoice::Cancel => GenericDisplayRow {
                    name: format!("{}. Cancel / Deny", idx + 1),
                    description: Some("[Esc]".to_string()),
                    is_disabled: self.readonly,
                    ..Default::default()
                },
            })
            .collect()
    }
}

impl Renderable for ApprovalView {
    fn render(&self, area: Rect, buf: &mut Buffer) {
        if area.is_empty() {
            return;
        }
        let inner = render_menu_surface(area, buf);
        if inner.is_empty() {
            return;
        }

        let mut header_lines: Vec<Line<'static>> = vec![Line::from(vec![
            Span::styled(
                "⚠ ",
                ratatui::style::Style::default().fg(accent_color()).bold(),
            ),
            Span::from(format!("Permission required: {}", self.request.tool_title)).bold(),
        ])];
        if let Some(detail) = &self.request.tool_detail {
            for line in detail.lines().take(4) {
                header_lines.push(Line::from(format!("  {line}")).dim());
            }
        }
        if self.readonly {
            header_lines.push(
                Line::from("  [ReadOnly] Approval actions are disabled — run /takeover to respond")
                    .yellow(),
            );
        }

        let header_height = (header_lines.len() as u16).min(inner.height);
        let header_area = Rect::new(inner.x, inner.y, inner.width, header_height);
        Paragraph::new(header_lines)
            .wrap(Wrap { trim: false })
            .render(header_area, buf);

        let body_y = inner.y.saturating_add(header_height).saturating_add(1);
        if body_y >= inner.bottom() {
            return;
        }
        let body_height = inner.bottom().saturating_sub(body_y);

        if self.feedback_mode {
            let prompt = vec![
                Line::from("Tell the agent what to do instead (Enter to send, Esc to go back):")
                    .style(secondary_text_style()),
                Line::from(vec![
                    Span::styled(
                        "› ",
                        ratatui::style::Style::default().fg(accent_color()).bold(),
                    ),
                    Span::from(self.feedback_input.clone()),
                    Span::from("█").dim(),
                ]),
            ];
            Paragraph::new(prompt)
                .wrap(Wrap { trim: false })
                .render(Rect::new(inner.x, body_y, inner.width, body_height), buf);
        } else {
            let rows = self.rows();
            let footer_h = 1u16.min(body_height);
            let list_h = body_height.saturating_sub(footer_h);
            if list_h > 0 {
                render_rows(
                    Rect::new(inner.x, body_y, inner.width, list_h),
                    buf,
                    &rows,
                    &self.state,
                    rows.len().max(1),
                    "no options",
                );
            }
            if footer_h > 0 {
                let footer =
                    Line::from("↑/↓ navigate • Enter confirm • y/a/n/e shortcuts • Esc deny")
                        .style(secondary_text_style());
                footer.render(Rect::new(inner.x, body_y + list_h, inner.width, 1), buf);
            }
        }
    }

    fn desired_height(&self, width: u16) -> u16 {
        let inner_w = width.saturating_sub(4).max(1);
        let detail_lines = self
            .request
            .tool_detail
            .as_deref()
            .map(|d| d.lines().take(4).count() as u16)
            .unwrap_or(0);
        let header_h = 1 + detail_lines + u16::from(self.readonly) + 1;
        let body_h = if self.feedback_mode {
            3
        } else {
            let rows = self.rows();
            measure_rows_height(&rows, &self.state, rows.len().max(1), inner_w) + 1
        };
        header_h + body_h + 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_req() -> PendingPermissionRequest {
        PendingPermissionRequest {
            request_id: "perm-1".into(),
            tool_call_id: "tool-1".into(),
            tool_title: "Run cargo test".into(),
            tool_detail: Some("cargo test --workspace".into()),
            options: vec![
                PermissionOptionSummary {
                    option_id: "allow-once".into(),
                    name: "Allow once".into(),
                    kind: ra_proto::PermissionOptionKindLite::AllowOnce,
                },
                PermissionOptionSummary {
                    option_id: "allow-session".into(),
                    name: "Allow for session".into(),
                    kind: ra_proto::PermissionOptionKindLite::AllowAlways,
                },
                PermissionOptionSummary {
                    option_id: "reject".into(),
                    name: "Deny".into(),
                    kind: ra_proto::PermissionOptionKindLite::RejectOnce,
                },
            ],
        }
    }

    #[test]
    fn supports_shortcut_and_deny_with_feedback() {
        let mut view = ApprovalView::new(sample_req(), false);
        let out = view.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE));
        assert_eq!(
            out,
            Some(ApprovalOutcome::Selected {
                request_id: "perm-1".into(),
                decision: PermissionDecision::Selected("allow-once".into()),
            })
        );

        let mut view2 = ApprovalView::new(sample_req(), false);
        assert!(
            view2
                .handle_key(KeyEvent::new(KeyCode::Char('e'), KeyModifiers::NONE))
                .is_none()
        );
        assert!(view2.is_feedback_mode());
        for ch in "use --lib only".chars() {
            view2.handle_key(KeyEvent::new(KeyCode::Char(ch), KeyModifiers::NONE));
        }
        let out2 = view2.handle_key(KeyEvent::new(KeyCode::Enter, KeyModifiers::NONE));
        assert_eq!(
            out2,
            Some(ApprovalOutcome::DeniedWithFeedback {
                request_id: "perm-1".into(),
                feedback: "use --lib only".into(),
            })
        );
    }

    #[test]
    fn readonly_blocks_approval_keys() {
        let mut view = ApprovalView::new(sample_req(), true);
        assert!(
            view.handle_key(KeyEvent::new(KeyCode::Char('y'), KeyModifiers::NONE))
                .is_none()
        );
    }
}
