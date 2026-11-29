use ra_config::ProjectConfig;
use ra_proto::{RemoteFileMatch, RemoteGitDiffSummary, RemoteGitFileDiff, WorkspaceInfo};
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

/// Fuzzy-search files inside `workspace_dir`, honoring `.gitignore` when inside a Git repo.
pub async fn search_workspace_files(
    workspace_dir: &str,
    query: &str,
    limit: usize,
) -> Vec<RemoteFileMatch> {
    let root = expand_tilde(workspace_dir);
    let max_results = limit.clamp(1, 200);
    let mut candidates = list_repo_files(&root).await;
    if candidates.is_empty() {
        candidates = walk_workspace_files(&root, 4000);
    }

    let mut scored: Vec<RemoteFileMatch> = if query.trim().is_empty() {
        candidates
            .into_iter()
            .take(max_results)
            .enumerate()
            .map(|(idx, path)| RemoteFileMatch {
                path,
                score: idx as i32,
                indices: None,
            })
            .collect()
    } else {
        candidates
            .into_iter()
            .filter_map(|path| {
                subsequence_match(&path, query).map(|(indices, score)| RemoteFileMatch {
                    path,
                    score,
                    indices: Some(indices),
                })
            })
            .collect()
    };

    scored.sort_by(|a, b| a.score.cmp(&b.score).then_with(|| a.path.cmp(&b.path)));
    scored.truncate(max_results);
    scored
}

async fn list_repo_files(dir: &Path) -> Vec<String> {
    let Ok(out) = Command::new("git")
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .current_dir(dir)
        .output()
        .await
    else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    String::from_utf8_lossy(&out.stdout)
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty())
        .take(10_000)
        .map(str::to_string)
        .collect()
}

fn walk_workspace_files(root: &Path, max_files: usize) -> Vec<String> {
    let mut out = Vec::new();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            if out.len() >= max_files {
                return out;
            }
            let path = entry.path();
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == ".git" || name_str == "node_modules" || name_str == "target" {
                continue;
            }
            if path.is_dir() {
                stack.push(path);
            } else if let Ok(rel) = path.strip_prefix(root) {
                out.push(rel.display().to_string());
            }
        }
    }
    out
}

fn subsequence_match(haystack: &str, needle: &str) -> Option<(Vec<usize>, i32)> {
    let needle_chars: Vec<char> = needle.chars().flat_map(char::to_lowercase).collect();
    if needle_chars.is_empty() {
        return Some((Vec::new(), 0));
    }
    let mut indices = Vec::with_capacity(needle_chars.len());
    let mut n_idx = 0;
    for (h_idx, ch) in haystack.chars().enumerate() {
        for lc in ch.to_lowercase() {
            if n_idx < needle_chars.len() && lc == needle_chars[n_idx] {
                indices.push(h_idx);
                n_idx += 1;
            }
        }
    }
    if n_idx != needle_chars.len() {
        return None;
    }
    let first = *indices.first().unwrap_or(&0) as i32;
    let last = *indices.last().unwrap_or(&0) as i32;
    let span = (last - first + 1) - (needle_chars.len() as i32);
    let mut score = span.max(0);
    if first == 0 {
        score -= 100;
    }
    Some((indices, score))
}

/// Inspect Git branch, changed-file numstats, and unified diffs inside `workspace_dir`.
pub async fn inspect_git_diff(
    workspace_dir: &str,
    path_filter: Option<&str>,
) -> RemoteGitDiffSummary {
    let dir = expand_tilde(workspace_dir);
    let branch = Command::new("git")
        .args(["rev-parse", "--abbrev-ref", "HEAD"])
        .current_dir(&dir)
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string());

    let status_out = Command::new("git")
        .args(["status", "--porcelain"])
        .current_dir(&dir)
        .output()
        .await
        .ok()
        .filter(|o| o.status.success());

    let mut status_map = std::collections::BTreeMap::<String, String>::new();
    if let Some(out) = status_out {
        for line in String::from_utf8_lossy(&out.stdout).lines() {
            if line.len() < 4 {
                continue;
            }
            let st = line[..2].trim().to_string();
            let file = line[3..].trim().trim_matches('"').to_string();
            if let Some(filter) = path_filter
                && !file.contains(filter)
            {
                continue;
            }
            status_map.insert(file, if st.is_empty() { "M".into() } else { st });
        }
    }

    let mut files = Vec::new();
    let mut total_added = 0_u32;
    let mut total_removed = 0_u32;
    const MAX_DIFF_BYTES: usize = 512 * 1024;
    let mut remaining_bytes = MAX_DIFF_BYTES;

    for (file_path, st) in &status_map {
        let unified_diff = if st == "??" {
            let full = dir.join(file_path);
            match tokio::fs::read_to_string(&full).await {
                Ok(content) => {
                    let mut diff = format!("--- /dev/null\n+++ b/{file_path}\n");
                    let lines: Vec<&str> = content.lines().take(200).collect();
                    diff.push_str(&format!("@@ -0,0 +1,{} @@\n", lines.len()));
                    for l in lines {
                        diff.push('+');
                        diff.push_str(l);
                        diff.push('\n');
                    }
                    diff
                }
                Err(_) => String::new(),
            }
        } else {
            Command::new("git")
                .args(["diff", "HEAD", "--", file_path])
                .current_dir(&dir)
                .output()
                .await
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).to_string())
                .unwrap_or_default()
        };

        let mut added = 0_u32;
        let mut removed = 0_u32;
        for l in unified_diff.lines() {
            if l.starts_with('+') && !l.starts_with("+++") {
                added += 1;
            } else if l.starts_with('-') && !l.starts_with("---") {
                removed += 1;
            }
        }
        total_added += added;
        total_removed += removed;

        let capped = if unified_diff.len() > remaining_bytes {
            let mut cut = remaining_bytes;
            while cut > 0 && !unified_diff.is_char_boundary(cut) {
                cut -= 1;
            }
            let mut s = unified_diff[..cut].to_string();
            s.push_str("\n... (diff truncated)\n");
            s
        } else {
            unified_diff
        };
        remaining_bytes = remaining_bytes.saturating_sub(capped.len());

        files.push(RemoteGitFileDiff {
            path: file_path.clone(),
            status: st.clone(),
            added,
            removed,
            unified_diff: capped,
        });
    }

    RemoteGitDiffSummary {
        branch,
        changed_files: files.len() as u32,
        added: total_added,
        removed: total_removed,
        files,
    }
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
