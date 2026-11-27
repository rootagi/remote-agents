use ra_proto::HostEnvStatus;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Capture login-shell environment variables once with a 5-second timeout.
pub async fn probe_login_env() -> HashMap<String, String> {
    let mut base: HashMap<String, String> = std::env::vars().collect();
    if std::env::var_os("REMOTE_AGENTS_SKIP_ENV_PROBE").is_some() {
        return base;
    }
    let shell = base
        .get("SHELL")
        .cloned()
        .unwrap_or_else(|| "/bin/sh".to_string());

    let mut cmd = Command::new(&shell);
    cmd.args(["-l", "-i", "-c", "env -0"]);
    cmd.env("REMOTE_AGENTS_ENV_PROBE", "1");
    cmd.stdin(std::process::Stdio::null());
    cmd.stdout(std::process::Stdio::piped());
    cmd.stderr(std::process::Stdio::null());

    if let Ok(Ok(output)) =
        tokio::time::timeout(std::time::Duration::from_secs(5), cmd.output()).await
        && output.status.success()
    {
        for entry in output.stdout.split(|b| *b == 0) {
            if let Ok(s) = std::str::from_utf8(entry)
                && let Some((k, v)) = s.split_once('=')
                && !k.is_empty()
            {
                base.insert(k.to_string(), v.to_string());
            }
        }
    }

    base
}

/// Resolve an executable name against the probed `PATH`.
#[must_use]
pub fn resolve_command_in_env(command: &str, env_map: &HashMap<String, String>) -> Option<PathBuf> {
    let p = Path::new(command);
    if p.components().count() > 1 {
        return p.is_file().then(|| p.to_path_buf());
    }
    let path_var = env_map.get("PATH")?;
    for dir in std::env::split_paths(path_var) {
        let candidate = dir.join(command);
        if is_executable(&candidate) {
            return Some(candidate);
        }
    }
    None
}

/// Resolve an agent command against `PATH` or `~/.local/share/remote-agents/agents/<agent_id>/`.
#[must_use]
pub fn resolve_agent_command(
    agent_id: &str,
    command: &str,
    env_map: &HashMap<String, String>,
) -> Option<PathBuf> {
    if let Some(found) = resolve_command_in_env(command, env_map) {
        return Some(found);
    }
    if let Some(home) = env_map.get("HOME") {
        let agent_dir = PathBuf::from(home)
            .join(".local/share/remote-agents/agents")
            .join(agent_id);
        for candidate in [
            agent_dir.join(command),
            agent_dir.join("node_modules/.bin").join(command),
        ] {
            if is_executable(&candidate) {
                return Some(candidate);
            }
        }
    }
    None
}

/// Build an isolated child environment list containing base system vars + allowlisted keys.
#[must_use]
pub fn build_agent_env(
    probed: &HashMap<String, String>,
    allowlist: &[String],
    extra: &[(String, String)],
) -> Vec<(String, String)> {
    let mut out = HashMap::new();
    for key in [
        "HOME",
        "USER",
        "LOGNAME",
        "SHELL",
        "PATH",
        "LANG",
        "LC_ALL",
        "TERM",
        "XDG_CONFIG_HOME",
        "XDG_DATA_HOME",
        "XDG_STATE_HOME",
        "XDG_RUNTIME_DIR",
        "DBUS_SESSION_BUS_ADDRESS",
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "NO_PROXY",
        "http_proxy",
        "https_proxy",
        "no_proxy",
        "SSL_CERT_FILE",
    ] {
        if let Some(val) = probed.get(key) {
            out.insert(key.to_string(), val.clone());
        }
    }
    for key in allowlist {
        if let Some(val) = probed.get(key) {
            out.insert(key.clone(), val.clone());
        }
    }
    for (k, v) in extra {
        out.insert(k.clone(), v.clone());
    }
    // Signal remote/headless context so adapters like codex-acp avoid unusable local browser popups.
    out.entry("NO_BROWSER".into()).or_insert_with(|| "1".into());
    out.into_iter().collect()
}

/// Inspect systemd-logind lingering, `KillUserProcesses`, and Node.js availability.
pub async fn inspect_host_env(probed: &HashMap<String, String>) -> HostEnvStatus {
    let shell = probed
        .get("SHELL")
        .cloned()
        .unwrap_or_else(|| "/bin/sh".into());
    let user = probed.get("USER").cloned().unwrap_or_default();

    let linger_enabled = if !user.is_empty() {
        Command::new("loginctl")
            .args(["show-user", &user, "-p", "Linger", "--value"])
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim() == "yes")
    } else {
        None
    };

    let kill_user_processes = tokio::fs::read_to_string("/etc/systemd/logind.conf")
        .await
        .ok()
        .and_then(|raw| {
            raw.lines()
                .filter(|l| !l.trim_start().starts_with('#'))
                .find_map(|l| {
                    l.trim()
                        .strip_prefix("KillUserProcesses=")
                        .map(|v| v.trim() == "yes")
                })
        });

    let node_version = if let Some(node_bin) = resolve_command_in_env("node", probed) {
        Command::new(node_bin)
            .arg("--version")
            .output()
            .await
            .ok()
            .filter(|o| o.status.success())
            .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
    } else {
        None
    };

    HostEnvStatus {
        linger_enabled,
        kill_user_processes,
        node_version,
        shell,
    }
}

fn is_executable(path: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path)
            .map(|m| m.is_file() && (m.permissions().mode() & 0o111) != 0)
            .unwrap_or(false)
    }
    #[cfg(not(unix))]
    {
        path.is_file()
    }
}
