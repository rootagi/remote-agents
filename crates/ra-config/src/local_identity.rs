use crate::agents::canonical_agent_id;
use crate::paths::ensure_private_dir;
use ra_proto::{EphemeralAuthFile, EphemeralEnvVar};
use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};

/// Discovered local credentials for an agent on the main computer.
/// Never prints secret bytes in `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct LocalIdentityBundle {
    pub agent_id: String,
    pub source_summary: String,
    pub files: Vec<EphemeralAuthFile>,
    pub local_sync_targets: BTreeMap<String, PathBuf>,
    pub env: Vec<EphemeralEnvVar>,
}

impl std::fmt::Debug for LocalIdentityBundle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LocalIdentityBundle")
            .field("agent_id", &self.agent_id)
            .field("source_summary", &self.source_summary)
            .field("files", &self.files)
            .field("local_sync_targets", &self.local_sync_targets)
            .field("env", &self.env)
            .finish()
    }
}

impl LocalIdentityBundle {
    /// True if at least one credential file or environment secret was discovered.
    #[must_use]
    pub fn has_credentials(&self) -> bool {
        !self.files.is_empty() || !self.env.is_empty()
    }
}

/// Discover existing local credentials for `agent_id` on the current workstation.
///
/// Supports Linux, Windows, and macOS (including macOS Keychain lookup for Claude Code).
#[must_use]
pub fn discover_local_identity(agent_id: &str) -> Option<LocalIdentityBundle> {
    let home = local_home_dir()?;
    discover_local_identity_with(agent_id, &home, |k| std::env::var(k).ok())
}

/// Deterministic, testable local credential discovery parameterized by `home` and `env_lookup`.
#[must_use]
pub fn discover_local_identity_with<F>(
    agent_id: &str,
    home: &Path,
    env_lookup: F,
) -> Option<LocalIdentityBundle>
where
    F: Fn(&str) -> Option<String>,
{
    let canonical = canonical_agent_id(agent_id);
    let mut files = Vec::new();
    let mut local_sync_targets = BTreeMap::new();
    let mut env = Vec::new();
    let mut sources = Vec::new();

    match canonical {
        "codex" => {
            let codex_home = env_lookup("CODEX_HOME")
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"));
            let auth_path = codex_home.join("auth.json");
            if let Ok(bytes) = std::fs::read(&auth_path)
                && !bytes.is_empty()
            {
                files.push(EphemeralAuthFile {
                    relative_path: "auth.json".into(),
                    bytes,
                });
                local_sync_targets.insert("auth.json".into(), auth_path.clone());
                sources.push(auth_path.display().to_string());
            }
            for key in ["CODEX_API_KEY", "OPENAI_API_KEY"] {
                if let Some(val) = env_lookup(key).filter(|v| !v.trim().is_empty()) {
                    env.push(EphemeralEnvVar {
                        key: key.into(),
                        value: val,
                    });
                    sources.push(format!("env:{key}"));
                }
            }
        }
        "claude" => {
            let claude_dir = env_lookup("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            let creds_path = claude_dir.join(".credentials.json");
            if let Ok(bytes) = std::fs::read(&creds_path)
                && !bytes.is_empty()
            {
                files.push(EphemeralAuthFile {
                    relative_path: ".credentials.json".into(),
                    bytes,
                });
                local_sync_targets.insert(".credentials.json".into(), creds_path.clone());
                sources.push(creds_path.display().to_string());
            } else {
                #[cfg(target_os = "macos")]
                if let Some(bytes) = read_macos_claude_keychain() {
                    files.push(EphemeralAuthFile {
                        relative_path: ".credentials.json".into(),
                        bytes,
                    });
                    sources.push("macos-keychain:Claude Code-credentials".into());
                }
            }
            let legacy_json = home.join(".claude.json");
            if let Ok(bytes) = std::fs::read(&legacy_json)
                && !bytes.is_empty()
            {
                files.push(EphemeralAuthFile {
                    relative_path: ".claude.json".into(),
                    bytes,
                });
                local_sync_targets.insert(".claude.json".into(), legacy_json.clone());
                sources.push(legacy_json.display().to_string());
            }
            for key in [
                "CLAUDE_CODE_OAUTH_TOKEN",
                "ANTHROPIC_AUTH_TOKEN",
                "ANTHROPIC_API_KEY",
            ] {
                if let Some(val) = env_lookup(key).filter(|v| !v.trim().is_empty()) {
                    env.push(EphemeralEnvVar {
                        key: key.into(),
                        value: val,
                    });
                    sources.push(format!("env:{key}"));
                }
            }
        }
        "gemini" => {
            let oauth_path = home.join(".gemini").join("oauth_creds.json");
            if let Ok(bytes) = std::fs::read(&oauth_path)
                && !bytes.is_empty()
            {
                files.push(EphemeralAuthFile {
                    relative_path: "oauth_creds.json".into(),
                    bytes,
                });
                local_sync_targets.insert("oauth_creds.json".into(), oauth_path.clone());
                sources.push(oauth_path.display().to_string());
            }
            for key in ["GEMINI_API_KEY", "GOOGLE_API_KEY"] {
                if let Some(val) = env_lookup(key).filter(|v| !v.trim().is_empty()) {
                    env.push(EphemeralEnvVar {
                        key: key.into(),
                        value: val,
                    });
                    sources.push(format!("env:{key}"));
                }
            }
        }
        "antigravity" => {
            let candidates = [
                ("agy/auth.json", home.join(".config/agy/auth.json")),
                (
                    "gemini/antigravity/auth.json",
                    home.join(".gemini/antigravity/auth.json"),
                ),
            ];
            for (rel, path) in candidates {
                if let Ok(bytes) = std::fs::read(&path)
                    && !bytes.is_empty()
                {
                    files.push(EphemeralAuthFile {
                        relative_path: rel.into(),
                        bytes,
                    });
                    local_sync_targets.insert(rel.into(), path.clone());
                    sources.push(path.display().to_string());
                }
            }
            for key in ["GEMINI_API_KEY", "GOOGLE_GEMINI_BASE_URL"] {
                if let Some(val) = env_lookup(key).filter(|v| !v.trim().is_empty()) {
                    env.push(EphemeralEnvVar {
                        key: key.into(),
                        value: val,
                    });
                    sources.push(format!("env:{key}"));
                }
            }
        }
        "opencode" => {
            let data_home = env_lookup("XDG_DATA_HOME")
                .filter(|v| !v.trim().is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/share"));
            let auth_path = data_home.join("opencode/auth.json");
            if let Ok(bytes) = std::fs::read(&auth_path)
                && !bytes.is_empty()
            {
                files.push(EphemeralAuthFile {
                    relative_path: "opencode/auth.json".into(),
                    bytes,
                });
                local_sync_targets.insert("opencode/auth.json".into(), auth_path.clone());
                sources.push(auth_path.display().to_string());
            }
            for key in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY"] {
                if let Some(val) = env_lookup(key).filter(|v| !v.trim().is_empty()) {
                    env.push(EphemeralEnvVar {
                        key: key.into(),
                        value: val,
                    });
                    sources.push(format!("env:{key}"));
                }
            }
        }
        "goose" => {
            let secrets_path = home.join(".config/goose/secrets.yaml");
            if let Ok(bytes) = std::fs::read(&secrets_path)
                && !bytes.is_empty()
            {
                files.push(EphemeralAuthFile {
                    relative_path: "goose/secrets.yaml".into(),
                    bytes,
                });
                local_sync_targets.insert("goose/secrets.yaml".into(), secrets_path.clone());
                sources.push(secrets_path.display().to_string());
            }
            for key in ["OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GOOGLE_API_KEY"] {
                if let Some(val) = env_lookup(key).filter(|v| !v.trim().is_empty()) {
                    env.push(EphemeralEnvVar {
                        key: key.into(),
                        value: val,
                    });
                    sources.push(format!("env:{key}"));
                }
            }
        }
        _ => {}
    }

    let bundle = LocalIdentityBundle {
        agent_id: canonical.to_string(),
        source_summary: sources.join(", "),
        files,
        local_sync_targets,
        env,
    };
    bundle.has_credentials().then_some(bundle)
}

/// Validate that a credential `relative_path` contains only normal relative path components
/// (no `..`, no root prefix, no NUL bytes).
pub fn validate_ephemeral_rel_path(rel: &str) -> Result<PathBuf, std::io::Error> {
    if rel.is_empty() || rel.contains('\0') {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty or NUL-containing ephemeral credential path",
        ));
    }
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!("ephemeral credential path must be relative: {rel}"),
        ));
    }
    let mut out = PathBuf::new();
    for comp in p.components() {
        match comp {
            Component::Normal(seg) => out.push(seg),
            _ => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidInput,
                    format!("unsafe path component in ephemeral credential path: {rel}"),
                ));
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "empty normalized ephemeral credential path",
        ));
    }
    Ok(out)
}

/// Atomically persist rotated OAuth credentials emitted via `IdentityBundleRefreshed` back onto
/// the main computer's local auth files (`0600`) so single-use refresh tokens stay valid locally.
pub fn apply_refreshed_identity_files(
    agent_id: &str,
    home: &Path,
    files: &[EphemeralAuthFile],
) -> std::io::Result<Vec<PathBuf>> {
    let canonical = canonical_agent_id(agent_id);
    let mut updated = Vec::new();
    for file in files {
        let rel = validate_ephemeral_rel_path(&file.relative_path)?;
        let Some(target) = resolve_local_sync_target(canonical, home, &rel) else {
            continue;
        };
        if let Some(parent) = target.parent() {
            ensure_private_dir(parent)?;
        }
        atomic_write_private(&target, &file.bytes)?;
        updated.push(target);
    }
    Ok(updated)
}

/// Convenience wrapper using the current user's local home directory.
pub fn apply_refreshed_identity_files_default(
    agent_id: &str,
    files: &[EphemeralAuthFile],
) -> std::io::Result<Vec<PathBuf>> {
    let home = local_home_dir().ok_or_else(|| {
        std::io::Error::new(std::io::ErrorKind::NotFound, "could not resolve home dir")
    })?;
    apply_refreshed_identity_files(agent_id, &home, files)
}

fn resolve_local_sync_target(canonical_agent: &str, home: &Path, rel: &Path) -> Option<PathBuf> {
    let rel_str = rel.to_str()?;
    match (canonical_agent, rel_str) {
        ("codex", "auth.json") => {
            let base = std::env::var_os("CODEX_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".codex"));
            Some(base.join("auth.json"))
        }
        ("claude", ".credentials.json") => {
            let base = std::env::var_os("CLAUDE_CONFIG_DIR")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".claude"));
            Some(base.join(".credentials.json"))
        }
        ("claude", ".claude.json") => Some(home.join(".claude.json")),
        ("gemini", "oauth_creds.json") => Some(home.join(".gemini/oauth_creds.json")),
        ("antigravity", "agy/auth.json") => Some(home.join(".config/agy/auth.json")),
        ("antigravity", "gemini/antigravity/auth.json") => {
            Some(home.join(".gemini/antigravity/auth.json"))
        }
        ("opencode", "opencode/auth.json") => {
            let data = std::env::var_os("XDG_DATA_HOME")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
                .unwrap_or_else(|| home.join(".local/share"));
            Some(data.join("opencode/auth.json"))
        }
        ("goose", "goose/secrets.yaml") => Some(home.join(".config/goose/secrets.yaml")),
        _ => None,
    }
}

fn local_home_dir() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .or_else(|| {
            std::env::var_os("USERPROFILE")
                .filter(|v| !v.is_empty())
                .map(PathBuf::from)
        })
}

fn atomic_write_private(target: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let parent = target.parent().unwrap_or_else(|| Path::new("."));
    let file_name = target
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("auth");
    let tmp = parent.join(format!(".{file_name}.ra-sync-{}", std::process::id()));
    #[cfg(unix)]
    {
        use std::io::Write;
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, bytes)?;
    }
    std::fs::rename(&tmp, target)?;
    Ok(())
}

#[cfg(target_os = "macos")]
fn read_macos_claude_keychain() -> Option<Vec<u8>> {
    let out = std::process::Command::new("security")
        .args([
            "find-generic-password",
            "-s",
            "Claude Code-credentials",
            "-w",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let trimmed = String::from_utf8_lossy(&out.stdout).trim().to_string();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.into_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn discovers_mock_codex_and_claude_credentials_and_redacts_debug() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".codex/auth.json"),
            r#"{"refresh_token":"rt-secret-codex-1"}"#,
        )
        .unwrap();

        let codex = discover_local_identity_with("codex", dir.path(), |_| None)
            .expect("should discover codex auth.json");
        assert_eq!(codex.agent_id, "codex");
        assert_eq!(codex.files.len(), 1);
        assert_eq!(codex.files[0].relative_path, "auth.json");
        let dbg = format!("{codex:?}");
        assert!(!dbg.contains("rt-secret-codex-1"));

        std::fs::create_dir_all(dir.path().join(".claude")).unwrap();
        std::fs::write(
            dir.path().join(".claude/.credentials.json"),
            r#"{"claudeAiOauth":{"accessToken":"sk-ant-oat-secret"}}"#,
        )
        .unwrap();
        let claude = discover_local_identity_with("claude", dir.path(), |k| {
            (k == "ANTHROPIC_API_KEY").then(|| "sk-ant-api-secret".into())
        })
        .expect("should discover claude credentials");
        assert_eq!(claude.files[0].relative_path, ".credentials.json");
        assert_eq!(claude.env.len(), 1);
        assert!(!format!("{claude:?}").contains("sk-ant-api-secret"));
    }

    #[test]
    fn syncs_rotated_refresh_token_atomically_and_rejects_traversal() {
        let dir = tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".codex")).unwrap();
        std::fs::write(
            dir.path().join(".codex/auth.json"),
            r#"{"refresh_token":"old"}"#,
        )
        .unwrap();

        let updated = apply_refreshed_identity_files(
            "codex",
            dir.path(),
            &[EphemeralAuthFile {
                relative_path: "auth.json".into(),
                bytes: br#"{"refresh_token":"rotated-new"}"#.to_vec(),
            }],
        )
        .unwrap();
        assert_eq!(updated.len(), 1);
        let content = std::fs::read_to_string(dir.path().join(".codex/auth.json")).unwrap();
        assert!(content.contains("rotated-new"));

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.path().join(".codex/auth.json"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }

        // Reject path traversal
        let err = apply_refreshed_identity_files(
            "codex",
            dir.path(),
            &[EphemeralAuthFile {
                relative_path: "../escape.json".into(),
                bytes: b"bad".to_vec(),
            }],
        );
        assert!(err.is_err());
    }
}
