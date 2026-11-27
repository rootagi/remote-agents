use crate::workspace::is_within_roots;
use ra_proto::{WireError, WireErrorCode, WorktreeEntry, WorktreeSpec};
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use tokio::process::Command;
use uuid::Uuid;

/// Outcome of creating an isolated Git worktree for a remote session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CreatedWorktree {
    pub worktree_path: String,
    pub branch: String,
    pub head_commit: String,
}

/// Manages isolated per-session Git worktrees strictly rooted inside `worktrees_root`.
#[derive(Debug, Clone)]
pub struct WorktreeManager {
    worktrees_root: PathBuf,
}

impl WorktreeManager {
    /// Create a manager rooted at `worktrees_root` (typically `~/.local/share/remote-agents/worktrees`).
    #[must_use]
    pub fn new(worktrees_root: PathBuf) -> Self {
        Self { worktrees_root }
    }

    /// Compute the deterministic 12-hex-char repository hash directory segment.
    #[must_use]
    pub fn repo_hash(repo_root: &Path) -> String {
        let digest = Sha256::digest(repo_root.to_string_lossy().as_bytes());
        digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
    }

    /// Validate a worktree directory name against traversal, slashes, whitespace, and leading `-`.
    pub fn validate_worktree_name(name: &str) -> Result<String, WireError> {
        let trimmed = name.trim();
        if trimmed.is_empty()
            || trimmed == "."
            || trimmed == ".."
            || trimmed.starts_with('.')
            || trimmed.starts_with('-')
            || trimmed.contains("..")
            || trimmed.contains('/')
            || trimmed.contains('\\')
            || trimmed.contains('\0')
            || !trimmed
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        {
            return Err(WireError::new(
                WireErrorCode::InvalidRequest,
                format!("invalid worktree name `{name}`"),
            ));
        }
        Ok(trimmed.to_string())
    }

    /// Validate a Git branch name against flag injection, traversal, and illegal ref syntax.
    pub fn validate_branch_name(branch: &str) -> Result<String, WireError> {
        let trimmed = branch.trim();
        if trimmed.is_empty()
            || trimmed == "@"
            || trimmed.starts_with('-')
            || trimmed.starts_with('/')
            || trimmed.ends_with('/')
            || trimmed.ends_with('.')
            || trimmed.ends_with(".lock")
            || trimmed.contains("..")
            || trimmed.contains("@{")
            || trimmed.contains("//")
            || trimmed.contains('\\')
            || trimmed.chars().any(|c| {
                c.is_whitespace()
                    || c.is_control()
                    || matches!(c, '~' | '^' | ':' | '?' | '*' | '[')
            })
        {
            return Err(WireError::new(
                WireErrorCode::InvalidRequest,
                format!("invalid git branch name `{branch}`"),
            ));
        }
        Ok(trimmed.to_string())
    }

    /// Create an isolated Git worktree inside `<worktrees_root>/<repo_hash>/<name>`.
    pub async fn create_worktree(
        &self,
        repo_path: &str,
        spec: WorktreeSpec,
    ) -> Result<CreatedWorktree, WireError> {
        let repo_root = resolve_git_toplevel(repo_path).await?;
        let wt_name = match spec.name {
            Some(ref n) => Self::validate_worktree_name(n)?,
            None => format!("wt-{}", &Uuid::new_v4().simple().to_string()[..8]),
        };

        let parent_dir = self.worktrees_root.join(Self::repo_hash(&repo_root));
        ra_config::ensure_private_dir(&parent_dir)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let target = parent_dir.join(&wt_name);
        if !is_within_roots(&target, std::slice::from_ref(&self.worktrees_root)) {
            return Err(WireError::new(
                WireErrorCode::WorkspaceBoundaryViolation,
                "worktree target escapes worktrees root",
            ));
        }
        if target.exists() {
            return Err(WireError::new(
                WireErrorCode::Conflict,
                format!("worktree path already exists: {}", target.display()),
            ));
        }

        let mut cmd = Command::new("git");
        cmd.arg("-C").arg(&repo_root).arg("worktree").arg("add");

        match (spec.branch.as_deref(), spec.create_branch) {
            (Some(b), true) => {
                let valid = Self::validate_branch_name(b)?;
                cmd.arg("-b").arg(valid).arg(&target);
            }
            (Some(b), false) => {
                let valid = Self::validate_branch_name(b)?;
                cmd.arg(&target).arg(valid);
            }
            (None, true) => {
                let auto_branch = format!("ra/{wt_name}");
                cmd.arg("-b").arg(auto_branch).arg(&target);
            }
            (None, false) => {
                cmd.arg("--detach").arg(&target).arg("HEAD");
            }
        }

        let out = cmd.output().await.map_err(|e| {
            WireError::new(WireErrorCode::Internal, format!("git spawn failed: {e}"))
        })?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(WireError::new(
                WireErrorCode::InvalidRequest,
                format!("git worktree add failed: {stderr}"),
            ));
        }

        let canonical_target = std::fs::canonicalize(&target).unwrap_or(target);
        let head_commit = git_stdout(&canonical_target, &["rev-parse", "HEAD"])
            .await
            .unwrap_or_else(|| "HEAD".into());
        let branch = git_stdout(&canonical_target, &["rev-parse", "--abbrev-ref", "HEAD"])
            .await
            .unwrap_or_else(|| "HEAD".into());

        // Copy uncommitted `.remote-agents.toml` if present in source repo and missing in worktree.
        let src_cfg = repo_root.join(".remote-agents.toml");
        let dst_cfg = canonical_target.join(".remote-agents.toml");
        if src_cfg.is_file() && !dst_cfg.exists() {
            let _ = tokio::fs::copy(&src_cfg, &dst_cfg).await;
        }

        Ok(CreatedWorktree {
            worktree_path: canonical_target.display().to_string(),
            branch,
            head_commit,
        })
    }

    /// List all worktrees belonging to the Git repository containing `repo_path`.
    pub async fn list_worktrees(&self, repo_path: &str) -> Result<Vec<WorktreeEntry>, WireError> {
        let repo_root = resolve_git_toplevel(repo_path).await?;
        let out = Command::new("git")
            .arg("-C")
            .arg(&repo_root)
            .args(["worktree", "list", "--porcelain"])
            .output()
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, format!("git failed: {e}")))?;

        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(WireError::new(
                WireErrorCode::InvalidRequest,
                format!("git worktree list failed: {stderr}"),
            ));
        }

        Ok(parse_worktree_list_porcelain(&String::from_utf8_lossy(
            &out.stdout,
        )))
    }

    /// Remove an isolated worktree strictly located inside `worktrees_root` and prune metadata.
    pub async fn remove_worktree(&self, worktree_path: &str, force: bool) -> Result<(), WireError> {
        let raw = PathBuf::from(worktree_path);
        let canonical = std::fs::canonicalize(&raw).unwrap_or(raw);
        let root_canon = std::fs::canonicalize(&self.worktrees_root)
            .unwrap_or_else(|_| self.worktrees_root.clone());

        if !is_within_roots(&canonical, std::slice::from_ref(&root_canon)) {
            return Err(WireError::new(
                WireErrorCode::WorkspaceBoundaryViolation,
                format!(
                    "refusing to remove worktree outside managed root `{}`",
                    root_canon.display()
                ),
            ));
        }
        if !canonical.exists() {
            return Err(WireError::new(
                WireErrorCode::WorkspaceMissing,
                format!("worktree does not exist: {}", canonical.display()),
            ));
        }

        let common_git = git_stdout(&canonical, &["rev-parse", "--git-common-dir"])
            .await
            .map(PathBuf::from);

        let mut cmd = Command::new("git");
        if let Some(ref git_dir) = common_git {
            cmd.arg("--git-dir").arg(git_dir);
        } else {
            cmd.arg("-C").arg(&canonical);
        }
        cmd.arg("worktree").arg("remove");
        if force {
            cmd.arg("--force");
        }
        cmd.arg(&canonical);

        let out = cmd
            .output()
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, format!("git failed: {e}")))?;
        if !out.status.success() {
            let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
            return Err(WireError::new(
                WireErrorCode::Conflict,
                format!("git worktree remove failed: {stderr}"),
            ));
        }

        if let Some(git_dir) = common_git {
            let _ = Command::new("git")
                .arg("--git-dir")
                .arg(git_dir)
                .args(["worktree", "prune"])
                .output()
                .await;
        }
        Ok(())
    }
}

/// Parse `git worktree list --porcelain` blocks into structured `WorktreeEntry` records.
#[must_use]
pub fn parse_worktree_list_porcelain(stdout: &str) -> Vec<WorktreeEntry> {
    let mut entries = Vec::new();
    let mut path: Option<String> = None;
    let mut head = String::new();
    let mut branch: Option<String> = None;
    let mut locked = false;

    for line in stdout.lines().chain(std::iter::once("")) {
        let line = line.trim();
        if line.is_empty() {
            if let Some(p) = path.take() {
                entries.push(WorktreeEntry {
                    path: p,
                    branch: branch.take(),
                    head: std::mem::take(&mut head),
                    locked,
                });
                locked = false;
            }
            continue;
        }
        if let Some(rest) = line.strip_prefix("worktree ") {
            path = Some(rest.to_string());
        } else if let Some(rest) = line.strip_prefix("HEAD ") {
            head = rest.to_string();
        } else if let Some(rest) = line.strip_prefix("branch ") {
            let clean = rest.strip_prefix("refs/heads/").unwrap_or(rest);
            branch = Some(clean.to_string());
        } else if line == "detached" {
            branch = None;
        } else if line == "locked" || line.starts_with("locked ") {
            locked = true;
        }
    }

    entries
}

async fn resolve_git_toplevel(repo_path: &str) -> Result<PathBuf, WireError> {
    let expanded = if let Some(rest) = repo_path.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
    {
        home.join(rest)
    } else {
        PathBuf::from(repo_path)
    };
    let canonical = std::fs::canonicalize(&expanded).map_err(|_| {
        WireError::new(
            WireErrorCode::WorkspaceMissing,
            format!("repository path does not exist: {repo_path}"),
        )
    })?;
    let out = Command::new("git")
        .arg("-C")
        .arg(&canonical)
        .args(["rev-parse", "--show-toplevel"])
        .output()
        .await
        .map_err(|e| WireError::new(WireErrorCode::Internal, format!("git failed: {e}")))?;
    if !out.status.success() {
        return Err(WireError::new(
            WireErrorCode::InvalidRequest,
            format!("not a git repository: {}", canonical.display()),
        ));
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_string();
    Ok(std::fs::canonicalize(&root).unwrap_or_else(|_| PathBuf::from(root)))
}

async fn git_stdout(dir: &Path, args: &[&str]) -> Option<String> {
    Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .await
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
}
