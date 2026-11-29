use crate::transport::{SshBridgeProcess, SshEndpoint, SshError, SshTransport};
use flate2::Compression;
use flate2::write::GzEncoder;
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::{Path, PathBuf};
use thiserror::Error;
use tracing::{debug, info, warn};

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
    pub restarted_daemon: bool,
    pub stale_running_sessions: Option<usize>,
    pub daemon_version: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct RemoteRunningState {
    active_sessions: usize,
    running_sha: Option<String>,
    exe_mismatch: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProbeSummary {
    arch: String,
    version_line: String,
    remote_sha: Option<String>,
    running: Option<RemoteRunningState>,
    has_gzip: bool,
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
        let probe_cmd = "sh -c 'uname -sm; \
            bin=\"$HOME/.local/share/remote-agents/bin/remote-agentsd\"; \
            \"$bin\" --version 2>/dev/null || echo MISSING; \
            if [ -f \"$bin\" ]; then \
                if command -v sha256sum >/dev/null 2>&1; then sha256sum \"$bin\" | cut -d\" \" -f1; \
                elif command -v shasum >/dev/null 2>&1; then shasum -a 256 \"$bin\" | cut -d\" \" -f1; \
                else echo NOHASH; fi; \
            else echo MISSING; fi; \
            status_out=$(\"$bin\" status 2>/dev/null || true); \
            if [ -n \"$status_out\" ]; then \
                flat=$(printf \"%s\" \"$status_out\" | tr -d \"\\n\"); \
                pid=$(printf \"%s\" \"$flat\" | sed -n \"s/.*\\\"pid\\\"[[:space:]]*:[[:space:]]*\\([0-9]*\\).*/\\1/p\"); \
                active=$(printf \"%s\" \"$flat\" | sed -n \"s/.*\\\"active_sessions\\\"[[:space:]]*:[[:space:]]*\\([0-9]*\\).*/\\1/p\"); \
                run_sha=$(printf \"%s\" \"$flat\" | sed -n \"s/.*\\\"binary_sha256\\\"[[:space:]]*:[[:space:]]*\\\"\\([0-9a-f]*\\)\\\".*/\\1/p\"); \
                exe_link=$(readlink \"/proc/$pid/exe\" 2>/dev/null || true); \
                bin_real=$(readlink -f \"$bin\" 2>/dev/null || true); \
                stale=0; \
                if [ -n \"$exe_link\" ] && [ -n \"$bin_real\" ] && [ \"$exe_link\" != \"$bin_real\" ]; then stale=1; fi; \
                echo \"RUNNING ${active:-0} ${run_sha:-NONE} $stale\"; \
            else echo STOPPED; fi; \
            if command -v gzip >/dev/null 2>&1; then echo GZIP; else echo NOGZIP; fi'";
        let probe = self
            .transport
            .exec_capture(endpoint.clone(), probe_cmd, None)
            .await?;

        let stdout = String::from_utf8_lossy(&probe.stdout);
        let summary = parse_probe_output(&stdout)?;
        let expected_version = format!("remote-agentsd {DAEMON_VERSION}");

        // Read & hash local daemon binary if available so SHA-256 drift triggers auto-upgrade.
        let local_binary = match find_local_daemon_binary(&summary.arch) {
            Some(path) => {
                let bytes = tokio::fs::read(&path).await.map_err(|source| {
                    BootstrapError::ReadLocalBinary {
                        path: path.display().to_string(),
                        source,
                    }
                })?;
                let digest = sha256_hex(&bytes);
                Some((bytes, digest))
            }
            None => None,
        };
        let local_sha = local_binary.as_ref().map(|(_, d)| d.as_str());

        let needs_upload = if summary.version_line != expected_version {
            true
        } else if let Some(remote_sha) = summary.remote_sha.as_deref() {
            if remote_sha == "MISSING" {
                true
            } else if is_sha256_hex(remote_sha) {
                local_sha.is_some_and(|expected_sha| expected_sha != remote_sha)
            } else {
                false
            }
        } else {
            false
        };

        let uploaded_daemon = if needs_upload {
            let (bytes, digest) = local_binary
                .as_ref()
                .ok_or(BootstrapError::MissingLocalDaemonBinary)?;
            info!(
                arch = %summary.arch,
                found_version = %summary.version_line,
                found_sha = ?summary.remote_sha,
                expected_sha = %digest,
                "bootstrapping remote-agentsd"
            );
            self.upload_daemon_bytes(&endpoint, bytes, digest, summary.has_gzip)
                .await?;
            true
        } else {
            debug!("remote-agentsd already up to date");
            false
        };

        // Detect whether an already-running daemon PID is older than the on-disk binary.
        let (restart_running, stale_running_sessions) = if let Some(running) = &summary.running {
            let running_stale = uploaded_daemon
                || running.exe_mismatch
                || local_sha.is_some_and(|expected_sha| {
                    running.running_sha.as_deref() != Some(expected_sha)
                });
            if running_stale {
                if running.active_sessions == 0 {
                    info!(
                        arch = %summary.arch,
                        "restarting stale idle remote-agentsd process"
                    );
                    (true, None)
                } else {
                    warn!(
                        active_sessions = running.active_sessions,
                        "remote-agentsd binary updated on disk, but running daemon has active sessions; skipping automatic restart"
                    );
                    (false, Some(running.active_sessions))
                }
            } else {
                (false, None)
            }
        } else {
            (false, None)
        };

        self.ensure_running(&endpoint, prefer_systemd_user, restart_running)
            .await?;

        let bridge_cmd =
            "sh -c 'exec \"$HOME/.local/share/remote-agents/bin/remote-agentsd\" stdio-bridge'";
        let bridge = self.transport.spawn_piped(endpoint, bridge_cmd).await?;

        Ok((
            BootstrapOutcome {
                remote_arch: summary.arch,
                uploaded_daemon,
                restarted_daemon: restart_running,
                stale_running_sessions,
                daemon_version: DAEMON_VERSION.to_string(),
            },
            bridge,
        ))
    }

    async fn upload_daemon_bytes(
        &self,
        endpoint: &SshEndpoint<'_>,
        bytes: &[u8],
        digest: &str,
        remote_has_gzip: bool,
    ) -> Result<(), BootstrapError> {
        let short_sha = &digest[..digest.len().min(12)];
        let compressed = if remote_has_gzip {
            let mut enc = GzEncoder::new(Vec::new(), Compression::fast());
            if enc.write_all(bytes).is_ok() {
                enc.finish().ok().filter(|gz| gz.len() < bytes.len())
            } else {
                None
            }
        } else {
            None
        };
        let (payload, unpack_cmd): (&[u8], &str) = match compressed.as_deref() {
            Some(gz) => {
                debug!(
                    raw_bytes = bytes.len(),
                    gzip_bytes = gz.len(),
                    "compressing remote-agentsd upload with gzip"
                );
                (gz, "gzip -dc > \"$tmp\"")
            }
            None => (bytes, "cat > \"$tmp\""),
        };
        let remote_cmd = format!(
            "sh -ec 'umask 077; \
             mkdir -p \"$HOME/.local/share/remote-agents/bin\" \"$HOME/.local/share/remote-agents/tmp\"; \
             tmp=$(mktemp \"$HOME/.local/share/remote-agents/tmp/daemon.XXXXXX\"); \
             {unpack_cmd}; \
             if command -v sha256sum >/dev/null 2>&1; then got=$(sha256sum \"$tmp\" | cut -d\" \" -f1); \
             elif command -v shasum >/dev/null 2>&1; then got=$(shasum -a 256 \"$tmp\" | cut -d\" \" -f1); \
             else echo \"missing sha256 tool\" >&2; rm -f \"$tmp\"; exit 1; fi; \
             if [ \"$got\" != \"{digest}\" ]; then echo \"sha256 mismatch\" >&2; rm -f \"$tmp\"; exit 1; fi; \
             chmod 0700 \"$tmp\"; \
             target=\"$HOME/.local/share/remote-agents/bin/remote-agentsd-{DAEMON_VERSION}-{short_sha}\"; \
             mv -f \"$tmp\" \"$target\"; \
             ln -sfn \"$target\" \"$HOME/.local/share/remote-agents/bin/remote-agentsd\"'"
        );

        let res = self
            .transport
            .exec_capture(endpoint.clone(), &remote_cmd, Some(payload))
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
        restart_running: bool,
    ) -> Result<(), BootstrapError> {
        let systemd_flag = if prefer_systemd_user { "1" } else { "0" };
        let restart_block = if restart_running {
            "\"$bin\" stop >/dev/null 2>&1 || true; \
             i=0; while [ \"$i\" -lt 30 ]; do \
               if ! \"$bin\" status >/dev/null 2>&1; then break; fi; \
               sleep 0.1; i=$((i + 1)); \
             done; "
        } else {
            "if \"$bin\" status >/dev/null 2>&1; then exit 0; fi; "
        };
        let cmd = format!(
            "sh -ec 'bin=\"$HOME/.local/share/remote-agents/bin/remote-agentsd\"; \
             {restart_block}\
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

fn sha256_hex(bytes: &[u8]) -> String {
    let raw_digest = Sha256::digest(bytes);
    raw_digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn is_sha256_hex(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

fn parse_probe_output(stdout: &str) -> Result<ProbeSummary, BootstrapError> {
    let mut lines = stdout.lines();
    let platform = lines.next().unwrap_or_default().trim().to_string();
    let arch = parse_linux_arch(&platform)?;
    let version_line = lines.next().unwrap_or("MISSING").trim().to_string();
    let remote_sha = lines
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);
    let running = lines.next().and_then(|line| {
        let mut parts = line.split_whitespace();
        if parts.next()? != "RUNNING" {
            return None;
        }
        let active_sessions = parts.next()?.parse::<usize>().ok()?;
        let run_sha = parts
            .next()
            .filter(|s| *s != "NONE" && is_sha256_hex(s))
            .map(str::to_string);
        let exe_mismatch = parts.next().is_some_and(|v| v == "1");
        Some(RemoteRunningState {
            active_sessions,
            running_sha: run_sha,
            exe_mismatch,
        })
    });
    let has_gzip = lines.next().is_some_and(|line| line.trim() == "GZIP");
    Ok(ProbeSummary {
        arch,
        version_line,
        remote_sha,
        running,
        has_gzip,
    })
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

fn host_linux_arch() -> Option<&'static str> {
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    {
        Some("x86_64")
    }
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    {
        Some("aarch64")
    }
    #[cfg(not(all(
        target_os = "linux",
        any(target_arch = "x86_64", target_arch = "aarch64")
    )))]
    {
        None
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

    let exe_dir = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf));
    let cwd = std::env::current_dir().ok();
    find_local_daemon_binary_from(arch, exe_dir.as_deref(), cwd.as_deref())
}

/// Locate a local `remote-agentsd` binary for `arch` given an explicit executable directory and working directory.
#[must_use]
pub fn find_local_daemon_binary_from(
    arch: &str,
    exe_dir: Option<&Path>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    let host_matches = host_linux_arch() == Some(arch);
    let named_daemon = format!("remote-agentsd-linux-{arch}");
    let musl_triple = format!("{arch}-unknown-linux-musl");
    let mut candidates = Vec::new();
    let mut prefer_debug = false;

    if let Some(dir) = exe_dir {
        let dir_str = dir.to_string_lossy();
        prefer_debug = dir_str.contains("/debug") || dir_str.contains("\\debug");
        // Release archive & installer layouts:
        //   <prefix>/bin/remote-agents + <prefix>/bin/remote-agentsd-linux-{arch}
        //   <prefix>/bin/remote-agents + <prefix>/share/remote-agents/remote-agentsd-linux-{arch}
        //   <archive>/remote-agents    + <archive>/share/remote-agents/remote-agentsd-linux-{arch}
        candidates.push(dir.join(&named_daemon));
        candidates.push(dir.join("share/remote-agents").join(&named_daemon));
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join("share/remote-agents").join(&named_daemon));
        }
        if host_matches {
            candidates.push(dir.join("remote-agentsd"));
        }
        // If running from target/{debug,release}/deps (e.g. cargo test), check parent profile dir.
        if let Some(parent) = dir.parent() {
            candidates.push(parent.join(&named_daemon));
            if host_matches {
                candidates.push(parent.join("remote-agentsd"));
            }
        }
        // Walk up ancestors for workspace `target/{dist,musl,release,debug}`.
        for ancestor in dir.ancestors().take(6) {
            let target_root = ancestor.join("target");
            candidates.push(target_root.join("dist").join(&named_daemon));
            let profiles = if prefer_debug {
                ["debug", "release"]
            } else {
                ["release", "debug"]
            };
            for profile in profiles {
                candidates.push(
                    target_root
                        .join(&musl_triple)
                        .join(profile)
                        .join("remote-agentsd"),
                );
                let target_dir = target_root.join(profile);
                candidates.push(target_dir.join(&named_daemon));
                if host_matches {
                    candidates.push(target_dir.join("remote-agentsd"));
                }
            }
        }
    }

    if let Some(home) = std::env::var_os("HOME").or_else(|| std::env::var_os("USERPROFILE")) {
        let home_dir = PathBuf::from(home);
        candidates.push(
            home_dir
                .join(".local/share/remote-agents")
                .join(&named_daemon),
        );
        candidates.push(
            home_dir
                .join(".local/share/remote-agents/bin")
                .join(&named_daemon),
        );
    }

    if let Some(cwd) = cwd {
        let target_root = cwd.join("target");
        candidates.push(target_root.join("dist").join(&named_daemon));
        let profiles = if prefer_debug {
            ["debug", "release"]
        } else {
            ["release", "debug"]
        };
        for profile in profiles {
            candidates.push(
                target_root
                    .join(&musl_triple)
                    .join(profile)
                    .join("remote-agentsd"),
            );
            let target_dir = target_root.join(profile);
            candidates.push(target_dir.join(&named_daemon));
            if host_matches {
                candidates.push(target_dir.join("remote-agentsd"));
            }
        }
    }

    candidates.into_iter().find(|p| p.is_file())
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

    #[test]
    fn parses_extended_probe_with_sha_and_running_state() {
        let sha = "a".repeat(64);
        let raw = format!("Linux x86_64\nremote-agentsd 0.1.0\n{sha}\nRUNNING 0 {sha} 0\n");
        let parsed = parse_probe_output(&raw).unwrap();
        assert_eq!(parsed.arch, "x86_64");
        assert_eq!(parsed.remote_sha.as_deref(), Some(sha.as_str()));
        assert_eq!(
            parsed.running,
            Some(RemoteRunningState {
                active_sessions: 0,
                running_sha: Some(sha),
                exe_mismatch: false,
            })
        );
    }
}
