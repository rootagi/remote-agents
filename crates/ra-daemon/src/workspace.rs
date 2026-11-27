use ra_config::ProjectConfig;
use ra_proto::WorkspaceInfo;
use std::path::{Component, Path, PathBuf};
use tokio::process::Command;

#[derive(Default)]
struct GitInspection {
    root: Option<String>,
    branch: Option<String>,
    dirty: Option<bool>,
    ahead: Option<u32>,
    behind: Option<u32>,
    changed_files: Option<u32>,
}

/// Expand leading `~` and inspect workspace existence, `.remote-agents.toml`, permissions, and Git metadata.
pub async fn inspect_workspace(requested: &str) -> WorkspaceInfo {
    let expanded = expand_tilde(requested);
    let exists = tokio::fs::try_exists(&expanded).await.unwrap_or(false);
    let canonical = tokio::fs::canonicalize(&expanded)
        .await
        .unwrap_or_else(|_| expanded.clone());

    let meta = tokio::fs::metadata(&canonical).await.ok();
    let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
    let (readable, writable) = if is_dir {
        let r = tokio::fs::read_dir(&canonical).await.is_ok();
        let w = probe_dir_writable(&canonical).await;
        (r, w)
    } else {
        (false, false)
    };

    let git = if is_dir {
        inspect_git(&canonical).await
    } else {
        GitInspection::default()
    };

    let project_cfg = if is_dir {
        ProjectConfig::load_in_dir(&canonical).ok().flatten()
    } else {
        None
    };

    let (preferred_agent, additional_directories, allow_read_outside_workspace) = match project_cfg
    {
        Some(cfg) => {
            let resolved_dirs = cfg
                .additional_directories
                .iter()
                .filter_map(|raw| resolve_additional_dir(&canonical, raw))
                .collect();
            (
                cfg.preferred_agent,
                resolved_dirs,
                cfg.allow_read_outside_workspace,
            )
        }
        None => (None, Vec::new(), false),
    };

    WorkspaceInfo {
        requested_path: requested.to_string(),
        canonical_path: canonical.display().to_string(),
        exists,
        is_dir,
        readable,
        writable,
        git_root: git.root,
        git_branch: git.branch,
        git_dirty: git.dirty,
        git_ahead: git.ahead,
        git_behind: git.behind,
        git_changed_files: git.changed_files,
        preferred_agent,
        additional_directories,
        allow_read_outside_workspace,
    }
}

/// Check whether `candidate` stays strictly within `roots` after symlink-aware canonicalization.
#[must_use]
pub fn is_within_roots(candidate: &Path, roots: &[PathBuf]) -> bool {
    let norm_candidate = resolve_path_with_symlinks(candidate);
    if norm_candidate.as_os_str().is_empty() {
        return false;
    }
    roots
        .iter()
        .any(|root| norm_candidate.starts_with(resolve_path_with_symlinks(root)))
}

fn resolve_path_with_symlinks(path: &Path) -> PathBuf {
    let normalized = normalize_components(path);
    if let Ok(canon) = std::fs::canonicalize(&normalized) {
        return canon;
    }
    let mut tail: Vec<std::ffi::OsString> = Vec::new();
    let mut cursor = normalized.as_path();
    while let Some(parent) = cursor.parent() {
        if let Some(name) = cursor.file_name() {
            tail.push(name.to_os_string());
        }
        if parent.exists() {
            let mut base = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
            for seg in tail.into_iter().rev() {
                base.push(seg);
            }
            return base;
        }
        cursor = parent;
    }
    normalized
}

fn resolve_additional_dir(base: &Path, raw: &str) -> Option<String> {
    let candidate = if Path::new(raw).is_absolute() {
        PathBuf::from(raw)
    } else {
        base.join(raw)
    };
    let canonical = std::fs::canonicalize(&candidate).ok()?;
    canonical.is_dir().then(|| canonical.display().to_string())
}

fn expand_tilde(raw: &str) -> PathBuf {
    if raw == "~" {
        return home_dir();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home_dir().join(rest);
    }
    PathBuf::from(raw)
}

fn home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

async fn probe_dir_writable(dir: &Path) -> bool {
    let probe = dir.join(format!(".ra-write-probe-{}", std::process::id()));
    match tokio::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&probe)
        .await
    {
        Ok(_) => {
            let _ = tokio::fs::remove_file(&probe).await;
            true
        }
        Err(_) => false,
    }
}

async fn inspect_git(dir: &Path) -> GitInspection {
    let root_out = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(dir)
        .output()
        .await
        .ok();
    let Some(root) = root_out.filter(|o| o.status.success()) else {
        return GitInspection::default();
    };
    let root = Some(String::from_utf8_lossy(&root.stdout).trim().to_string());

    let branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(dir)
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

    let porcelain = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(dir)
        .output()
        .await
        .ok()
        .filter(|o| o.status.success());

    let (dirty, changed_files) = match porcelain {
        Some(out) => {
            let text = String::from_utf8_lossy(&out.stdout);
            let count = text.lines().filter(|l| !l.trim().is_empty()).count() as u32;
            (Some(count > 0), Some(count))
        }
        None => (None, None),
    };

    let (ahead, behind) = Command::new("git")
        .args(["rev-list", "--left-right", "--count", "@{u}...HEAD"])
        .current_dir(dir)
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .and_then(|o| {
            let txt = String::from_utf8_lossy(&o.stdout);
            let mut parts = txt.split_whitespace();
            let behind = parts.next()?.parse::<u32>().ok()?;
            let ahead = parts.next()?.parse::<u32>().ok()?;
            Some((Some(ahead), Some(behind)))
        })
        .unwrap_or((None, None));

    GitInspection {
        root,
        branch,
        dirty,
        ahead,
        behind,
        changed_files,
    }
}

fn normalize_components(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn rejects_parent_traversal_outside_root() {
        let roots = vec![PathBuf::from("/home/alice/projects/eva")];
        assert!(is_within_roots(
            Path::new("/home/alice/projects/eva/src/main.rs"),
            &roots
        ));
        assert!(!is_within_roots(
            Path::new("/home/alice/projects/eva/../../.ssh/id_ed25519"),
            &roots
        ));
    }

    #[tokio::test]
    async fn loads_project_config_and_additional_dirs() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("app");
        let shared = dir.path().join("shared");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::create_dir_all(&shared).unwrap();
        std::fs::write(
            ws.join(".remote-agents.toml"),
            "version = 1\npreferred_agent = \"codex\"\nadditional_directories = [\"../shared\"]\n",
        )
        .unwrap();

        let info = inspect_workspace(&ws.display().to_string()).await;
        assert_eq!(info.preferred_agent.as_deref(), Some("codex"));
        assert_eq!(info.additional_directories.len(), 1);
        assert!(info.additional_directories[0].ends_with("shared"));
    }
}
