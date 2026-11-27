use crate::supervisor::{build_agent_env, resolve_command_in_env};
use ra_acp::probe_agent_capabilities;
use ra_config::builtin_agents;
use ra_proto::{AcpProtocolPreference, AuthProbeResult};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use tokio::process::Command;

/// Probe Model A provider authentication status on this host without exposing secret values.
pub async fn probe_auth_status(
    agent_id: &str,
    command: &str,
    args: &[String],
    env_allowlist: &[String],
    probed_env: &HashMap<String, String>,
) -> AuthProbeResult {
    let builtin = builtin_agents().into_iter().find(|a| a.id == agent_id);
    let login_hint = builtin
        .as_ref()
        .map(|a| a.auth_hint.clone())
        .unwrap_or_else(|| "Configure provider credentials on the remote host".to_string());
    let login_command = builtin.as_ref().and_then(|a| a.login_command.clone());

    let present_env: Vec<String> = env_allowlist
        .iter()
        .filter(|k| probed_env.get(*k).is_some_and(|v| !v.trim().is_empty()))
        .cloned()
        .collect();

    let home = probed_env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));

    let present_files: Vec<String> = known_credential_paths(agent_id, &home)
        .into_iter()
        .filter(|p| p.exists())
        .map(|p| p.display().to_string())
        .collect();

    let mut methods = Vec::new();
    if let Some(cmd_path) = resolve_command_in_env(command, probed_env) {
        let env = build_agent_env(probed_env, env_allowlist, &[]);
        if let Ok(caps) = probe_agent_capabilities(
            &cmd_path.display().to_string(),
            args,
            &env,
            AcpProtocolPreference::Auto,
        )
        .await
        {
            methods = caps.auth_methods;
        }
    }

    let authenticated = !present_env.is_empty() || !present_files.is_empty();
    let summary = if !present_env.is_empty() {
        format!("authenticated via env ({})", present_env.join(", "))
    } else if !present_files.is_empty() {
        format!("credentials found ({})", present_files.join(", "))
    } else {
        "not authenticated (no allowlisted env key or credential file found)".to_string()
    };

    AuthProbeResult {
        agent_id: agent_id.to_string(),
        authenticated,
        summary,
        methods,
        login_hint,
        login_command,
        needs_tty: true,
    }
}

/// Revoke or remove local user-level credential files for `agent_id`.
pub async fn logout_provider(
    agent_id: &str,
    probed_env: &HashMap<String, String>,
) -> (Vec<String>, String) {
    let home = probed_env
        .get("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"));

    let mut cleared = Vec::new();
    for path in known_credential_paths(agent_id, &home) {
        if path.starts_with(&home) && path.is_file() && tokio::fs::remove_file(&path).await.is_ok()
        {
            cleared.push(path.display().to_string());
        }
    }

    if let Some((bin, args)) = provider_logout_command(agent_id)
        && let Some(cmd_path) = resolve_command_in_env(bin, probed_env)
    {
        let _ = Command::new(cmd_path)
            .args(args)
            .env("HOME", &home)
            .output()
            .await;
    }

    let message = if cleared.is_empty() {
        format!(
            "no managed credential files removed for `{agent_id}`; unset provider env vars if set"
        )
    } else {
        format!(
            "cleared {} credential file(s) for `{agent_id}`",
            cleared.len()
        )
    };
    (cleared, message)
}

fn known_credential_paths(agent_id: &str, home: &Path) -> Vec<PathBuf> {
    match agent_id {
        "codex" => vec![home.join(".codex/auth.json")],
        "claude" => vec![
            home.join(".claude/.credentials.json"),
            home.join(".claude.json"),
        ],
        "gemini" => vec![
            home.join(".gemini/oauth_creds.json"),
            home.join(".config/gcloud/application_default_credentials.json"),
        ],
        "antigravity" => vec![
            home.join(".config/agy/auth.json"),
            home.join(".gemini/antigravity/auth.json"),
        ],
        "opencode" => vec![home.join(".local/share/opencode/auth.json")],
        "goose" => vec![home.join(".config/goose/secrets.yaml")],
        _ => Vec::new(),
    }
}

fn provider_logout_command(agent_id: &str) -> Option<(&'static str, &'static [&'static str])> {
    match agent_id {
        "claude" => Some(("claude", &["auth", "logout"])),
        "codex" => Some(("codex", &["logout"])),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn probes_redacted_env_and_credential_file_without_leaking_secrets() {
        let dir = tempdir().unwrap();
        let codex_dir = dir.path().join(".codex");
        std::fs::create_dir_all(&codex_dir).unwrap();
        std::fs::write(
            codex_dir.join("auth.json"),
            r#"{"token":"sk-secret-value"}"#,
        )
        .unwrap();

        let mut env = HashMap::new();
        env.insert("HOME".into(), dir.path().display().to_string());
        env.insert("OPENAI_API_KEY".into(), "sk-super-secret".into());

        let status = probe_auth_status(
            "codex",
            "missing-codex-bin",
            &[],
            &["OPENAI_API_KEY".into()],
            &env,
        )
        .await;
        assert!(status.authenticated);
        assert!(!status.summary.contains("sk-super-secret"));
        assert!(!status.summary.contains("sk-secret-value"));
        assert!(status.summary.contains("OPENAI_API_KEY"));

        let (cleared, _) = logout_provider("codex", &env).await;
        assert_eq!(cleared.len(), 1);
        assert!(!codex_dir.join("auth.json").exists());
    }
}
