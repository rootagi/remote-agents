use crate::transport::{SshBridgeProcess, SshEndpoint, SshError, SshTransport};
use sha2::{Digest, Sha256};
use std::path::PathBuf;
use thiserror::Error;
use tracing::{debug, info};

const DAEMON_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Error)]
pub enum BootstrapError {
    #[error("SSH error: {0}")]
    Ssh(#[from] SshError),
    #[error(
        "unsupported remote platform `{0}`; remote-agentsd currently targets 64-bit Linux (x86_64 or aarch64)"
    )]
    UnsupportedPlatform(String),
    #[error(
        "could not locate local `remote-agentsd` binary for upload (set REMOTE_AGENTS_DAEMON_BIN or build `ra-daemon`)"
    )]
    MissingLocalDaemonBinary,
    #[error("failed reading local daemon binary {path}: {source}")]
    ReadLocalBinary {
        path: String,
        source: std::io::Error,
    },
    #[error("remote daemon upload or startup failed: {0}")]
    RemoteInstall(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootstrapOutcome {
    pub remote_arch: String,
    pub uploaded_daemon: bool,
    pub daemon_version: String,
}

/// Probes, uploads (when missing or mismatched), starts, and bridges `remote-agentsd`.
pub struct DaemonBootstrapper<'a, T: SshTransport> {
    transport: &'a T,
}

impl<'a, T: SshTransport> DaemonBootstrapper<'a, T> {
    #[must_use]
    pub fn new(transport: &'a T) -> Self {
        Self { transport }
    }

    /// Ensure `remote-agentsd` is installed and running on the target host, then open `stdio-bridge`.
    pub async fn connect_bridge(
        &self,
        endpoint: SshEndpoint<'_>,
        prefer_systemd_user: bool,
    ) -> Result<(BootstrapOutcome, SshBridgeProcess), BootstrapError> {
        let probe_cmd = "uname -sm; \"$HOME/.local/share/remote-agents/bin/remote-agentsd\" --version 2>/dev/null || echo MISSING";
        let probe = self
            .transport
            .exec_capture(endpoint.clone(), probe_cmd, None)
            .await?;

        let stdout = String::from_utf8_lossy(&probe.stdout);
        let mut lines = stdout.lines();
        let platform = lines.next().unwrap_or_default().trim().to_string();
        let arch = parse_linux_arch(&platform)?;
        let version_line = lines.next().unwrap_or("MISSING").trim();
        let expected = format!("remote-agentsd {DAEMON_VERSION}");

        let uploaded_daemon = if version_line != expected {
            info!(%arch, found = %version_line, expected = %expected, "bootstrapping remote-agentsd");
            self.upload_daemon(&endpoint, &arch).await?;
            true
        } else {
            debug!("remote-agentsd already up to date");
            false
        };

        self.ensure_running(&endpoint, prefer_systemd_user).await?;

        let bridge_cmd =
            "sh -c 'exec \"$HOME/.local/share/remote-agents/bin/remote-agentsd\" stdio-bridge'";
        let bridge = self.transport.spawn_piped(endpoint, bridge_cmd).await?;

        Ok((
            BootstrapOutcome {
                remote_arch: arch,
                uploaded_daemon,
                daemon_version: DAEMON_VERSION.to_string(),
            },
            bridge,
        ))
    }

    async fn upload_daemon(
        &self,
        endpoint: &SshEndpoint<'_>,
        arch: &str,
    ) -> Result<(), BootstrapError> {
        let local_bin =
            find_local_daemon_binary(arch).ok_or(BootstrapError::MissingLocalDaemonBinary)?;
        let bytes = tokio::fs::read(&local_bin).await.map_err(|source| {
            BootstrapError::ReadLocalBinary {
                path: local_bin.display().to_string(),
                source,
            }
        })?;

        let raw_digest = Sha256::digest(&bytes);
        let digest: String = raw_digest.iter().map(|b| format!("{b:02x}")).collect();
        let remote_cmd = format!(
            "sh -ec 'umask 077; \
             mkdir -p \"$HOME/.local/share/remote-agents/bin\" \"$HOME/.local/share/remote-agents/tmp\"; \
             tmp=$(mktemp \"$HOME/.local/share/remote-agents/tmp/daemon.XXXXXX\"); \
             cat > \"$tmp\"; \
             if command -v sha256sum >/dev/null 2>&1; then got=$(sha256sum \"$tmp\" | cut -d\" \" -f1); \
             elif command -v shasum >/dev/null 2>&1; then got=$(shasum -a 256 \"$tmp\" | cut -d\" \" -f1); \
             else echo \"missing sha256 tool\" >&2; rm -f \"$tmp\"; exit 1; fi; \
             if [ \"$got\" != \"{digest}\" ]; then echo \"sha256 mismatch\" >&2; rm -f \"$tmp\"; exit 1; fi; \
             chmod 0700 \"$tmp\"; \
             target=\"$HOME/.local/share/remote-agents/bin/remote-agentsd-{DAEMON_VERSION}\"; \
             mv -f \"$tmp\" \"$target\"; \
             ln -sfn \"$target\" \"$HOME/.local/share/remote-agents/bin/remote-agentsd\"'"
        );

        let res = self
            .transport
            .exec_capture(endpoint.clone(), &remote_cmd, Some(&bytes))
            .await?;

        if !res.success {
            return Err(BootstrapError::RemoteInstall(format!(
                "upload exited {:?}: {}",
                res.status_code, res.stderr
            )));
        }

        Ok(())
    }

    async fn ensure_running(
        &self,
        endpoint: &SshEndpoint<'_>,
        prefer_systemd_user: bool,
    ) -> Result<(), BootstrapError> {
        let systemd_flag = if prefer_systemd_user { "1" } else { "0" };
        let cmd = format!(
            "sh -ec 'bin=\"$HOME/.local/share/remote-agents/bin/remote-agentsd\"; \
             if \"$bin\" status >/dev/null 2>&1; then exit 0; fi; \
             if [ \"{systemd_flag}\" = \"1\" ] && command -v systemd-run >/dev/null 2>&1 && \
                command -v loginctl >/dev/null 2>&1 && \
                [ \"$(loginctl show-user \"$USER\" -p Linger --value 2>/dev/null || echo no)\" = \"yes\" ]; then \
                 systemd-run --user --unit=remote-agentsd --collect \"$bin\" run >/dev/null 2>&1 || \"$bin\" run --daemonize; \
             else \
                 \"$bin\" run --daemonize; \
             fi'"
        );
        let res = self
            .transport
            .exec_capture(endpoint.clone(), &cmd, None)
            .await?;
        if !res.success {
            return Err(BootstrapError::RemoteInstall(format!(
                "daemon start failed ({:?}): {}",
                res.status_code, res.stderr
            )));
        }
        Ok(())
    }
}

/// Validate `uname -sm` output and normalize to `x86_64` or `aarch64`.
pub fn parse_linux_arch(uname_sm: &str) -> Result<String, BootstrapError> {
    let mut parts = uname_sm.split_whitespace();
    let os = parts.next().unwrap_or_default();
    let arch = parts.next().unwrap_or_default();
    if os != "Linux" {
        return Err(BootstrapError::UnsupportedPlatform(uname_sm.to_string()));
    }
    match arch {
        "x86_64" | "amd64" => Ok("x86_64".into()),
        "aarch64" | "arm64" => Ok("aarch64".into()),
        _ => Err(BootstrapError::UnsupportedPlatform(uname_sm.to_string())),
    }
}

/// Locate a local `remote-agentsd` binary suitable for uploading to `arch`.
#[must_use]
pub fn find_local_daemon_binary(arch: &str) -> Option<PathBuf> {
    if let Some(explicit) = std::env::var_os("REMOTE_AGENTS_DAEMON_BIN") {
        let p = PathBuf::from(explicit);
        if p.is_file() {
            return Some(p);
        }
    }

    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        for candidate in [
            dir.join(format!("remote-agentsd-linux-{arch}")),
            dir.join("remote-agentsd"),
        ] {
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }

    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_supported_linux_architectures() {
        assert_eq!(parse_linux_arch("Linux x86_64").unwrap(), "x86_64");
        assert_eq!(parse_linux_arch("Linux aarch64").unwrap(), "aarch64");
        assert!(parse_linux_arch("Darwin arm64").is_err());
        assert!(parse_linux_arch("Linux i686").is_err());
    }
}
