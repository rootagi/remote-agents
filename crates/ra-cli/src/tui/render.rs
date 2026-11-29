use crate::tui::app::{PermissionModalState, TranscriptKind, TuiApp};
use ra_proto::{AttachmentRole, AuthMode};
use ratatui::Frame;
use ratatui::layout::{Constraint, Direction, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Borders, Clear, List, ListItem, Paragraph, Wrap};

/// Pure deterministic UI renderer suitable for live terminals and `ratatui::backend::TestBackend`.
pub fn render(frame: &mut Frame<'_>, app: &TuiApp) {
    let area = frame.area();
    if area.width < 4 || area.height < 4 {
        return;
    }

    let chunks = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Length(2), // Header status bar
            Constraint::Min(3),    // Main content
            Constraint::Length(3), // Input bar
        ])
        .split(area);

    render_header(frame, chunks[0], app);
    render_body(frame, chunks[1], app);
    render_input(frame, chunks[2], app);

    if let Some(modal) = &app.pending_permission {
        render_permission_modal(frame, area, modal);
    }
}

fn render_header(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let role_badge = match app.role {
        AttachmentRole::Controller => Span::styled(
            " [Controller] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
        AttachmentRole::Observer => Span::styled(
            " [ReadOnly] ",
            Style::default()
                .fg(Color::Black)
                .bg(Color::Yellow)
                .add_modifier(Modifier::BOLD),
        ),
    };

    let auth_badge = match app.auth_mode {
        AuthMode::RemoteStorage => Span::styled(" [Model A] ", Style::default().fg(Color::Cyan)),
        AuthMode::LocalBroker => Span::styled(
            " [Model B Broker] ",
            Style::default()
                .fg(Color::Magenta)
                .add_modifier(Modifier::BOLD),
        ),
        AuthMode::LocalIdentity => Span::styled(
            " [Local Identity RAM] ",
            Style::default()
                .fg(Color::Green)
                .add_modifier(Modifier::BOLD),
        ),
    };

    let link_span = if app.ssh_connected {
        Span::styled(" [SSH OK] ", Style::default().fg(Color::Green))
    } else if let Some(secs) = app.reconnect_in_secs {
        Span::styled(
            format!(" [Reconnecting {secs:.1}s] "),
            Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
        )
    } else {
        Span::styled(" [Disconnected] ", Style::default().fg(Color::Red))
    };

    let git_label = match (&app.git_branch, app.git_dirty) {
        (Some(b), Some(true)) => format!(" git:{b}*"),
        (Some(b), _) => format!(" git:{b}"),
        (None, _) => String::new(),
    };
    let wt_label = app
        .worktree_name
        .as_deref()
        .map(|w| format!(" wt:{w}"))
        .unwrap_or_default();

    let line1 = Line::from(vec![
        Span::styled(
            format!(" {} ", app.agent_id),
            Style::default()
                .fg(Color::White)
                .bg(Color::Blue)
                .add_modifier(Modifier::BOLD),
        ),
        Span::raw(format!(" @ {}{git_label}{wt_label}", app.host_alias)),
        role_badge,
        auth_badge,
        link_span,
    ]);

    let banner = app
        .status_banner
        .as_deref()
        .map(|b| format!(" | {b}"))
        .unwrap_or_default();
    let line2 = Line::from(Span::styled(
        format!(
            " ws: {} | status: {:?} | ACP v{}{banner}",
            app.workspace, app.session_status, app.protocol_version
        ),
        Style::default().fg(Color::DarkGray),
    ));

    let header = Paragraph::new(vec![line1, line2]);
    frame.render_widget(header, area);
}

fn render_body(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    if app.show_sidebar && area.width >= 72 {
        let cols = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Min(36), Constraint::Length(30)])
            .split(area);
        render_transcript(frame, cols[0], app);
        render_sidebar(frame, cols[1], app);
    } else {
        render_transcript(frame, area, app);
    }
}

fn render_transcript(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let mut lines = Vec::new();
    for entry in &app.transcript {
        let (prefix, style) = match entry.kind {
            TranscriptKind::User => (
                "you> ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            TranscriptKind::Agent => ("", Style::default().fg(Color::White)),
            TranscriptKind::Thought => ("thought: ", Style::default().fg(Color::DarkGray)),
            TranscriptKind::Tool => ("", Style::default().fg(Color::Yellow)),
            TranscriptKind::System => ("", Style::default().fg(Color::Green)),
            TranscriptKind::Notice => ("", Style::default().fg(Color::Magenta)),
            TranscriptKind::Error => ("", Style::default().fg(Color::Red)),
        };

        for (idx, subline) in entry.text.lines().enumerate() {
            if idx == 0 && !prefix.is_empty() {
                lines.push(Line::from(vec![
                    Span::styled(prefix, style),
                    Span::styled(subline.to_string(), style),
                ]));
            } else {
                lines.push(Line::from(Span::styled(subline.to_string(), style)));
            }
        }
        if entry.text.is_empty() {
            lines.push(Line::from(""));
        }
    }

    let inner_height = area.height.saturating_sub(2);
    let max_scroll = (lines.len() as u16).saturating_sub(inner_height);
    let scroll = if app.auto_scroll {
        max_scroll
    } else {
        app.scroll_offset.min(max_scroll)
    };

    let block = Block::default()
        .title(format!(
            " Transcript ({}) ",
            &app.session_id.to_string()[..8]
        ))
        .borders(Borders::ALL);
    let paragraph = Paragraph::new(lines)
        .block(block)
        .wrap(Wrap { trim: false })
        .scroll((scroll, 0));
    frame.render_widget(paragraph, area);
}

fn render_sidebar(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let rows = Layout::default()
        .direction(Direction::Vertical)
        .constraints([
            Constraint::Percentage(35),
            Constraint::Percentage(35),
            Constraint::Percentage(30),
        ])
        .split(area);

    let plan_items: Vec<ListItem<'_>> = if app.plan_entries.is_empty() {
        vec![ListItem::new(Span::styled(
            "(no plan)",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        app.plan_entries
            .iter()
            .map(|p| ListItem::new(format!("• {p}")))
            .collect()
    };
    frame.render_widget(
        List::new(plan_items).block(Block::default().title(" Plan ").borders(Borders::ALL)),
        rows[0],
    );

    let tool_items: Vec<ListItem<'_>> = if app.tool_calls.is_empty() {
        vec![ListItem::new(Span::styled(
            "(no tools yet)",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        app.tool_calls
            .iter()
            .rev()
            .take(8)
            .map(|t| ListItem::new(format!("[{:?}] {}", t.status, t.title)))
            .collect()
    };
    frame.render_widget(
        List::new(tool_items).block(Block::default().title(" Tools ").borders(Borders::ALL)),
        rows[1],
    );

    let git_items: Vec<ListItem<'_>> = if app.git_diff_summary.is_empty() {
        vec![ListItem::new(Span::styled(
            "(no git info)",
            Style::default().fg(Color::DarkGray),
        ))]
    } else {
        app.git_diff_summary
            .iter()
            .map(|g| ListItem::new(g.as_str()))
            .collect()
    };
    frame.render_widget(
        List::new(git_items).block(Block::default().title(" Git ").borders(Borders::ALL)),
        rows[2],
    );
}

fn render_input(frame: &mut Frame<'_>, area: Rect, app: &TuiApp) {
    let (title, content, style) = if app.role == AttachmentRole::Observer {
        (
            " Prompt [ReadOnly — press Ctrl+T to --takeover] ",
            "(observer mode: input disabled)".to_string(),
            Style::default().fg(Color::Yellow),
        )
    } else {
        (
            " Prompt [Enter: send | Ctrl+C: cancel | Ctrl+D: detach | F2: sidebar] ",
            format!("> {}", app.input),
            Style::default().fg(Color::White),
        )
    };
    let box_widget = Paragraph::new(content)
        .style(style)
        .block(Block::default().title(title).borders(Borders::ALL));
    frame.render_widget(box_widget, area);
}

fn render_permission_modal(frame: &mut Frame<'_>, area: Rect, modal: &PermissionModalState) {
    let width = area.width.saturating_sub(6).clamp(24, 78);
    let height = area.height.saturating_sub(4).clamp(8, 16);
    let x = area.x + (area.width.saturating_sub(width)) / 2;
    let y = area.y + (area.height.saturating_sub(height)) / 2;
    let popup = Rect::new(x, y, width, height);

    frame.render_widget(Clear, popup);

    let mut lines = vec![Line::from(Span::styled(
        format!("[{:?}] {}", modal.kind, modal.title),
        Style::default()
            .fg(Color::Yellow)
            .add_modifier(Modifier::BOLD),
    ))];
    for loc in &modal.locations {
        lines.push(Line::from(Span::styled(
            format!("  path: {loc}"),
            Style::default().fg(Color::Gray),
        )));
    }
    lines.push(Line::from(""));

    for (idx, opt) in modal.options.iter().enumerate() {
        let marker = if idx == modal.selected_idx {
            "> "
        } else {
            "  "
        };
        let style = if idx == modal.selected_idx {
            Style::default()
                .fg(Color::Black)
                .bg(Color::Cyan)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(Color::White)
        };
        lines.push(Line::from(Span::styled(
            format!("{marker}[{}] {} ({:?})", idx + 1, opt.name, opt.kind),
            style,
        )));
    }
    lines.push(Line::from(""));
    lines.push(Line::from(Span::styled(
        "Keys: [y] allow once | [a] allow always | [n/Esc] reject | [Enter] confirm",
        Style::default().fg(Color::DarkGray),
    )));

    let modal_widget = Paragraph::new(lines)
        .block(
            Block::default()
                .title(" Permission Request ")
                .borders(Borders::ALL)
                .style(Style::default().fg(Color::Yellow)),
        )
        .wrap(Wrap { trim: false });
    frame.render_widget(modal_widget, popup);
}
