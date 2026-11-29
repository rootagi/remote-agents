use ra_config::{ensure_private_dir, validate_ephemeral_rel_path};
use ra_proto::{EphemeralAuthFile, EphemeralEnvVar, WireError, WireErrorCode};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::warn;
use uuid::Uuid;

#[cfg(target_os = "linux")]
const TMPFS_MAGIC: u64 = 0x0102_1994;
#[cfg(target_os = "linux")]
const RAMFS_MAGIC: u64 = 0x8584_58f6;

/// Callback invoked whenever a projected `tmpfs` credential file changes (e.g. rotated OAuth refresh token).
pub type RefreshCallback = Arc<dyn Fn(Uuid, String, Vec<EphemeralAuthFile>) + Send + Sync>;

struct ProjectedSession {
    agent_id: String,
    dir: PathBuf,
    /// Relative path -> (full path on tmpfs, last observed SHA-256)
    tracked_files: HashMap<String, (PathBuf, [u8; 32])>,
    env_vars: Vec<(String, String)>,
    watcher_task: Option<tokio::task::JoinHandle<()>>,
}

/// Manages session-scoped RAM-only (`tmpfs`) credential projections for `AuthMode::LocalIdentity`,
/// watching for rotated OAuth refresh tokens and zeroizing all bytes on teardown.
pub struct EphemeralAuthManager {
    base_override: Option<PathBuf>,
    sessions: Arc<Mutex<HashMap<Uuid, ProjectedSession>>>,
    refresh_cb: Mutex<Option<RefreshCallback>>,
}

impl Default for EphemeralAuthManager {
    fn default() -> Self {
        Self::new(None)
    }
}

impl EphemeralAuthManager {
    #[must_use]
    pub fn new(base_override: Option<PathBuf>) -> Self {
        Self {
            base_override,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            refresh_cb: Mutex::new(None),
        }
    }

    /// Install a callback notified when projected credential files rotate in RAM.
    pub async fn set_refresh_callback(&self, cb: RefreshCallback) {
        *self.refresh_cb.lock().await = Some(cb);
    }

    /// Project credentials for `session_id` into kernel RAM (`tmpfs`, `0700` dir / `0600` files).
    ///
    /// Refuses non-`tmpfs` directories unless `allow_disk_fallback` is explicitly set.
    pub async fn project(
        &self,
        session_id: Uuid,
        agent_id: String,
        files: Vec<EphemeralAuthFile>,
        env: Vec<EphemeralEnvVar>,
        allow_disk_fallback: bool,
        real_home: Option<&Path>,
    ) -> Result<(String, bool), WireError> {
        let (base_dir, backed_by_tmpfs) = self.resolve_ram_base(allow_disk_fallback)?;
        ensure_private_dir(&base_dir)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let session_dir = base_dir.join(session_id.to_string());
        ensure_private_dir(&session_dir)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let mut tracked_files = HashMap::new();
        for file in &files {
            let rel = validate_ephemeral_rel_path(&file.relative_path).map_err(|e| {
                WireError::new(
                    WireErrorCode::InvalidRequest,
                    format!("invalid ephemeral credential path: {e}"),
                )
            })?;
            let dest = session_dir.join(&rel);
            if let Some(parent) = dest.parent() {
                ensure_private_dir(parent)
                    .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
            }
            write_private_0600(&dest, &file.bytes)
                .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
            let digest = sha256_bytes(&file.bytes);
            tracked_files.insert(file.relative_path.clone(), (dest, digest));
        }

        // Symlink non-secret user configuration files (e.g. config.toml / settings.json) from real HOME
        if let Some(home) = real_home {
            symlink_non_secret_configs(&agent_id, home, &session_dir, &tracked_files);
        }

        let mut env_vars = build_isolation_env(&agent_id, &session_dir);
        for item in env {
            env_vars.push((item.key, item.value));
        }

        // Stop any previous projection for this session_id cleanly
        self.cleanup_session(session_id).await;

        let watcher_task = if !tracked_files.is_empty() {
            let sessions_ref = Arc::clone(&self.sessions);
            let cb_opt = self.refresh_cb.lock().await.clone();
            Some(tokio::spawn(async move {
                let mut interval = tokio::time::interval(std::time::Duration::from_millis(500));
                interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
                loop {
                    interval.tick().await;
                    let changed = {
                        let mut guard = sessions_ref.lock().await;
                        let Some(entry) = guard.get_mut(&session_id) else {
                            break;
                        };
                        let mut updates = Vec::new();
                        for (rel, (path, last_hash)) in entry.tracked_files.iter_mut() {
                            if let Ok(bytes) = std::fs::read(path)
                                && !bytes.is_empty()
                            {
                                let h = sha256_bytes(&bytes);
                                if h != *last_hash {
                                    *last_hash = h;
                                    updates.push(EphemeralAuthFile {
                                        relative_path: rel.clone(),
                                        bytes,
                                    });
                                }
                            }
                        }
                        if updates.is_empty() {
                            None
                        } else {
                            Some((entry.agent_id.clone(), updates))
                        }
                    };
                    if let Some((aid, updates)) = changed
                        && let Some(cb) = &cb_opt
                    {
                        cb(session_id, aid, updates);
                    }
                }
            }))
        } else {
            None
        };

        self.sessions.lock().await.insert(
            session_id,
            ProjectedSession {
                agent_id,
                dir: session_dir.clone(),
                tracked_files,
                env_vars,
                watcher_task,
            },
        );

        Ok((session_dir.display().to_string(), backed_by_tmpfs))
    }

    /// Return environment variable overrides (`CODEX_HOME`, `CLAUDE_CONFIG_DIR`, etc. + projected secrets)
    /// for `session_id` if a `LocalIdentity` projection is active.
    pub async fn env_vars_for_session(&self, session_id: Uuid) -> Vec<(String, String)> {
        self.sessions
            .lock()
            .await
            .get(&session_id)
            .map(|s| s.env_vars.clone())
            .unwrap_or_default()
    }

    /// Perform a final refresh check, overwrite all projected credential files with zeros, and unlink.
    pub async fn cleanup_session(&self, session_id: Uuid) {
        let entry = self.sessions.lock().await.remove(&session_id);
        let Some(mut proj) = entry else {
            return;
        };
        if let Some(handle) = proj.watcher_task.take() {
            handle.abort();
        }

        // Final check for rotated refresh tokens before zeroizing
        let mut final_updates = Vec::new();
        for (rel, (path, last_hash)) in &proj.tracked_files {
            if let Ok(bytes) = std::fs::read(path)
                && !bytes.is_empty()
                && sha256_bytes(&bytes) != *last_hash
            {
                final_updates.push(EphemeralAuthFile {
                    relative_path: rel.clone(),
                    bytes,
                });
            }
        }
        if !final_updates.is_empty()
            && let Some(cb) = self.refresh_cb.lock().await.clone()
        {
            cb(session_id, proj.agent_id.clone(), final_updates);
        }

        zeroize_and_remove_dir(&proj.dir);
    }

    /// Zeroize and clean up all active ephemeral projections (called on daemon shutdown).
    pub async fn cleanup_all(&self) {
        let ids: Vec<Uuid> = self.sessions.lock().await.keys().copied().collect();
        for sid in ids {
            self.cleanup_session(sid).await;
        }
    }

    fn resolve_ram_base(&self, allow_disk_fallback: bool) -> Result<(PathBuf, bool), WireError> {
        if let Some(base) = &self.base_override {
            let is_ram = is_tmpfs_backed(base);
            if !is_ram && !allow_disk_fallback {
                return Err(WireError::new(
                    WireErrorCode::Unauthorized,
                    format!(
                        "refusing to project LocalIdentity credentials onto non-tmpfs directory `{}`",
                        base.display()
                    ),
                ));
            }
            return Ok((base.clone(), is_ram));
        }

        let mut candidates = Vec::new();
        if let Some(runtime_dir) = std::env::var_os("XDG_RUNTIME_DIR").filter(|v| !v.is_empty()) {
            candidates.push(
                PathBuf::from(runtime_dir)
                    .join("remote-agents")
                    .join("ephemeral-auth"),
            );
        }
        #[cfg(unix)]
        {
            let uid = rustix::process::getuid().as_raw();
            candidates.push(
                PathBuf::from("/dev/shm")
                    .join(format!("remote-agents-{uid}"))
                    .join("ephemeral-auth"),
            );
        }

        for cand in &candidates {
            if is_tmpfs_backed(cand) {
                return Ok((cand.clone(), true));
            }
        }

        if allow_disk_fallback {
            let fallback = candidates
                .into_iter()
                .next()
                .unwrap_or_else(|| std::env::temp_dir().join("remote-agents-ephemeral-auth"));
            return Ok((fallback, false));
        }

        Err(WireError::new(
            WireErrorCode::Unauthorized,
            "refusing to project LocalIdentity credentials: neither $XDG_RUNTIME_DIR nor /dev/shm is backed by tmpfs",
        ))
    }
}

/// Check whether `path` (or its nearest existing ancestor) is mounted on `tmpfs` / `ramfs`.
#[must_use]
pub fn is_tmpfs_backed(path: &Path) -> bool {
    #[cfg(target_os = "linux")]
    {
        let mut probe = path.to_path_buf();
        while !probe.exists() {
            if !probe.pop() {
                return false;
            }
        }
        match rustix::fs::statfs(&probe) {
            Ok(stat) => {
                let magic = stat.f_type as u64;
                magic == TMPFS_MAGIC || magic == RAMFS_MAGIC
            }
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = path;
        false
    }
}

fn build_isolation_env(agent_id: &str, session_dir: &Path) -> Vec<(String, String)> {
    let dir_str = session_dir.display().to_string();
    match agent_id {
        "codex" => vec![("CODEX_HOME".into(), dir_str)],
        "claude" => vec![("CLAUDE_CONFIG_DIR".into(), dir_str)],
        "opencode" => vec![("XDG_DATA_HOME".into(), dir_str)],
        "antigravity" | "goose" => vec![("XDG_CONFIG_HOME".into(), dir_str)],
        _ => Vec::new(),
    }
}

fn symlink_non_secret_configs(
    agent_id: &str,
    real_home: &Path,
    session_dir: &Path,
    projected: &HashMap<String, (PathBuf, [u8; 32])>,
) {
    #[cfg(unix)]
    {
        let pairs: Vec<(PathBuf, &str)> = match agent_id {
            "codex" => vec![
                (real_home.join(".codex/config.toml"), "config.toml"),
                (real_home.join(".codex/AGENTS.md"), "AGENTS.md"),
            ],
            "claude" => vec![
                (real_home.join(".claude/settings.json"), "settings.json"),
                (real_home.join(".claude/CLAUDE.md"), "CLAUDE.md"),
            ],
            _ => Vec::new(),
        };
        for (src, rel_name) in pairs {
            if projected.contains_key(rel_name) || !src.exists() {
                continue;
            }
            let dst = session_dir.join(rel_name);
            if !dst.exists() {
                let _ = std::os::unix::fs::symlink(&src, &dst);
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = (agent_id, real_home, session_dir, projected);
    }
}

fn write_private_0600(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut f = std::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        f.write_all(bytes)?;
        f.flush()
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, bytes)
    }
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let digest = Sha256::digest(bytes);
    let mut out = [0u8; 32];
    out.copy_from_slice(&digest);
    out
}

/// Overwrite regular files inside `dir` with zero bytes before unlinking the tree.
pub fn zeroize_and_remove_dir(dir: &Path) {
    if !dir.exists() {
        return;
    }
    zeroize_dir_recursive(dir);
    if let Err(err) = std::fs::remove_dir_all(dir) {
        warn!(path = %dir.display(), %err, "failed removing ephemeral auth directory");
    }
}

fn zeroize_dir_recursive(dir: &Path) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let Ok(meta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let _ = std::fs::remove_file(&path);
        } else if meta.is_dir() {
            zeroize_dir_recursive(&path);
        } else if meta.is_file() {
            let len = meta.len() as usize;
            if len > 0
                && let Ok(mut f) = std::fs::OpenOptions::new().write(true).open(&path)
            {
                let zeros = vec![0u8; len.min(64 * 1024)];
                let mut remaining = len;
                while remaining > 0 {
                    let chunk = remaining.min(zeros.len());
                    if f.write_all(&zeros[..chunk]).is_err() {
                        break;
                    }
                    remaining -= chunk;
                }
                let _ = f.flush();
            }
            let _ = std::fs::remove_file(&path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex as StdMutex;
    use tempfile::tempdir;

    #[tokio::test]
    async fn rejects_non_tmpfs_when_disk_fallback_disallowed() {
        let dir = tempdir().unwrap();
        // On some systems /tmp is tmpfs; skip only if tempdir itself is tmpfs.
        if is_tmpfs_backed(dir.path()) {
            return;
        }
        let mgr = EphemeralAuthManager::new(Some(dir.path().to_path_buf()));
        let err = mgr
            .project(
                Uuid::now_v7(),
                "codex".into(),
                vec![EphemeralAuthFile {
                    relative_path: "auth.json".into(),
                    bytes: b"{\"refresh_token\":\"rt1\"}".to_vec(),
                }],
                vec![],
                false,
                None,
            )
            .await
            .expect_err("must reject non-tmpfs without allow_disk_fallback");
        assert_eq!(err.code, WireErrorCode::Unauthorized);
    }

    #[tokio::test]
    async fn projects_0600_files_detects_rotation_and_zeroizes_on_cleanup() {
        let base = if Path::new("/dev/shm").exists() && is_tmpfs_backed(Path::new("/dev/shm")) {
            PathBuf::from("/dev/shm").join(format!("ra-ephemeral-test-{}", Uuid::new_v4().simple()))
        } else {
            tempdir().unwrap().keep()
        };
        let allow_fallback = !is_tmpfs_backed(&base);
        let mgr = EphemeralAuthManager::new(Some(base.clone()));

        type ObservedRefreshes = Vec<(Uuid, String, Vec<EphemeralAuthFile>)>;
        let observed: Arc<StdMutex<ObservedRefreshes>> = Arc::new(StdMutex::new(Vec::new()));
        let obs_clone = Arc::clone(&observed);
        mgr.set_refresh_callback(Arc::new(move |sid, agent, files| {
            obs_clone.lock().unwrap().push((sid, agent, files));
        }))
        .await;

        let sid = Uuid::now_v7();
        let (runtime_dir, _is_tmpfs) = mgr
            .project(
                sid,
                "codex".into(),
                vec![EphemeralAuthFile {
                    relative_path: "auth.json".into(),
                    bytes: br#"{"refresh_token":"v1"}"#.to_vec(),
                }],
                vec![EphemeralEnvVar {
                    key: "OPENAI_API_KEY".into(),
                    value: "sk-ephemeral".into(),
                }],
                allow_fallback,
                None,
            )
            .await
            .expect("projection succeeds");

        let auth_path = PathBuf::from(&runtime_dir).join("auth.json");
        assert!(auth_path.exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&auth_path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }

        let env = mgr.env_vars_for_session(sid).await;
        assert!(
            env.iter()
                .any(|(k, v)| k == "CODEX_HOME" && v == &runtime_dir)
        );
        assert!(
            env.iter()
                .any(|(k, v)| k == "OPENAI_API_KEY" && v == "sk-ephemeral")
        );

        // Simulate agent rotating refresh token in RAM
        std::fs::write(&auth_path, br#"{"refresh_token":"v2-rotated"}"#).unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(650)).await;

        let updates = observed.lock().unwrap().clone();
        assert!(
            !updates.is_empty(),
            "expected IdentityBundleRefreshed callback on token rotation"
        );
        assert_eq!(updates[0].1, "codex");
        assert!(String::from_utf8_lossy(&updates[0].2[0].bytes).contains("v2-rotated"));

        // Cleanup removes files and directory cleanly
        mgr.cleanup_session(sid).await;
        assert!(!PathBuf::from(&runtime_dir).exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
