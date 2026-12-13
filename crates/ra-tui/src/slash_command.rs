use strum::IntoEnumIterator;
use strum_macros::AsRefStr;
use strum_macros::EnumIter;
use strum_macros::EnumString;
use strum_macros::IntoStaticStr;

/// Built-in slash commands available in `ra-tui`.
///
/// Order controls default presentation order in the `/command` popup.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Hash, EnumString, EnumIter, AsRefStr, IntoStaticStr,
)]
#[strum(serialize_all = "kebab-case")]
pub enum SlashCommand {
    Sessions,
    Hosts,
    Mounts,
    Diff,
    Plan,
    Model,
    Reasoning,
    Mode,
    Usage,
    Takeover,
    Readonly,
    Worktree,
    Undo,
    Rewind,
    Fork,
    Ports,
    Open,
    Attach,
    Secret,
    Auth,
    Audit,
    Toc,
    Transcript,
    Copy,
    Export,
    Status,
    Clear,
    Detach,
    Quit,
    Exit,
}

impl SlashCommand {
    /// User-visible description shown in the `/command` popup.
    pub fn description(self) -> &'static str {
        match self {
            Self::Sessions => "switch or inspect sessions across remote hosts (Ctrl+S)",
            Self::Hosts => "list configured SSH hosts and connection status",
            Self::Mounts => "list mounted local and remote workspaces in this session",
            Self::Diff => "inspect remote git status and unified diff over SSH (Ctrl+G)",
            Self::Plan => "show the current agent execution plan and steps",
            Self::Model => "switch the active agent model or reasoning effort",
            Self::Reasoning => "choose reasoning effort level (alias: /effort)",
            Self::Mode => "switch agent approval or collaboration mode",
            Self::Usage => "show model, context window bar, token breakdown, and rate limits",
            Self::Takeover => "acquire the [Controller] write lock on this session",
            Self::Readonly => "step down to [ReadOnly] observer mode",
            Self::Worktree => "inspect the active remote git worktree and branch",
            Self::Undo => "revert the remote workspace to right before the last turn",
            Self::Rewind => {
                "pick a prior turn checkpoint and rewind the remote workspace (/rewind [turn])"
            }
            Self::Fork => {
                "fork a prior turn checkpoint into a fresh remote git worktree (/fork <turn> [name])"
            }
            Self::Ports => "list listening remote ports and active Mux v3 port tunnels",
            Self::Open => "tunnel a remote localhost port to 127.0.0.1 over Mux v3 (/open <port>)",
            Self::Attach => "upload a local file or image to the remote session",
            Self::Secret => "enter or update a Model B credential in the local OS keyring",
            Self::Auth => "show Model A / Model B broker authentication status",
            Self::Audit => "view recent remote daemon audit log entries",
            Self::Toc => {
                "open session table of contents / jump palette (Ctrl+P · Ctrl+B side rail · alias: /outline)"
            }
            Self::Transcript => "open the full scrollable transcript viewer (Ctrl+T)",
            Self::Copy => {
                "copy response, turn, prompt, code block, diff, or whole session (/copy [target])"
            }
            Self::Export => {
                "export session or turn transcript to a local Markdown file (/export [path] [--full|--qa|--turn N])"
            }
            Self::Status => "show remote session telemetry, SSH status, and token usage",
            Self::Clear => "clear the visible viewport",
            Self::Detach => "detach cleanly while keeping the remote session running",
            Self::Quit | Self::Exit => "detach and exit ra-tui",
        }
    }

    /// Command name without the leading '/'.
    pub fn command(self) -> &'static str {
        self.into()
    }

    /// Whether this command accepts inline arguments after a space (e.g. `/attach ./img.png`).
    pub fn supports_inline_args(self) -> bool {
        matches!(
            self,
            Self::Model
                | Self::Reasoning
                | Self::Mode
                | Self::Rewind
                | Self::Fork
                | Self::Open
                | Self::Attach
                | Self::Secret
                | Self::Sessions
                | Self::Audit
                | Self::Diff
                | Self::Toc
                | Self::Copy
                | Self::Export
        )
    }

    /// Whether this command can run while an agent turn is in progress.
    pub fn available_during_task(self) -> bool {
        matches!(
            self,
            Self::Sessions
                | Self::Hosts
                | Self::Mounts
                | Self::Diff
                | Self::Plan
                | Self::Takeover
                | Self::Readonly
                | Self::Worktree
                | Self::Ports
                | Self::Open
                | Self::Secret
                | Self::Auth
                | Self::Audit
                | Self::Toc
                | Self::Transcript
                | Self::Copy
                | Self::Export
                | Self::Usage
                | Self::Status
                | Self::Clear
                | Self::Detach
                | Self::Quit
                | Self::Exit
        )
    }

    /// Whether this command can run while attached as `[ReadOnly]`.
    pub fn allowed_in_readonly(self) -> bool {
        matches!(
            self,
            Self::Sessions
                | Self::Hosts
                | Self::Mounts
                | Self::Diff
                | Self::Plan
                | Self::Takeover
                | Self::Readonly
                | Self::Worktree
                | Self::Ports
                | Self::Open
                | Self::Auth
                | Self::Audit
                | Self::Toc
                | Self::Transcript
                | Self::Copy
                | Self::Export
                | Self::Usage
                | Self::Status
                | Self::Clear
                | Self::Detach
                | Self::Quit
                | Self::Exit
        )
    }

    /// Whether this command appears in the default popup list without an exact query.
    pub fn is_visible(self) -> bool {
        !matches!(self, Self::Exit)
    }
}

/// Return all built-in slash commands in presentation order.
pub fn built_in_slash_commands() -> Vec<(&'static str, SlashCommand)> {
    SlashCommand::iter().map(|c| (c.command(), c)).collect()
}

/// Parse a leading `/command [args...]` input into a built-in command and optional argument string.
pub fn parse_builtin_slash_command(input: &str) -> Option<(SlashCommand, &str)> {
    let trimmed = input.trim();
    let rest = trimmed.strip_prefix('/')?;
    let (name, args) = match rest.find(char::is_whitespace) {
        Some(idx) => (&rest[..idx], rest[idx..].trim()),
        None => (rest, ""),
    };
    let cmd = match name {
        "effort" => SlashCommand::Reasoning,
        "outline" => SlashCommand::Toc,
        other => other.parse::<SlashCommand>().ok()?,
    };
    Some((cmd, args))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_builtin_commands_with_and_without_args() {
        assert_eq!(
            parse_builtin_slash_command("/diff"),
            Some((SlashCommand::Diff, ""))
        );
        assert_eq!(
            parse_builtin_slash_command("/attach ./shot.png"),
            Some((SlashCommand::Attach, "./shot.png"))
        );
        assert_eq!(
            parse_builtin_slash_command("/exit"),
            Some((SlashCommand::Exit, ""))
        );
        assert_eq!(parse_builtin_slash_command("hello"), None);
    }

    #[test]
    fn readonly_allows_takeover_and_blocks_attach() {
        assert!(SlashCommand::Takeover.allowed_in_readonly());
        assert!(SlashCommand::Diff.allowed_in_readonly());
        assert!(SlashCommand::Mounts.allowed_in_readonly());
        assert!(SlashCommand::Mounts.available_during_task());
        assert_eq!(
            parse_builtin_slash_command("/mounts"),
            Some((SlashCommand::Mounts, ""))
        );
        assert!(!SlashCommand::Attach.allowed_in_readonly());
        assert!(!SlashCommand::Model.allowed_in_readonly());
        assert!(SlashCommand::Toc.allowed_in_readonly());
        assert!(SlashCommand::Export.allowed_in_readonly());
        assert!(SlashCommand::Copy.supports_inline_args());
        assert_eq!(
            parse_builtin_slash_command("/outline"),
            Some((SlashCommand::Toc, ""))
        );
        assert_eq!(
            parse_builtin_slash_command("/toc side"),
            Some((SlashCommand::Toc, "side"))
        );
        assert_eq!(
            parse_builtin_slash_command("/export ./chat.md --full"),
            Some((SlashCommand::Export, "./chat.md --full"))
        );
    }
}
