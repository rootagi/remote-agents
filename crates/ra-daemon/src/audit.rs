use ra_proto::{AuditAction, AuditEntry};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use uuid::Uuid;

/// Default maximum `audit.jsonl` size before rotating to `audit.jsonl.1` (10 MiB).
pub const DEFAULT_AUDIT_MAX_BYTES: u64 = 10 * 1024 * 1024;

/// Append-only, secret-free JSONL security audit logger enforced with `0600` permissions.
pub struct AuditLog {
    path: PathBuf,
    host_id: String,
    actor_uid: u32,
    max_bytes: u64,
    lock: Mutex<()>,
}

impl AuditLog {
    /// Open or initialize an append-only `audit.jsonl` log at `path` (`0600`).
    pub fn open(path: PathBuf, host_id: String, actor_uid: u32) -> std::io::Result<Self> {
        Self::open_with_max_bytes(path, host_id, actor_uid, DEFAULT_AUDIT_MAX_BYTES)
    }

    /// Open an audit log with a custom rotation threshold (used in tests).
    pub fn open_with_max_bytes(
        path: PathBuf,
        host_id: String,
        actor_uid: u32,
        max_bytes: u64,
    ) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            ra_config::ensure_private_dir(parent)?;
        }
        let file = open_private_append(&path)?;
        drop(file);
        Ok(Self {
            path,
            host_id,
            actor_uid,
            max_bytes: max_bytes.max(128),
            lock: Mutex::new(()),
        })
    }

    /// Path to the active `audit.jsonl` file.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Record a structured, secret-redacted audit entry, rotating if `max_bytes` is exceeded.
    pub fn record(
        &self,
        client_id: &str,
        action: AuditAction,
        session_id: Option<Uuid>,
        detail: impl Into<String>,
    ) -> std::io::Result<()> {
        let entry = AuditEntry {
            timestamp_ms: now_ms(),
            host_id: self.host_id.clone(),
            actor_uid: self.actor_uid,
            client_id: client_id.to_string(),
            action,
            session_id,
            detail: redact_secret_tokens(&detail.into()),
        };
        let line = serde_json::to_string(&entry)
            .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;

        let _guard = self.lock.lock().expect("audit lock");
        if let Ok(meta) = std::fs::metadata(&self.path)
            && meta.len() + (line.len() as u64) + 1 > self.max_bytes
        {
            let rotated = rotated_path(&self.path);
            let _ = std::fs::rename(&self.path, &rotated);
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let _ = std::fs::set_permissions(&rotated, std::fs::Permissions::from_mode(0o600));
            }
        }

        let mut file = open_private_append(&self.path)?;
        writeln!(file, "{line}")?;
        file.flush()
    }

    /// Parse all entries currently stored in the active `audit.jsonl` file.
    pub fn read_entries(&self) -> std::io::Result<Vec<AuditEntry>> {
        let _guard = self.lock.lock().expect("audit lock");
        if !self.path.exists() {
            return Ok(Vec::new());
        }
        let file = File::open(&self.path)?;
        let reader = BufReader::new(file);
        let mut entries = Vec::new();
        for line in reader.lines() {
            let line = line?;
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(entry) = serde_json::from_str::<AuditEntry>(&line) {
                entries.push(entry);
            }
        }
        Ok(entries)
    }
}

fn open_private_append(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

fn rotated_path(path: &Path) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(".1");
    PathBuf::from(os)
}

/// Scrub well-known API key prefixes, Bearer tokens, and control characters from audit details.
#[must_use]
pub fn redact_secret_tokens(raw: &str) -> String {
    let cleaned = ra_proto::sanitize_terminal_text(raw).replace(['\n', '\r'], " ");
    let mut out = String::with_capacity(cleaned.len());
    let mut rest = cleaned.as_str();
    while let Some((idx, is_bearer)) = find_secret_prefix(rest) {
        out.push_str(&rest[..idx]);
        if is_bearer {
            out.push_str("Bearer [REDACTED]");
            let after_kw = rest[idx + "Bearer".len()..].trim_start_matches([' ', '\t']);
            let end = after_kw
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
                .unwrap_or(after_kw.len());
            rest = &after_kw[end..];
        } else {
            out.push_str("[REDACTED]");
            let after = &rest[idx..];
            let end = after
                .find(|c: char| c.is_whitespace() || c == '"' || c == '\'' || c == ',')
                .unwrap_or(after.len());
            rest = &after[end..];
        }
    }
    out.push_str(rest);
    out
}

fn find_secret_prefix(s: &str) -> Option<(usize, bool)> {
    let mut best: Option<(usize, bool)> = None;
    for p in [
        "sk-ant-",
        "sk-proj-",
        "sk-",
        "AIza",
        "ghp_",
        "gho_",
        "github_pat_",
        "Bearer ",
        "tok_",
    ] {
        if let Some(pos) = s.find(p) {
            let candidate = (pos, p == "Bearer ");
            if best.is_none_or(|(bpos, _)| pos < bpos) {
                best = Some(candidate);
            }
        }
    }
    best
}

fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}
