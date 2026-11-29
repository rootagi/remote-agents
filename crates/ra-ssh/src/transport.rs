use ra_config::SshConfig;
use std::future::Future;
use std::pin::Pin;
use std::process::Stdio;
use thiserror::Error;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::process::{Child, Command};

#[derive(Debug, Error)]
pub enum SshError {
    #[error("failed spawning OpenSSH binary `{bin}`: {source}")]
    Spawn { bin: String, source: std::io::Error },
    #[error("SSH connection to {destination} failed ({kind}): {detail}")]
    Connection {
        destination: String,
        kind: SshFailureKind,
        detail: String,
    },
    #[error("remote command exited with status {code:?}: {stderr}")]
    RemoteCommand { code: Option<i32>, stderr: String },
    #[error("SSH I/O error: {0}")]
    Io(#[from] std::io::Error),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SshFailureKind {
    HostKeyRejected,
    AuthFailed,
    Unreachable,
    Timeout,
    Other,
}

impl std::fmt::Display for SshFailureKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HostKeyRejected => f.write_str("HOSTKEY_REJECTED"),
            Self::AuthFailed => f.write_str("AUTH_FAILED"),
            Self::Unreachable => f.write_str("UNREACHABLE"),
            Self::Timeout => f.write_str("TIMEOUT"),
            Self::Other => f.write_str("SSH_ERROR"),
        }
    }
}

/// Captured stdout/stderr/exit status from a one-shot remote command.
#[derive(Debug, Clone)]
pub struct SshCaptureOutput {
    pub status_code: Option<i32>,
    pub success: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}

/// Live piped streams for the `stdio-bridge` channel (OpenSSH subprocess or embedded `russh`).
pub struct SshBridgeProcess {
    pub child: Option<Child>,
    pub stdin: Pin<Box<dyn AsyncWrite + Send>>,
    pub stdout: Pin<Box<dyn AsyncRead + Send>>,
    pub _guard: Option<Box<dyn Send + Sync>>,
}

/// Target specification passed to `SshTransport`.
#[derive(Debug, Clone)]
pub struct SshEndpoint<'a> {
    pub destination: &'a str,
    pub port: Option<u16>,
    pub identity_file: Option<&'a str>,
    pub batch_mode: bool,
}

/// Abstraction over SSH execution so OpenSSH, `russh`, and mock transports share one interface.
pub trait SshTransport: Send + Sync {
    fn exec_capture<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
        stdin_bytes: Option<&'a [u8]>,
    ) -> Pin<Box<dyn Future<Output = Result<SshCaptureOutput, SshError>> + Send + 'a>>;

    fn spawn_piped<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<SshBridgeProcess, SshError>> + Send + 'a>>;
}

/// Production transport wrapping the system `ssh` executable.
#[derive(Debug, Clone)]
pub struct OpenSshTransport {
    config: SshConfig,
}

impl OpenSshTransport {
    #[must_use]
    pub fn new(config: SshConfig) -> Self {
        Self { config }
    }

    fn build_base_command_with_forwards(
        &self,
        endpoint: &SshEndpoint<'_>,
        allocate_tty: bool,
        local_forwards: &[String],
    ) -> Command {
        let mut cmd = Command::new(&self.config.binary);
        cmd.arg(if allocate_tty { "-t" } else { "-T" });
        cmd.args(["-o", "ControlMaster=no"]);
        cmd.args(["-o", "ControlPath=none"]);
        cmd.args(["-o", "RemoteCommand=none"]);
        cmd.args(["-o", "ForwardAgent=no"]);
        cmd.args(["-o", "ForwardX11=no"]);
        cmd.args([
            "-o",
            &format!("ConnectTimeout={}", self.config.connect_timeout_secs),
        ]);
        cmd.args([
            "-o",
            &format!(
                "ServerAliveInterval={}",
                self.config.server_alive_interval_secs
            ),
        ]);
        cmd.args([
            "-o",
            &format!("ServerAliveCountMax={}", self.config.server_alive_count_max),
        ]);
        cmd.args([
            "-o",
            &format!(
                "StrictHostKeyChecking={}",
                self.config.strict_host_key_checking.as_ssh_arg()
            ),
        ]);
        if !local_forwards.is_empty() {
            cmd.args(["-o", "ExitOnForwardFailure=no"]);
            for fwd in local_forwards {
                cmd.args(["-L", fwd]);
            }
        }
        if endpoint.batch_mode {
            cmd.args(["-o", "BatchMode=yes"]);
        }
        if let Some(port) = endpoint.port {
            cmd.args(["-p", &port.to_string()]);
        }
        if let Some(id) = endpoint.identity_file {
            cmd.args(["-i", id]);
        }
        cmd.arg("--").arg(endpoint.destination);
        cmd
    }

    fn build_base_command(&self, endpoint: &SshEndpoint<'_>, allocate_tty: bool) -> Command {
        self.build_base_command_with_forwards(endpoint, allocate_tty, &[])
    }

    /// Build the exact OpenSSH argument list for an interactive TTY command with optional `-L` forwards.
    #[must_use]
    pub fn build_interactive_tty_args(
        &self,
        endpoint: &SshEndpoint<'_>,
        local_forwards: &[String],
        remote_command: &str,
    ) -> Vec<String> {
        let mut cmd = self.build_base_command_with_forwards(endpoint, true, local_forwards);
        cmd.arg(remote_command);
        cmd.as_std()
            .get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    /// Execute an interactive command with PTY allocation (`ssh -t`) and optional `-L` local port forwards.
    pub async fn run_interactive_tty_with_forwards(
        &self,
        endpoint: SshEndpoint<'_>,
        local_forwards: &[String],
        remote_command: &str,
    ) -> Result<Option<i32>, SshError> {
        let mut cmd = self.build_base_command_with_forwards(&endpoint, true, local_forwards);
        cmd.arg(remote_command);
        cmd.stdin(Stdio::inherit());
        cmd.stdout(Stdio::inherit());
        cmd.stderr(Stdio::inherit());

        let mut child = cmd.spawn().map_err(|source| SshError::Spawn {
            bin: self.config.binary.clone(),
            source,
        })?;
        let status = child.wait().await?;
        if status.code() == Some(255) {
            return Err(SshError::Connection {
                destination: endpoint.destination.to_string(),
                kind: SshFailureKind::Other,
                detail: "interactive SSH session exited with status 255".into(),
            });
        }
        Ok(status.code())
    }

    /// Execute an interactive command with PTY allocation (`ssh -t`) for provider login flows.
    pub async fn run_interactive_tty(
        &self,
        endpoint: SshEndpoint<'_>,
        remote_command: &str,
    ) -> Result<Option<i32>, SshError> {
        self.run_interactive_tty_with_forwards(endpoint, &[], remote_command)
            .await
    }
}

/// POSIX single-quote wrap an argument vector for safe execution via `ssh ... sh -lc '...'`.
#[must_use]
pub fn shell_join_posix(args: &[String]) -> String {
    args.iter()
        .map(|arg| {
            let escaped = arg.replace('\'', "'\"'\"'");
            format!("'{escaped}'")
        })
        .collect::<Vec<_>>()
        .join(" ")
}

impl SshTransport for OpenSshTransport {
    fn exec_capture<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
        stdin_bytes: Option<&'a [u8]>,
    ) -> Pin<Box<dyn Future<Output = Result<SshCaptureOutput, SshError>> + Send + 'a>> {
        Box::pin(async move {
            let mut cmd = self.build_base_command(&endpoint, false);
            cmd.arg(remote_command);
            cmd.stdin(if stdin_bytes.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            });
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::piped());

            #[cfg(target_os = "linux")]
            unsafe {
                cmd.pre_exec(|| {
                    let _ = rustix::process::set_parent_process_death_signal(Some(
                        rustix::process::Signal::TERM,
                    ));
                    Ok(())
                });
            }

            let mut child = cmd.spawn().map_err(|source| SshError::Spawn {
                bin: self.config.binary.clone(),
                source,
            })?;

            if let Some(bytes) = stdin_bytes
                && let Some(mut stdin) = child.stdin.take()
            {
                stdin.write_all(bytes).await?;
                stdin.shutdown().await?;
            }

            let mut stdout = Vec::new();
            let mut stderr_buf = Vec::new();
            if let Some(mut out_reader) = child.stdout.take() {
                out_reader.read_to_end(&mut stdout).await?;
            }
            if let Some(mut err_reader) = child.stderr.take() {
                err_reader.read_to_end(&mut stderr_buf).await?;
            }

            let status = child.wait().await?;
            let stderr = String::from_utf8_lossy(&stderr_buf).trim().to_string();

            if status.code() == Some(255) {
                return Err(SshError::Connection {
                    destination: endpoint.destination.to_string(),
                    kind: classify_ssh_stderr(&stderr),
                    detail: stderr,
                });
            }

            Ok(SshCaptureOutput {
                status_code: status.code(),
                success: status.success(),
                stdout,
                stderr,
            })
        })
    }

    fn spawn_piped<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<SshBridgeProcess, SshError>> + Send + 'a>> {
        Box::pin(async move {
            let mut cmd = self.build_base_command(&endpoint, false);
            cmd.arg(remote_command);
            cmd.stdin(Stdio::piped());
            cmd.stdout(Stdio::piped());
            cmd.stderr(Stdio::inherit());
            cmd.kill_on_drop(true);

            #[cfg(target_os = "linux")]
            unsafe {
                cmd.pre_exec(|| {
                    let _ = rustix::process::set_parent_process_death_signal(Some(
                        rustix::process::Signal::TERM,
                    ));
                    Ok(())
                });
            }

            let mut child = cmd.spawn().map_err(|source| SshError::Spawn {
                bin: self.config.binary.clone(),
                source,
            })?;
            let stdin = child
                .stdin
                .take()
                .ok_or_else(|| SshError::Io(std::io::Error::other("missing ssh stdin pipe")))?;
            let stdout = child
                .stdout
                .take()
                .ok_or_else(|| SshError::Io(std::io::Error::other("missing ssh stdout pipe")))?;

            Ok(SshBridgeProcess {
                child: Some(child),
                stdin: Box::pin(stdin),
                stdout: Box::pin(stdout),
                _guard: None,
            })
        })
    }
}

/// Classify OpenSSH exit-255 error messages into actionable categories.
#[must_use]
pub fn classify_ssh_stderr(stderr: &str) -> SshFailureKind {
    let lower = stderr.to_ascii_lowercase();
    if lower.contains("host key verification failed")
        || lower.contains("remote host identification has changed")
        || lower.contains("host key is known")
        || lower.contains("host key for") && lower.contains("has changed")
        || lower.contains("stricthostkeychecking")
    {
        SshFailureKind::HostKeyRejected
    } else if lower.contains("permission denied") || lower.contains("authentication failed") {
        SshFailureKind::AuthFailed
    } else if lower.contains("timed out") {
        SshFailureKind::Timeout
    } else if lower.contains("could not resolve hostname")
        || lower.contains("name or service not known")
        || lower.contains("connection refused")
        || lower.contains("no route to host")
        || lower.contains("network is unreachable")
    {
        SshFailureKind::Unreachable
    } else {
        SshFailureKind::Other
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_openssh_failures() {
        assert_eq!(
            classify_ssh_stderr("Host key verification failed."),
            SshFailureKind::HostKeyRejected
        );
        assert_eq!(
            classify_ssh_stderr("alice@devbox: Permission denied (publickey)."),
            SshFailureKind::AuthFailed
        );
        assert_eq!(
            classify_ssh_stderr("ssh: connect to host 10.0.0.1 port 22: Connection timed out"),
            SshFailureKind::Timeout
        );
    }
}
