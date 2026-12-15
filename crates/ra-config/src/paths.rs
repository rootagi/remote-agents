use std::path::{Path, PathBuf};

/// Standard local XDG paths used by `remote-agents`.
#[derive(Debug, Clone)]
pub struct AppPaths {
    pub config_file: PathBuf,
    pub state_dir: PathBuf,
    pub data_dir: PathBuf,
}

impl AppPaths {
    /// Discover user-local XDG paths, honoring `REMOTE_AGENTS_CONFIG` and `XDG_*` env vars.
    #[must_use]
    pub fn resolve(config_override: Option<&Path>) -> Self {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."));

        let config_dir = std::env::var_os("XDG_CONFIG_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
            .join("remote-agents");

        let state_dir = std::env::var_os("XDG_STATE_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/state"))
            .join("remote-agents");

        let data_dir = std::env::var_os("XDG_DATA_HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"))
            .join("remote-agents");

        let config_file = config_override
            .map(Path::to_path_buf)
            .or_else(|| std::env::var_os("REMOTE_AGENTS_CONFIG").map(PathBuf::from))
            .unwrap_or_else(|| config_dir.join("config.toml"));

        Self {
            config_file,
            state_dir,
            data_dir,
        }
    }

    /// Audit log file (`audit.jsonl`) for a remote host ID.
    #[must_use]
    pub fn audit_log_file(&self, host_id: &str) -> PathBuf {
        self.state_dir.join(host_id).join("audit.jsonl")
    }

    /// Root directory for isolated remote Git worktrees (`~/.local/share/remote-agents/worktrees`).
    #[must_use]
    pub fn worktrees_dir(&self) -> PathBuf {
        self.data_dir.join("worktrees")
    }

    /// Per-session `0700` staging directory for local attachments.
    #[must_use]
    pub fn attachments_dir(&self, host_id: &str, session_id: &str) -> PathBuf {
        self.state_dir
            .join(host_id)
            .join("attachments")
            .join(session_id)
    }

    /// Directory for locally persisted `--teleport` and `mesh` session transcripts
    /// (`~/.local/state/remote-agents/teleport-sessions`).
    #[must_use]
    pub fn teleport_sessions_dir(&self) -> PathBuf {
        self.state_dir.join("teleport-sessions")
    }

    /// Context state file path, optionally scoped by `REMOTE_AGENTS_PROFILE`.
    #[must_use]
    pub fn context_file(&self, profile: Option<&str>) -> PathBuf {
        let effective = profile
            .map(str::to_owned)
            .or_else(|| std::env::var("REMOTE_AGENTS_PROFILE").ok());
        match effective {
            Some(p) if !p.trim().is_empty() => {
                let sanitized: String = p
                    .chars()
                    .map(|c| {
                        if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                            c
                        } else {
                            '_'
                        }
                    })
                    .collect();
                self.state_dir.join(format!("context-{sanitized}.toml"))
            }
            _ => self.state_dir.join("context.toml"),
        }
    }
}

/// Create a directory (and parents) and restrict permissions to `0700` on Unix.
pub fn ensure_private_dir(path: &Path) -> std::io::Result<()> {
    std::fs::create_dir_all(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// Compute remote daemon base directories under `$HOME` on a Linux target.
#[must_use]
pub fn remote_daemon_bin_path(version: &str) -> String {
    format!("$HOME/.local/share/remote-agents/bin/remote-agentsd-{version}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn teleport_sessions_dir_is_under_state_dir() {
        let paths = AppPaths {
            config_file: PathBuf::from("/tmp/cfg/config.toml"),
            state_dir: PathBuf::from("/tmp/state/remote-agents"),
            data_dir: PathBuf::from("/tmp/data/remote-agents"),
        };
        assert_eq!(
            paths.teleport_sessions_dir(),
            PathBuf::from("/tmp/state/remote-agents/teleport-sessions")
        );
    }
}
