use crate::worktree::WorktreeManager;
use ra_proto::{
    CheckpointForkResult, CheckpointRestoreResult, CheckpointSummary, RemoteGitDiffSummary,
    RemoteGitFileDiff, WireError, WireErrorCode, WorktreeSpec,
};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use tokio::process::Command;
use tracing::warn;
use uuid::Uuid;

/// Skip snapshotting individual files larger than 10 MiB to keep pre-turn captures sub-second.
pub const MAX_SNAPSHOT_FILE_BYTES: u64 = 10 * 1024 * 1024;

/// Shadow-Git workspace snapshot manager for `/undo`, `/rewind`, and `/fork`.
///
/// Stores isolated bare Git object stores under `<snapshots_root>/<session_id>/git` so the user's
/// real `.git/index`, working tree history, and branches are never touched.
#[derive(Debug, Clone)]
pub struct WorkspaceSnapshotter {
    snapshots_root: PathBuf,
}

impl WorkspaceSnapshotter {
    #[must_use]
    pub fn new(snapshots_root: PathBuf) -> Self {
        Self { snapshots_root }
    }

    fn session_dir(&self, session_id: Uuid) -> PathBuf {
        self.snapshots_root.join(session_id.to_string())
    }

    fn shadow_git_dir(&self, session_id: Uuid) -> PathBuf {
        self.session_dir(session_id).join("git")
    }

    fn shadow_index_path(&self, session_id: Uuid) -> PathBuf {
        self.shadow_git_dir(session_id).join("index")
    }

    async fn ensure_shadow_repo(&self, session_id: Uuid) -> Result<PathBuf, WireError> {
        let git_dir = self.shadow_git_dir(session_id);
        if git_dir.join("HEAD").is_file() {
            return Ok(git_dir);
        }
        ra_config::ensure_private_dir(&git_dir)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let out = Command::new("git")
            .arg("init")
            .arg("--bare")
            .arg("--quiet")
            .arg(&git_dir)
            .output()
            .await
            .map_err(|e| {
                WireError::new(
                    WireErrorCode::Internal,
                    format!("failed running git init for shadow snapshot store: {e}"),
                )
            })?;
        if !out.status.success() {
            return Err(WireError::new(
                WireErrorCode::Internal,
                format!(
                    "shadow git init failed: {}",
                    String::from_utf8_lossy(&out.stderr).trim()
                ),
            ));
        }

        // Disable garbage-collection auto-backgrounding so temp dirs clean up deterministically.
        let _ = Command::new("git")
            .arg("--git-dir")
            .arg(&git_dir)
            .args(["config", "gc.auto", "0"])
            .output()
            .await;

        Ok(git_dir)
    }

    fn git_cmd(git_dir: &Path, work_tree: &Path, index_file: &Path) -> Command {
        let mut cmd = Command::new("git");
        cmd.arg("--git-dir")
            .arg(git_dir)
            .arg("--work-tree")
            .arg(work_tree)
            .env("GIT_DIR", git_dir)
            .env("GIT_WORK_TREE", work_tree)
            .env("GIT_INDEX_FILE", index_file)
            .env("GIT_AUTHOR_NAME", "remote-agents")
            .env("GIT_AUTHOR_EMAIL", "checkpoints@remote-agents.local")
            .env("GIT_COMMITTER_NAME", "remote-agents")
            .env("GIT_COMMITTER_EMAIL", "checkpoints@remote-agents.local")
            .env_remove("GIT_COMMON_DIR")
            .env_remove("GIT_ALTERNATE_OBJECT_DIRECTORIES");
        cmd
    }

    /// Update `<shadow_git_dir>/info/exclude` to ignore `.git/` and any workspace files > 10 MiB.
    async fn refresh_excludes(
        git_dir: &Path,
        work_tree: &Path,
        index_file: &Path,
    ) -> Result<(), WireError> {
        let info_dir = git_dir.join("info");
        let _ = tokio::fs::create_dir_all(&info_dir).await;
        let exclude_path = info_dir.join("exclude");

        // Write baseline exclude first so ls-files never inspects `.git`.
        tokio::fs::write(&exclude_path, ".git/\n")
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let ls_out = Self::git_cmd(git_dir, work_tree, index_file)
            .args([
                "ls-files",
                "--others",
                "--modified",
                "--exclude-standard",
                "-z",
            ])
            .output()
            .await
            .map_err(|e| {
                WireError::new(WireErrorCode::Internal, format!("git ls-files failed: {e}"))
            })?;

        let mut exclude_lines = String::from(".git/\n");
        if ls_out.status.success() {
            for raw in ls_out.stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                let rel = String::from_utf8_lossy(raw);
                if rel == ".git" || rel.starts_with(".git/") {
                    continue;
                }
                let full = work_tree.join(rel.as_ref());
                if let Ok(meta) = tokio::fs::symlink_metadata(&full).await
                    && meta.is_file()
                    && meta.len() > MAX_SNAPSHOT_FILE_BYTES
                {
                    exclude_lines.push('/');
                    exclude_lines.push_str(&rel);
                    exclude_lines.push('\n');
                }
            }
        }

        tokio::fs::write(&exclude_path, exclude_lines)
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        Ok(())
    }

    /// Capture an incremental pre-turn workspace snapshot into the shadow Git object store.
    #[allow(clippy::too_many_arguments)]
    pub async fn capture_pre_turn(
        &self,
        session_id: Uuid,
        workspace: &Path,
        turn_number: u32,
        prev_commit_sha: Option<&str>,
        prompt_preview: &str,
        seq_anchor: u64,
        timestamp_ms: i64,
    ) -> Result<CheckpointSummary, WireError> {
        if !workspace.is_dir() {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!("workspace does not exist: {}", workspace.display()),
            ));
        }

        let git_dir = self.ensure_shadow_repo(session_id).await?;
        let index_file = self.shadow_index_path(session_id);
        Self::refresh_excludes(&git_dir, workspace, &index_file).await?;

        let add_out = Self::git_cmd(&git_dir, workspace, &index_file)
            .args(["add", "-A"])
            .output()
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, format!("git add failed: {e}")))?;
        if !add_out.status.success() {
            return Err(WireError::new(
                WireErrorCode::Internal,
                format!(
                    "shadow git add failed: {}",
                    String::from_utf8_lossy(&add_out.stderr).trim()
                ),
            ));
        }

        let tree_out = Self::git_cmd(&git_dir, workspace, &index_file)
            .arg("write-tree")
            .output()
            .await
            .map_err(|e| {
                WireError::new(
                    WireErrorCode::Internal,
                    format!("git write-tree failed: {e}"),
                )
            })?;
        if !tree_out.status.success() {
            return Err(WireError::new(
                WireErrorCode::Internal,
                format!(
                    "shadow git write-tree failed: {}",
                    String::from_utf8_lossy(&tree_out.stderr).trim()
                ),
            ));
        }
        let tree_sha = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

        let sanitized_preview = truncate_preview(prompt_preview, 80);
        let commit_msg = format!("checkpoint turn {turn_number}: {sanitized_preview}");
        let mut commit_cmd = Self::git_cmd(&git_dir, workspace, &index_file);
        commit_cmd.arg("commit-tree").arg(&tree_sha);
        if let Some(parent) = prev_commit_sha {
            commit_cmd.arg("-p").arg(parent);
        }
        commit_cmd.arg("-m").arg(&commit_msg);
        let commit_out = commit_cmd.output().await.map_err(|e| {
            WireError::new(
                WireErrorCode::Internal,
                format!("git commit-tree failed: {e}"),
            )
        })?;
        if !commit_out.status.success() {
            return Err(WireError::new(
                WireErrorCode::Internal,
                format!(
                    "shadow git commit-tree failed: {}",
                    String::from_utf8_lossy(&commit_out.stderr).trim()
                ),
            ));
        }
        let commit_sha = String::from_utf8_lossy(&commit_out.stdout)
            .trim()
            .to_string();

        let ref_name = format!("refs/checkpoints/turn-{turn_number}");
        let _ = Self::git_cmd(&git_dir, workspace, &index_file)
            .args(["update-ref", &ref_name, &commit_sha])
            .output()
            .await;

        let (files_changed, added, removed) = if let Some(prev) = prev_commit_sha {
            compute_numstat(&git_dir, workspace, &index_file, prev, &commit_sha).await
        } else {
            (0, 0, 0)
        };

        Ok(CheckpointSummary {
            turn_number,
            commit_sha,
            timestamp_ms,
            prompt_preview: sanitized_preview,
            files_changed,
            added,
            removed,
            seq_anchor,
        })
    }

    /// Restore `workspace` (tracked + non-ignored untracked files) to the exact snapshot `checkpoint`.
    pub async fn restore_checkpoint(
        &self,
        session_id: Uuid,
        workspace: &Path,
        checkpoint: &CheckpointSummary,
    ) -> Result<CheckpointRestoreResult, WireError> {
        let git_dir = self.shadow_git_dir(session_id);
        if !git_dir.join("HEAD").is_file() {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!("no shadow snapshot store exists for session {session_id}"),
            ));
        }
        let (restored_files, removed_files) = self
            .apply_commit_to_dir(&git_dir, workspace, &checkpoint.commit_sha)
            .await?;

        Ok(CheckpointRestoreResult {
            turn_number: checkpoint.turn_number,
            commit_sha: checkpoint.commit_sha.clone(),
            restored_files,
            removed_files,
            summary: format!(
                "Restored workspace to Turn {} ({}) — {} restored, {} untracked removed",
                checkpoint.turn_number,
                &checkpoint.commit_sha[..checkpoint.commit_sha.len().min(8)],
                restored_files,
                removed_files,
            ),
        })
    }

    async fn apply_commit_to_dir(
        &self,
        git_dir: &Path,
        target_dir: &Path,
        commit_sha: &str,
    ) -> Result<(u32, u32), WireError> {
        if !target_dir.is_dir() {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!("target directory does not exist: {}", target_dir.display()),
            ));
        }

        let tmp_index = git_dir.join(format!("restore-{}.index", Uuid::new_v4().simple()));
        let res = self
            .apply_commit_with_index(git_dir, target_dir, &tmp_index, commit_sha)
            .await;
        let _ = tokio::fs::remove_file(&tmp_index).await;
        res
    }

    async fn apply_commit_with_index(
        &self,
        git_dir: &Path,
        target_dir: &Path,
        index_file: &Path,
        commit_sha: &str,
    ) -> Result<(u32, u32), WireError> {
        // 1. Collect exact set of files present in the target snapshot tree.
        let tree_list = Self::git_cmd(git_dir, target_dir, index_file)
            .args(["ls-tree", "-r", "-z", "--name-only", commit_sha])
            .output()
            .await
            .map_err(|e| {
                WireError::new(WireErrorCode::Internal, format!("git ls-tree failed: {e}"))
            })?;
        if !tree_list.status.success() {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!(
                    "checkpoint commit `{commit_sha}` not found: {}",
                    String::from_utf8_lossy(&tree_list.stderr).trim()
                ),
            ));
        }
        let target_files: HashSet<String> = tree_list
            .stdout
            .split(|&b| b == 0)
            .filter(|b| !b.is_empty())
            .map(|b| String::from_utf8_lossy(b).into_owned())
            .collect();

        // 2. Refresh excludes & discover all currently present non-ignored workspace files.
        Self::refresh_excludes(git_dir, target_dir, index_file).await?;
        let current_list = Self::git_cmd(git_dir, target_dir, index_file)
            .args(["ls-files", "--others", "--exclude-standard", "-z"])
            .output()
            .await
            .map_err(|e| {
                WireError::new(WireErrorCode::Internal, format!("git ls-files failed: {e}"))
            })?;

        let mut removed_files = 0u32;
        if current_list.status.success() {
            for raw in current_list.stdout.split(|&b| b == 0) {
                if raw.is_empty() {
                    continue;
                }
                let rel = String::from_utf8_lossy(raw);
                if rel == ".git" || rel.starts_with(".git/") {
                    continue;
                }
                if !target_files.contains(rel.as_ref()) {
                    let full = target_dir.join(rel.as_ref());
                    if tokio::fs::remove_file(&full).await.is_ok() {
                        removed_files += 1;
                        prune_empty_parents(full.parent(), target_dir).await;
                    }
                }
            }
        }

        // 3. Load target tree into index and force-checkout all files into target_dir.
        let read_tree = Self::git_cmd(git_dir, target_dir, index_file)
            .args(["read-tree", commit_sha])
            .output()
            .await
            .map_err(|e| {
                WireError::new(
                    WireErrorCode::Internal,
                    format!("git read-tree failed: {e}"),
                )
            })?;
        if !read_tree.status.success() {
            return Err(WireError::new(
                WireErrorCode::Internal,
                format!(
                    "shadow git read-tree failed: {}",
                    String::from_utf8_lossy(&read_tree.stderr).trim()
                ),
            ));
        }

        if !target_files.is_empty() {
            let co = Self::git_cmd(git_dir, target_dir, index_file)
                .args(["checkout-index", "--all", "--force"])
                .output()
                .await
                .map_err(|e| {
                    WireError::new(
                        WireErrorCode::Internal,
                        format!("git checkout-index failed: {e}"),
                    )
                })?;
            if !co.status.success() {
                return Err(WireError::new(
                    WireErrorCode::Internal,
                    format!(
                        "shadow git checkout-index failed: {}",
                        String::from_utf8_lossy(&co.stderr).trim()
                    ),
                ));
            }
        }

        Ok((target_files.len() as u32, removed_files))
    }

    /// Compute unified diff between `checkpoint` and the current live workspace state.
    pub async fn diff_from_checkpoint(
        &self,
        session_id: Uuid,
        workspace: &Path,
        checkpoint: &CheckpointSummary,
    ) -> Result<RemoteGitDiffSummary, WireError> {
        let git_dir = self.shadow_git_dir(session_id);
        if !git_dir.join("HEAD").is_file() {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!("no shadow snapshot store exists for session {session_id}"),
            ));
        }

        let tmp_index = git_dir.join(format!("diff-{}.index", Uuid::new_v4().simple()));
        let result = self
            .diff_with_temp_index(&git_dir, workspace, &tmp_index, checkpoint)
            .await;
        let _ = tokio::fs::remove_file(&tmp_index).await;
        result
    }

    async fn diff_with_temp_index(
        &self,
        git_dir: &Path,
        workspace: &Path,
        tmp_index: &Path,
        checkpoint: &CheckpointSummary,
    ) -> Result<RemoteGitDiffSummary, WireError> {
        Self::refresh_excludes(git_dir, workspace, tmp_index).await?;
        let add_out = Self::git_cmd(git_dir, workspace, tmp_index)
            .args(["add", "-A"])
            .output()
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        if !add_out.status.success() {
            return Err(WireError::new(
                WireErrorCode::Internal,
                String::from_utf8_lossy(&add_out.stderr).trim().to_string(),
            ));
        }

        let tree_out = Self::git_cmd(git_dir, workspace, tmp_index)
            .arg("write-tree")
            .output()
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        if !tree_out.status.success() {
            return Err(WireError::new(
                WireErrorCode::Internal,
                String::from_utf8_lossy(&tree_out.stderr).trim().to_string(),
            ));
        }
        let current_tree = String::from_utf8_lossy(&tree_out.stdout).trim().to_string();

        let status_out = Self::git_cmd(git_dir, workspace, tmp_index)
            .args([
                "diff",
                "--name-status",
                &checkpoint.commit_sha,
                &current_tree,
            ])
            .output()
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let numstat_out = Self::git_cmd(git_dir, workspace, tmp_index)
            .args(["diff", "--numstat", &checkpoint.commit_sha, &current_tree])
            .output()
            .await
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let mut stat_map = std::collections::HashMap::<String, (u32, u32)>::new();
        for line in String::from_utf8_lossy(&numstat_out.stdout).lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() >= 3 {
                let added = parts[0].parse::<u32>().unwrap_or(0);
                let removed = parts[1].parse::<u32>().unwrap_or(0);
                stat_map.insert(parts[2].to_string(), (added, removed));
            }
        }

        let mut files = Vec::new();
        let mut total_added = 0u32;
        let mut total_removed = 0u32;

        for line in String::from_utf8_lossy(&status_out.stdout).lines() {
            let parts: Vec<&str> = line.split('\t').collect();
            if parts.len() < 2 {
                continue;
            }
            let status = parts[0].to_string();
            let path = parts.last().copied().unwrap_or_default().to_string();
            let (added, removed) = stat_map.get(&path).copied().unwrap_or((0, 0));
            total_added = total_added.saturating_add(added);
            total_removed = total_removed.saturating_add(removed);

            let diff_out = Self::git_cmd(git_dir, workspace, tmp_index)
                .args(["diff", &checkpoint.commit_sha, &current_tree, "--", &path])
                .output()
                .await
                .ok();
            let unified_diff = diff_out
                .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
                .unwrap_or_default();

            files.push(RemoteGitFileDiff {
                path,
                status,
                added,
                removed,
                unified_diff,
            });
        }

        Ok(RemoteGitDiffSummary {
            branch: Some(format!("checkpoint/turn-{}", checkpoint.turn_number)),
            changed_files: files.len() as u32,
            added: total_added,
            removed: total_removed,
            files,
        })
    }

    /// Create a fresh isolated Git worktree and initialize its working tree to `checkpoint`'s exact snapshot.
    pub async fn fork_to_worktree(
        &self,
        session_id: Uuid,
        workspace: &Path,
        checkpoint: &CheckpointSummary,
        worktree_mgr: &WorktreeManager,
        name: Option<String>,
        branch: Option<String>,
    ) -> Result<CheckpointForkResult, WireError> {
        let git_dir = self.shadow_git_dir(session_id);
        if !git_dir.join("HEAD").is_file() {
            return Err(WireError::new(
                WireErrorCode::NotFound,
                format!("no shadow snapshot store exists for session {session_id}"),
            ));
        }

        let wt_name = name.unwrap_or_else(|| {
            format!(
                "fork-t{}-{}",
                checkpoint.turn_number,
                &Uuid::new_v4().simple().to_string()[..6]
            )
        });
        let created = worktree_mgr
            .create_worktree(
                &workspace.display().to_string(),
                WorktreeSpec {
                    name: Some(wt_name),
                    branch,
                    create_branch: true,
                },
            )
            .await?;

        let wt_path = PathBuf::from(&created.worktree_path);
        if let Err(err) = self
            .apply_commit_to_dir(&git_dir, &wt_path, &checkpoint.commit_sha)
            .await
        {
            warn!(
                worktree = %created.worktree_path,
                error = %err,
                "failed applying snapshot to forked worktree; rolling back worktree creation"
            );
            let _ = worktree_mgr
                .remove_worktree(&created.worktree_path, true)
                .await;
            return Err(err);
        }

        Ok(CheckpointForkResult {
            turn_number: checkpoint.turn_number,
            commit_sha: checkpoint.commit_sha.clone(),
            worktree_path: created.worktree_path,
            branch: created.branch,
        })
    }

    /// Delete the shadow snapshot store for a single session, returning bytes reclaimed.
    pub async fn delete_session_snapshots(&self, session_id: Uuid) -> u64 {
        let dir = self.session_dir(session_id);
        if !dir.exists() {
            return 0;
        }
        let bytes = dir_size_bytes(&dir);
        let _ = tokio::fs::remove_dir_all(&dir).await;
        bytes
    }

    /// Remove snapshot directories belonging to sessions not in `retained_sessions`.
    pub async fn prune_orphan_snapshots(&self, retained_sessions: &HashSet<Uuid>) -> (usize, u64) {
        let Ok(mut entries) = tokio::fs::read_dir(&self.snapshots_root).await else {
            return (0, 0);
        };
        let mut deleted = 0usize;
        let mut reclaimed = 0u64;
        while let Ok(Some(entry)) = entries.next_entry().await {
            let name = entry.file_name();
            let Some(name_str) = name.to_str() else {
                continue;
            };
            let Ok(sid) = Uuid::parse_str(name_str) else {
                continue;
            };
            if !retained_sessions.contains(&sid) {
                let path = entry.path();
                reclaimed = reclaimed.saturating_add(dir_size_bytes(&path));
                if tokio::fs::remove_dir_all(&path).await.is_ok() {
                    deleted += 1;
                }
            }
        }
        (deleted, reclaimed)
    }
}

async fn compute_numstat(
    git_dir: &Path,
    work_tree: &Path,
    index_file: &Path,
    from_sha: &str,
    to_sha: &str,
) -> (u32, u32, u32) {
    let Ok(out) = WorkspaceSnapshotter::git_cmd(git_dir, work_tree, index_file)
        .args(["diff", "--numstat", from_sha, to_sha])
        .output()
        .await
    else {
        return (0, 0, 0);
    };
    if !out.status.success() {
        return (0, 0, 0);
    }
    let mut files = 0u32;
    let mut added = 0u32;
    let mut removed = 0u32;
    for line in String::from_utf8_lossy(&out.stdout).lines() {
        let parts: Vec<&str> = line.split('\t').collect();
        if parts.len() >= 3 {
            files += 1;
            added = added.saturating_add(parts[0].parse::<u32>().unwrap_or(0));
            removed = removed.saturating_add(parts[1].parse::<u32>().unwrap_or(0));
        }
    }
    (files, added, removed)
}

async fn prune_empty_parents(mut dir: Option<&Path>, stop_at: &Path) {
    while let Some(d) = dir {
        if d == stop_at || !d.starts_with(stop_at) {
            break;
        }
        if tokio::fs::remove_dir(d).await.is_err() {
            break;
        }
        dir = d.parent();
    }
}

fn truncate_preview(prompt: &str, max_chars: usize) -> String {
    let single_line: String = prompt.split_whitespace().collect::<Vec<_>>().join(" ");
    if single_line.chars().count() <= max_chars {
        single_line
    } else {
        let prefix: String = single_line
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{prefix}…")
    }
}

fn dir_size_bytes(path: &Path) -> u64 {
    let mut total = 0u64;
    let Ok(entries) = std::fs::read_dir(path) else {
        return 0;
    };
    for entry in entries.flatten() {
        let p = entry.path();
        if let Ok(meta) = std::fs::symlink_metadata(&p) {
            if meta.is_dir() {
                total = total.saturating_add(dir_size_bytes(&p));
            } else {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    async fn init_test_repo(dir: &Path) {
        let run = |args: &[&str]| {
            std::process::Command::new("git")
                .current_dir(dir)
                .env("GIT_AUTHOR_NAME", "Tester")
                .env("GIT_AUTHOR_EMAIL", "tester@example.com")
                .env("GIT_COMMITTER_NAME", "Tester")
                .env("GIT_COMMITTER_EMAIL", "tester@example.com")
                .args(args)
                .output()
                .expect("git command")
        };
        assert!(run(&["init", "-q"]).status.success());
        std::fs::write(dir.join(".gitignore"), "ignored_dir/\n").unwrap();
        std::fs::write(dir.join("main.rs"), "fn main() { println!(\"v1\"); }\n").unwrap();
        std::fs::write(dir.join("keep.txt"), "original keep\n").unwrap();
        assert!(run(&["add", "."]).status.success());
        assert!(run(&["commit", "-q", "-m", "initial"]).status.success());
    }

    #[tokio::test]
    async fn shadow_snapshot_captures_restores_untracked_and_preserves_real_git() {
        let tmp = tempdir().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        init_test_repo(&repo).await;

        // Create an ignored build artifact that MUST NOT be deleted on undo.
        std::fs::create_dir_all(repo.join("ignored_dir")).unwrap();
        std::fs::write(repo.join("ignored_dir/cache.bin"), b"keep-me").unwrap();

        let head_before = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout;

        let snap = WorkspaceSnapshotter::new(tmp.path().join("snapshots"));
        let sid = Uuid::now_v7();

        // Turn 1 pre-turn snapshot (baseline).
        let cp1 = snap
            .capture_pre_turn(sid, &repo, 1, None, "edit main and add temp", 10, 1000)
            .await
            .unwrap();
        assert_eq!(cp1.turn_number, 1);

        // Simulate destructive Turn 1 agent edits: modify main.rs, delete keep.txt, add untracked junk.
        std::fs::write(repo.join("main.rs"), "fn main() { panic!(\"broken\"); }\n").unwrap();
        std::fs::remove_file(repo.join("keep.txt")).unwrap();
        std::fs::create_dir_all(repo.join("new_dir")).unwrap();
        std::fs::write(repo.join("new_dir/untracked.txt"), "agent artifact\n").unwrap();

        // Diff preview from Turn 1 should show modified, deleted, AND newly added untracked files.
        let diff = snap.diff_from_checkpoint(sid, &repo, &cp1).await.unwrap();
        assert_eq!(diff.changed_files, 3);
        assert!(diff.files.iter().any(|f| f.path == "main.rs"));
        assert!(diff.files.iter().any(|f| f.path == "new_dir/untracked.txt"));

        // Capture Turn 2 pre-turn snapshot (captures broken state with stats vs Turn 1).
        let cp2 = snap
            .capture_pre_turn(
                sid,
                &repo,
                2,
                Some(&cp1.commit_sha),
                "second turn",
                20,
                2000,
            )
            .await
            .unwrap();
        assert_eq!(cp2.files_changed, 3);

        // Fork Turn 1 into a fresh worktree while current workspace still has Turn 1's edits.
        let wt_mgr = WorktreeManager::new(tmp.path().join("worktrees"));
        let forked = snap
            .fork_to_worktree(sid, &repo, &cp1, &wt_mgr, Some("alt-turn1".into()), None)
            .await
            .unwrap();
        let forked_main =
            std::fs::read_to_string(Path::new(&forked.worktree_path).join("main.rs")).unwrap();
        assert_eq!(forked_main, "fn main() { println!(\"v1\"); }\n");
        assert!(
            !Path::new(&forked.worktree_path)
                .join("new_dir/untracked.txt")
                .exists()
        );
        // Original workspace is still at broken state before undo.
        assert!(
            std::fs::read_to_string(repo.join("main.rs"))
                .unwrap()
                .contains("broken")
        );

        // Undo/Rewind back to Turn 1!
        let restored = snap.restore_checkpoint(sid, &repo, &cp1).await.unwrap();
        assert_eq!(restored.turn_number, 1);
        assert_eq!(restored.removed_files, 1);
        assert_eq!(
            std::fs::read_to_string(repo.join("main.rs")).unwrap(),
            "fn main() { println!(\"v1\"); }\n"
        );
        assert_eq!(
            std::fs::read_to_string(repo.join("keep.txt")).unwrap(),
            "original keep\n"
        );
        assert!(!repo.join("new_dir/untracked.txt").exists());
        assert!(repo.join("ignored_dir/cache.bin").is_file());

        // Real repo HEAD & `.git` remained 100% untouched.
        let head_after = std::process::Command::new("git")
            .current_dir(&repo)
            .args(["rev-parse", "HEAD"])
            .output()
            .unwrap()
            .stdout;
        assert_eq!(head_before, head_after);

        // Pruning orphan snapshots reclaims bytes.
        let (deleted, bytes) = snap.prune_orphan_snapshots(&HashSet::new()).await;
        assert_eq!(deleted, 1);
        assert!(bytes > 0);
    }
}
