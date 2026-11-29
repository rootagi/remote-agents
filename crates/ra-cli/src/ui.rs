use ra_proto::{
    NormalizedSessionEvent, PermissionDecision, PermissionOptionKindLite, SequencedEvent,
    sanitize_terminal_text,
};
use std::io::Write;

/// Render a normalized session event cleanly for terminal users (with ANSI sanitization).
pub fn render_event(ev: &SequencedEvent, json_mode: bool) {
    if json_mode {
        if let Ok(line) = serde_json::to_string(ev) {
            println!("{line}");
        }
        return;
    }

    match &ev.event {
        NormalizedSessionEvent::SessionCreated {
            agent_id,
            upstream_session_id,
            cwd,
        } => {
            println!("[session] {agent_id} ready ({upstream_session_id}) in {cwd}");
        }
        NormalizedSessionEvent::StateChanged { status, detail } => {
            if let Some(d) = detail {
                println!("[state] {status:?}: {}", sanitize_terminal_text(d));
            }
        }
        NormalizedSessionEvent::UserMessage { text } => {
            println!("\nyou> {}", sanitize_terminal_text(text));
        }
        NormalizedSessionEvent::MessageChunk { text } => {
            print!("{}", sanitize_terminal_text(text));
            let _ = std::io::stdout().flush();
        }
        NormalizedSessionEvent::ThoughtChunk { text } => {
            let clean = sanitize_terminal_text(text);
            if !clean.trim().is_empty() {
                eprint!("\x1b[2m{clean}\x1b[0m");
            }
        }
        NormalizedSessionEvent::ToolCallUpdate {
            title,
            kind,
            status,
            locations,
            ..
        } => {
            let label = title.as_deref().unwrap_or("tool");
            let k = kind
                .as_ref()
                .map(|x| format!("{x:?}"))
                .unwrap_or_else(|| "tool".into());
            let s = status
                .as_ref()
                .map(|x| format!("{x:?}"))
                .unwrap_or_else(|| "update".into());
            let locs = if locations.is_empty() {
                String::new()
            } else {
                format!(" ({})", sanitize_terminal_text(&locations.join(", ")))
            };
            println!(
                "\n[tool:{k} -> {s}] {}{locs}",
                sanitize_terminal_text(label)
            );
        }
        NormalizedSessionEvent::PlanUpdate { entries } => {
            println!("\n[plan]");
            for item in entries {
                println!("  - {}", sanitize_terminal_text(item));
            }
        }
        NormalizedSessionEvent::PermissionRequested {
            title,
            kind,
            locations,
            ..
        } => {
            println!("\n[permission:{kind:?}] {}", sanitize_terminal_text(title));
            for loc in locations {
                println!("  path: {}", sanitize_terminal_text(loc));
            }
        }
        NormalizedSessionEvent::PermissionResolved { decision, .. } => {
            println!("[permission] decision: {decision:?}");
        }
        NormalizedSessionEvent::TurnCompleted { stop_reason } => {
            println!("\n[done] {stop_reason}");
        }
        NormalizedSessionEvent::Notice { level, message } => {
            eprintln!("[{level}] {}", sanitize_terminal_text(message));
        }
        NormalizedSessionEvent::AuthRequired { message } => {
            eprintln!("[auth_required] {}", sanitize_terminal_text(message));
        }
        NormalizedSessionEvent::AgentExited {
            exit_code,
            stderr_tail,
        } => {
            eprintln!("\n[agent exited: {exit_code:?}]");
            if !stderr_tail.is_empty() {
                eprintln!("{}", sanitize_terminal_text(stderr_tail));
            }
        }
        NormalizedSessionEvent::ControllerChanged {
            new_controller,
            reason,
        } => {
            eprintln!(
                "[lock] controller -> {} ({})",
                new_controller.as_deref().unwrap_or("none"),
                sanitize_terminal_text(reason)
            );
        }
        NormalizedSessionEvent::DetachedByTakeover { by_client } => {
            eprintln!(
                "\n[takeover] write control transferred to client {}; switched to [ReadOnly] observer",
                sanitize_terminal_text(by_client)
            );
        }
        NormalizedSessionEvent::BrokerDisconnected { message } => {
            eprintln!("\n[broker] {}", sanitize_terminal_text(message));
        }
        NormalizedSessionEvent::AvailableCommandsUpdated { commands } => {
            if !commands.is_empty() {
                let names = commands
                    .iter()
                    .map(|c| format!("/{}", c.name.trim_start_matches('/')))
                    .collect::<Vec<_>>()
                    .join(", ");
                eprintln!("[commands] {}", sanitize_terminal_text(&names));
            }
        }
        NormalizedSessionEvent::CurrentModeUpdated { mode_id } => {
            eprintln!("[mode] {}", sanitize_terminal_text(mode_id));
        }
        NormalizedSessionEvent::ConfigOptionsUpdated { options } => {
            if !options.is_empty() {
                let summary = options
                    .iter()
                    .map(|o| format!("{}={}", o.config_id, o.current_value))
                    .collect::<Vec<_>>()
                    .join(", ");
                eprintln!("[config] {}", sanitize_terminal_text(&summary));
            }
        }
        NormalizedSessionEvent::UsageUpdated {
            used_tokens,
            context_size,
            ..
        } => {
            eprintln!("[usage] {used_tokens}/{context_size} tokens");
        }
        NormalizedSessionEvent::ToolCallDiff { diffs, .. } => {
            for diff in diffs {
                println!("[diff] {}", sanitize_terminal_text(&diff.path));
            }
        }
        NormalizedSessionEvent::ToolCallOutputDelta { text, .. } => {
            print!("{}", sanitize_terminal_text(text));
            let _ = std::io::stdout().flush();
        }
        NormalizedSessionEvent::IdentityBundleRefreshed { .. } => {}
        NormalizedSessionEvent::ListeningPortsChanged { ports } => {
            if !ports.is_empty() {
                let list: Vec<String> = ports.iter().map(|p| format!(":{}", p.port)).collect();
                eprintln!("[ports] remote listening: {}", list.join(", "));
            }
        }
        NormalizedSessionEvent::CheckpointCaptured { checkpoint } => {
            eprintln!(
                "[checkpoint] turn {} ({})",
                checkpoint.turn_number,
                &checkpoint.commit_sha[..checkpoint.commit_sha.len().min(7)]
            );
        }
    }
}

/// Prompt the user synchronously in the terminal to answer a `PermissionRequested` event.
pub fn prompt_permission_decision(
    options: &[ra_proto::PermissionOptionSummary],
) -> PermissionDecision {
    if options.is_empty() {
        return PermissionDecision::Cancelled;
    }

    for (idx, opt) in options.iter().enumerate() {
        println!(
            "  [{}] {} ({:?})",
            idx + 1,
            sanitize_terminal_text(&opt.name),
            opt.kind
        );
    }
    print!("Select option number, [y] allow once, [n] deny/cancel > ");
    let _ = std::io::stdout().flush();

    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return PermissionDecision::Cancelled;
    }
    let trimmed = line.trim().to_ascii_lowercase();

    if (trimmed == "y" || trimmed == "yes")
        && let Some(opt) = options
            .iter()
            .find(|o| o.kind == PermissionOptionKindLite::AllowOnce)
            .or_else(|| {
                options
                    .iter()
                    .find(|o| o.kind == PermissionOptionKindLite::AllowAlways)
            })
    {
        return PermissionDecision::Selected(opt.option_id.clone());
    }
    if trimmed == "n" || trimmed == "no" || trimmed.is_empty() {
        if let Some(opt) = options
            .iter()
            .find(|o| o.kind == PermissionOptionKindLite::RejectOnce)
        {
            return PermissionDecision::Selected(opt.option_id.clone());
        }
        return PermissionDecision::Cancelled;
    }
    if let Ok(idx) = trimmed.parse::<usize>()
        && idx >= 1
        && idx <= options.len()
    {
        return PermissionDecision::Selected(options[idx - 1].option_id.clone());
    }

    PermissionDecision::Cancelled
}
