use crate::supervisor::resolve_command_in_env;
use ra_proto::AgentInstallResult;
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Install or verify an ACP agent runtime in user space (`~/.local/share/remote-agents/agents/`).
pub async fn install_agent_on_host(
    agent_id: &str,
    command: &str,
    npm_package: Option<&str>,
    binary_url: Option<&str>,
    expected_sha256: Option<&str>,
    probed_env: &HashMap<String, String>,
) -> AgentInstallResult {
    if let Some(existing) = resolve_command_in_env(command, probed_env) {
        return AgentInstallResult {
            agent_id: agent_id.to_string(),
            installed: true,
            method: "existing".into(),
            resolved_command: Some(existing.display().to_string()),
            message: format!("`{command}` already available in remote PATH"),
        };
    }

    let home = probed_env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let agent_root = home
        .join(".local/share/remote-agents/agents")
        .join(agent_id);
    let _ = ra_config::ensure_private_dir(&agent_root);

    let local_bin = agent_root.join(command);
    if local_bin.is_file() {
        return AgentInstallResult {
            agent_id: agent_id.to_string(),
            installed: true,
            method: "local-agent-bin".into(),
            resolved_command: Some(local_bin.display().to_string()),
            message: format!("already installed at {}", local_bin.display()),
        };
    }

    if let Some(url) = binary_url {
        if !url.starts_with("https://") {
            return AgentInstallResult {
                agent_id: agent_id.to_string(),
                installed: false,
                method: "binary".into(),
                resolved_command: None,
                message: "refusing non-HTTPS binary URL".into(),
            };
        }
        return install_binary_from_url(agent_id, command, url, expected_sha256, &agent_root).await;
    }

    if let Some(pkg) = npm_package {
        return install_npm_package(agent_id, pkg, &agent_root, probed_env).await;
    }

    AgentInstallResult {
        agent_id: agent_id.to_string(),
        installed: false,
        method: "manual".into(),
        resolved_command: None,
        message: format!(
            "command `{command}` not found in PATH and no npm/binary installer metadata is configured"
        ),
    }
}

async fn install_binary_from_url(
    agent_id: &str,
    command: &str,
    url: &str,
    expected_sha256: Option<&str>,
    agent_root: &Path,
) -> AgentInstallResult {
    let target = agent_root.join(command);
    let tmp = agent_root.join(format!(".tmp-{command}"));

    let out = Command::new("curl")
        .args(["-fsSL", url, "-o"])
        .arg(&tmp)
        .output()
        .await;
    match out {
        Ok(res) if res.status.success() => {}
        Ok(res) => {
            let _ = tokio::fs::remove_file(&tmp).await;
            return AgentInstallResult {
                agent_id: agent_id.to_string(),
                installed: false,
                method: "binary".into(),
                resolved_command: None,
                message: format!(
                    "curl download failed: {}",
                    String::from_utf8_lossy(&res.stderr).trim()
                ),
            };
        }
        Err(err) => {
            return AgentInstallResult {
                agent_id: agent_id.to_string(),
                installed: false,
                method: "binary".into(),
                resolved_command: None,
                message: format!("failed running curl: {err}"),
            };
        }
    }

    let Ok(bytes) = tokio::fs::read(&tmp).await else {
        let _ = tokio::fs::remove_file(&tmp).await;
        return AgentInstallResult {
            agent_id: agent_id.to_string(),
            installed: false,
            method: "binary".into(),
            resolved_command: None,
            message: "failed reading downloaded binary".into(),
        };
    };

    if let Some(expected) = expected_sha256 {
        let raw = Sha256::digest(&bytes);
        let got: String = raw.iter().map(|b| format!("{b:02x}")).collect();
        if !got.eq_ignore_ascii_case(expected.trim()) {
            let _ = tokio::fs::remove_file(&tmp).await;
            return AgentInstallResult {
                agent_id: agent_id.to_string(),
                installed: false,
                method: "binary".into(),
                resolved_command: None,
                message: format!("sha256 mismatch: expected {expected}, got {got}"),
            };
        }
    }

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o700));
    }

    if let Err(err) = tokio::fs::rename(&tmp, &target).await {
        let _ = tokio::fs::remove_file(&tmp).await;
        return AgentInstallResult {
            agent_id: agent_id.to_string(),
            installed: false,
            method: "binary".into(),
            resolved_command: None,
            message: format!("failed activating installed binary: {err}"),
        };
    }

    AgentInstallResult {
        agent_id: agent_id.to_string(),
        installed: true,
        method: "binary".into(),
        resolved_command: Some(target.display().to_string()),
        message: format!("installed binary to {}", target.display()),
    }
}

async fn install_npm_package(
    agent_id: &str,
    pkg: &str,
    agent_root: &Path,
    probed_env: &HashMap<String, String>,
) -> AgentInstallResult {
    let Some(npm_bin) = resolve_command_in_env("npm", probed_env) else {
        return AgentInstallResult {
            agent_id: agent_id.to_string(),
            installed: false,
            method: "npm".into(),
            resolved_command: None,
            message: "npm not found in remote PATH; install Node.js >= 22 first".into(),
        };
    };

    let mut cmd = Command::new(&npm_bin);
    cmd.args(["install", "--no-audit", "--no-fund", "--prefix"])
        .arg(agent_root)
        .arg(pkg);
    if let Some(path_var) = probed_env.get("PATH") {
        cmd.env("PATH", path_var);
    }

    match cmd.output().await {
        Ok(out) if out.status.success() => {
            let bin_dir = agent_root.join("node_modules/.bin");
            AgentInstallResult {
                agent_id: agent_id.to_string(),
                installed: true,
                method: "npm".into(),
                resolved_command: Some(bin_dir.display().to_string()),
                message: format!("installed {pkg} into {}", agent_root.display()),
            }
        }
        Ok(out) => AgentInstallResult {
            agent_id: agent_id.to_string(),
            installed: false,
            method: "npm".into(),
            resolved_command: None,
            message: format!(
                "npm install failed: {}",
                String::from_utf8_lossy(&out.stderr).trim()
            ),
        },
        Err(err) => AgentInstallResult {
            agent_id: agent_id.to_string(),
            installed: false,
            method: "npm".into(),
            resolved_command: None,
            message: format!("failed running npm: {err}"),
        },
    }
}
