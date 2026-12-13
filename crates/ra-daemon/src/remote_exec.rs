use crate::workspace::{is_within_roots, search_workspace_files};
use ra_proto::{RemoteFileMatch, RemoteGrepMatch, WireError, WireErrorCode};
use std::collections::HashMap;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use tokio::sync::{Mutex, Notify, mpsc};
use uuid::Uuid;

/// Maximum bytes read by a single `RemoteFsRead` RPC (4 MiB).
pub const MAX_REMOTE_FS_READ_BYTES: usize = 4 * 1024 * 1024;
/// Maximum bytes written by a single `RemoteFsWrite` RPC (10 MiB).
pub const MAX_REMOTE_FS_WRITE_BYTES: usize = 10 * 1024 * 1024;
/// Maximum buffered output retained per `RemotePty` handle (1 MiB).
pub const MAX_PTY_OUTPUT_BYTES: usize = 1024 * 1024;
/// Retention TTL for exited PTY handles whose caller never called `RemotePtyRelease`.
const EXITED_PTY_REAP_TTL: Duration = Duration::from_secs(300);

/// Resolve and confine `raw_path` inside `workspace` (+ `additional_directories`),
/// preventing `..` and symlink escapes unless `allow_outside` is true.
pub fn resolve_confined_read_path(
    workspace: &str,
    raw_path: &str,
    additional_directories: &[String],
    allow_outside: bool,
) -> Result<PathBuf, WireError> {
    let ws_canon = canonical_workspace_root(workspace)?;
    let candidate = join_workspace_path(&ws_canon, raw_path);
    let canon = std::fs::canonicalize(&candidate).map_err(|err| {
        WireError::new(
            WireErrorCode::NotFound,
            format!("remote file not found `{}`: {err}", candidate.display()),
        )
    })?;
    if !allow_outside {
        let roots = allowed_roots(&ws_canon, additional_directories);
        if !is_within_roots(&canon, &roots) {
            return Err(WireError::new(
                WireErrorCode::WorkspaceBoundaryViolation,
                format!(
                    "path `{}` escapes remote workspace `{}`",
                    canon.display(),
                    ws_canon.display()
                ),
            ));
        }
    }
    Ok(canon)
}

/// Resolve and confine a write target path inside `workspace` (+ `additional_directories`),
/// supporting non-existent leaf files and optional parent directory creation while blocking escapes.
pub fn resolve_confined_write_path(
    workspace: &str,
    raw_path: &str,
    additional_directories: &[String],
) -> Result<PathBuf, WireError> {
    let ws_canon = canonical_workspace_root(workspace)?;
    let candidate = normalize_lexical(&join_workspace_path(&ws_canon, raw_path));
    let roots = allowed_roots(&ws_canon, additional_directories);

    // Canonicalize the deepest existing ancestor so symlink escapes are caught before mkdir/write.
    let mut existing_ancestor = candidate.clone();
    let mut tail = Vec::new();
    while !existing_ancestor.exists() {
        let Some(name) = existing_ancestor
            .file_name()
            .map(std::ffi::OsStr::to_os_string)
        else {
            return Err(WireError::new(
                WireErrorCode::WorkspaceBoundaryViolation,
                format!("invalid write path `{raw_path}`"),
            ));
        };
        tail.push(name);
        if !existing_ancestor.pop() {
            break;
        }
    }
    let canon_ancestor = std::fs::canonicalize(&existing_ancestor).map_err(|err| {
        WireError::new(
            WireErrorCode::WorkspaceMissing,
            format!(
                "cannot resolve ancestor of `{}`: {err}",
                candidate.display()
            ),
        )
    })?;
    let mut resolved = canon_ancestor;
    for seg in tail.into_iter().rev() {
        resolved.push(seg);
    }
    if !is_within_roots(&resolved, &roots) {
        return Err(WireError::new(
            WireErrorCode::WorkspaceBoundaryViolation,
            format!(
                "write path `{}` escapes remote workspace `{}`",
                resolved.display(),
                ws_canon.display()
            ),
        ));
    }
    Ok(resolved)
}

/// Read bytes from a confined file inside `workspace` with optional byte `offset` / `limit`.
/// Uses bounded seeking + `Read::take` so large files never allocate more than `MAX_REMOTE_FS_READ_BYTES`.
pub async fn remote_fs_read(
    workspace: String,
    path: String,
    offset: Option<u64>,
    limit: Option<u64>,
    additional_directories: Vec<String>,
    allow_outside: bool,
) -> Result<(Vec<u8>, bool), WireError> {
    tokio::task::spawn_blocking(move || {
        let canon =
            resolve_confined_read_path(&workspace, &path, &additional_directories, allow_outside)?;
        let mut file = std::fs::File::open(&canon)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        let file_len = file
            .metadata()
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
            .len();
        let start = offset.unwrap_or(0);
        if start >= file_len {
            return Ok((Vec::new(), false));
        }
        if start > 0 {
            file.seek(SeekFrom::Start(start))
                .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        }
        let max_len = limit
            .map(|l| (l as usize).min(MAX_REMOTE_FS_READ_BYTES))
            .unwrap_or(MAX_REMOTE_FS_READ_BYTES);
        let to_read = max_len.saturating_add(1);
        let mut buf = Vec::with_capacity(to_read.min(64 * 1024));
        file.take(to_read as u64)
            .read_to_end(&mut buf)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        let truncated = buf.len() > max_len;
        if truncated {
            buf.truncate(max_len);
        }
        Ok((buf, truncated))
    })
    .await
    .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
}

/// Atomically write bytes to a confined file inside `workspace`.
pub async fn remote_fs_write(
    workspace: String,
    path: String,
    bytes: Vec<u8>,
    create_dirs: bool,
    additional_directories: Vec<String>,
) -> Result<(), WireError> {
    if bytes.len() > MAX_REMOTE_FS_WRITE_BYTES {
        return Err(WireError::new(
            WireErrorCode::InvalidRequest,
            format!("write payload exceeds {MAX_REMOTE_FS_WRITE_BYTES} bytes"),
        ));
    }
    tokio::task::spawn_blocking(move || {
        let target = resolve_confined_write_path(&workspace, &path, &additional_directories)?;
        let parent = target.parent().ok_or_else(|| {
            WireError::new(
                WireErrorCode::InvalidRequest,
                "write target has no parent directory",
            )
        })?;
        if !parent.exists() {
            if create_dirs {
                std::fs::create_dir_all(parent)
                    .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
            } else {
                return Err(WireError::new(
                    WireErrorCode::WorkspaceMissing,
                    format!("parent directory does not exist: {}", parent.display()),
                ));
            }
        }
        let fname = target
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("file");
        let tmp = parent.join(format!(".{fname}.ra-tmp-{}", Uuid::new_v4().simple()));
        let mut f = std::fs::File::create(&tmp)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        f.write_all(&bytes)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        f.flush()
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        drop(f);
        std::fs::rename(&tmp, &target).map_err(|e| {
            let _ = std::fs::remove_file(&tmp);
            WireError::new(WireErrorCode::Internal, e.to_string())
        })?;
        Ok(())
    })
    .await
    .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
}

/// List immediate directory entries inside a confined path within `workspace` (+ `additional_directories`).
pub async fn remote_fs_list(
    workspace: String,
    path: String,
    max_entries: usize,
    additional_directories: Vec<String>,
) -> Result<Vec<String>, WireError> {
    let cap = if max_entries == 0 {
        200
    } else {
        max_entries.min(2000)
    };
    tokio::task::spawn_blocking(move || {
        let target = if path.trim().is_empty() || path == "." {
            canonical_workspace_root(&workspace)?
        } else {
            resolve_confined_read_path(&workspace, &path, &additional_directories, false)?
        };
        let mut entries = Vec::new();
        let rd = std::fs::read_dir(&target)
            .map_err(|e| WireError::new(WireErrorCode::NotFound, e.to_string()))?;
        for item in rd.flatten() {
            let mut name = item.file_name().to_string_lossy().into_owned();
            if item.file_type().is_ok_and(|t| t.is_dir()) {
                name.push('/');
            }
            entries.push(name);
            if entries.len() >= cap {
                break;
            }
        }
        entries.sort();
        Ok(entries)
    })
    .await
    .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
}

/// Fuzzy-search files inside `workspace` for `--teleport` MCP tools.
pub async fn remote_fs_search(
    workspace: String,
    query: String,
    limit: usize,
) -> Vec<RemoteFileMatch> {
    search_workspace_files(&workspace, &query, limit.clamp(1, 200)).await
}

/// Search file contents inside a confined path within `workspace` (+ `additional_directories`).
/// Prefers `rg`, falls back to POSIX `grep -rnE`, and finally a pure-Rust recursive walker.
#[allow(clippy::too_many_arguments)]
pub async fn remote_fs_grep(
    workspace: String,
    path: Option<String>,
    pattern: String,
    glob: Option<String>,
    case_insensitive: bool,
    max_matches: usize,
    additional_directories: Vec<String>,
) -> Result<(Vec<RemoteGrepMatch>, bool), WireError> {
    if pattern.is_empty() {
        return Err(WireError::new(
            WireErrorCode::InvalidRequest,
            "grep pattern must not be empty",
        ));
    }
    let cap = if max_matches == 0 {
        100
    } else {
        max_matches.min(1000)
    };
    tokio::task::spawn_blocking(move || {
        let ws_canon = canonical_workspace_root(&workspace)?;
        let target = match path.as_deref().map(str::trim) {
            None | Some("") | Some(".") => ws_canon.clone(),
            Some(p) => resolve_confined_read_path(&workspace, p, &additional_directories, false)?,
        };

        // 1. Try ripgrep (`rg`) first for speed + .gitignore awareness.
        match run_rg_grep(
            &ws_canon,
            &target,
            &pattern,
            glob.as_deref(),
            case_insensitive,
            cap,
        ) {
            Ok(res) => return Ok(res),
            Err(GrepExecError::NotFound) => {}
            Err(GrepExecError::Failed(err)) => return Err(err),
        }

        // 2. Fallback to standard POSIX `grep -rnE`.
        match run_posix_grep(
            &ws_canon,
            &target,
            &pattern,
            glob.as_deref(),
            case_insensitive,
            cap,
        ) {
            Ok(res) => return Ok(res),
            Err(GrepExecError::NotFound) => {}
            Err(GrepExecError::Failed(err)) => return Err(err),
        }

        // 3. Pure-Rust fallback (works even on minimal containers without `rg` or `grep`).
        Ok(run_rust_fallback_grep(
            &ws_canon,
            &target,
            &pattern,
            glob.as_deref(),
            case_insensitive,
            cap,
        ))
    })
    .await
    .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?
}

enum GrepExecError {
    NotFound,
    Failed(WireError),
}

fn run_rg_grep(
    ws_canon: &Path,
    target: &Path,
    pattern: &str,
    glob: Option<&str>,
    case_insensitive: bool,
    cap: usize,
) -> Result<(Vec<RemoteGrepMatch>, bool), GrepExecError> {
    let mut cmd = std::process::Command::new("rg");
    cmd.args([
        "--no-heading",
        "--with-filename",
        "--line-number",
        "--color=never",
    ]);
    if case_insensitive {
        cmd.arg("-i");
    }
    if let Some(g) = glob
        && !g.trim().is_empty()
    {
        cmd.args(["--glob", g.trim()]);
    }
    cmd.arg("--").arg(pattern).arg(target);
    let output = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            GrepExecError::NotFound
        } else {
            GrepExecError::Failed(WireError::new(WireErrorCode::Internal, e.to_string()))
        }
    })?;
    // rg exit codes: 0 = matches found, 1 = no matches, 2 = error
    if output.status.code() == Some(2) {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GrepExecError::Failed(WireError::new(
            WireErrorCode::InvalidRequest,
            format!("grep error: {stderr}"),
        )));
    }
    Ok(parse_colon_grep_output(ws_canon, &output.stdout, cap))
}

fn run_posix_grep(
    ws_canon: &Path,
    target: &Path,
    pattern: &str,
    glob: Option<&str>,
    case_insensitive: bool,
    cap: usize,
) -> Result<(Vec<RemoteGrepMatch>, bool), GrepExecError> {
    let mut cmd = std::process::Command::new("grep");
    cmd.args([
        "-rnEI",
        "--with-filename",
        "--exclude-dir=.git",
        "--exclude-dir=target",
        "--exclude-dir=node_modules",
    ]);
    if case_insensitive {
        cmd.arg("-i");
    }
    if let Some(g) = glob
        && !g.trim().is_empty()
    {
        cmd.arg(format!("--include={}", g.trim()));
    }
    cmd.arg("--").arg(pattern).arg(target);
    let output = cmd.output().map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            GrepExecError::NotFound
        } else {
            GrepExecError::Failed(WireError::new(WireErrorCode::Internal, e.to_string()))
        }
    })?;
    // grep exit codes: 0 = matches, 1 = no matches, 2 = error
    if output.status.code() == Some(2) {
        let stderr = String::from_utf8_lossy(&output.stderr).trim().to_string();
        return Err(GrepExecError::Failed(WireError::new(
            WireErrorCode::InvalidRequest,
            format!("grep error: {stderr}"),
        )));
    }
    Ok(parse_colon_grep_output(ws_canon, &output.stdout, cap))
}

fn parse_colon_grep_output(
    ws_canon: &Path,
    stdout: &[u8],
    cap: usize,
) -> (Vec<RemoteGrepMatch>, bool) {
    let text = String::from_utf8_lossy(stdout);
    let mut matches = Vec::new();
    let mut truncated = false;
    for raw_line in text.lines() {
        let Some((path_part, rest)) = raw_line.split_once(':') else {
            continue;
        };
        let Some((line_part, content)) = rest.split_once(':') else {
            continue;
        };
        let Ok(line_num) = line_part.parse::<u32>() else {
            continue;
        };
        if matches.len() >= cap {
            truncated = true;
            break;
        }
        let p = Path::new(path_part);
        let rel = p
            .strip_prefix(ws_canon)
            .map(|r| r.to_string_lossy().into_owned())
            .unwrap_or_else(|_| path_part.to_string());
        let clipped = truncate_grep_line(content, 500);
        matches.push(RemoteGrepMatch {
            path: rel,
            line: line_num,
            text: clipped,
        });
    }
    (matches, truncated)
}

fn run_rust_fallback_grep(
    ws_canon: &Path,
    target: &Path,
    pattern: &str,
    glob: Option<&str>,
    case_insensitive: bool,
    cap: usize,
) -> (Vec<RemoteGrepMatch>, bool) {
    let needle = if case_insensitive {
        pattern.to_ascii_lowercase()
    } else {
        pattern.to_string()
    };
    let mut matches = Vec::new();
    let mut truncated = false;
    let mut stack = vec![target.to_path_buf()];
    while let Some(dir_or_file) = stack.pop() {
        if truncated {
            break;
        }
        let Ok(meta) = std::fs::symlink_metadata(&dir_or_file) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if let Some(name) = dir_or_file.file_name().and_then(|n| n.to_str())
                && matches!(name, ".git" | "target" | "node_modules")
            {
                continue;
            }
            if let Ok(rd) = std::fs::read_dir(&dir_or_file) {
                let mut children: Vec<PathBuf> = rd.flatten().map(|e| e.path()).collect();
                children.sort();
                for child in children.into_iter().rev() {
                    stack.push(child);
                }
            }
        } else if meta.is_file() && meta.len() <= 2 * 1024 * 1024 {
            if let Some(g) = glob
                && !g.trim().is_empty()
                && !simple_glob_matches(
                    g.trim(),
                    dir_or_file
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(""),
                )
            {
                continue;
            }
            let Ok(bytes) = std::fs::read(&dir_or_file) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let rel = dir_or_file
                .strip_prefix(ws_canon)
                .map(|r| r.to_string_lossy().into_owned())
                .unwrap_or_else(|_| dir_or_file.display().to_string());
            for (idx, line) in text.lines().enumerate() {
                let matched = if case_insensitive {
                    line.to_ascii_lowercase().contains(&needle)
                } else {
                    line.contains(&needle)
                };
                if matched {
                    if matches.len() >= cap {
                        truncated = true;
                        break;
                    }
                    matches.push(RemoteGrepMatch {
                        path: rel.clone(),
                        line: (idx + 1) as u32,
                        text: truncate_grep_line(line, 500),
                    });
                }
            }
        }
    }
    (matches, truncated)
}

fn truncate_grep_line(line: &str, max_chars: usize) -> String {
    if line.chars().count() <= max_chars {
        line.to_string()
    } else {
        let mut s: String = line.chars().take(max_chars).collect();
        s.push('…');
        s
    }
}

fn simple_glob_matches(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star_p, mut star_t) = (None, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star_p = Some(pi);
            pi += 1;
            star_t = ti;
        } else if let Some(sp) = star_p {
            pi = sp + 1;
            star_t += 1;
            ti = star_t;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

#[derive(Debug, Clone)]
pub struct PtyOutputSnapshot {
    pub output: String,
    pub truncated: bool,
    pub exit_code: Option<i32>,
    pub signal: Option<String>,
}

struct PtySharedState {
    buf: Vec<u8>,
    truncated: bool,
    exited: bool,
    exited_at: Option<Instant>,
    exit_code: Option<i32>,
    signal: Option<String>,
    stream_sink: Option<mpsc::UnboundedSender<Vec<u8>>>,
}

struct RemotePtyEntry {
    owner_client_id: Option<Uuid>,
    shared: Arc<StdMutex<PtySharedState>>,
    exit_notify: Arc<Notify>,
    writer_cancel: Arc<Notify>,
    stdin_tx: mpsc::UnboundedSender<Vec<u8>>,
    pgid: Option<i32>,
    #[cfg(unix)]
    pty_master_fd: Arc<StdMutex<Option<Arc<std::os::fd::OwnedFd>>>>,
}

/// Manages remote shell/PTY executions invoked by `--teleport` ACP clients (`terminal/*` and MCP).
pub struct RemotePtyManager {
    ptys: Mutex<HashMap<Uuid, Arc<RemotePtyEntry>>>,
}

impl Default for RemotePtyManager {
    fn default() -> Self {
        Self::new()
    }
}

impl RemotePtyManager {
    #[must_use]
    pub fn new() -> Self {
        Self {
            ptys: Mutex::new(HashMap::new()),
        }
    }

    /// Spawn a remote command in `cwd` (using a real PTY when available on Unix, falling back to pipes).
    /// When `workspace` is `Some`, `cwd` is resolved and strictly confined within `workspace` (+ `additional_directories`).
    #[allow(clippy::too_many_arguments)]
    pub async fn spawn(
        &self,
        cwd: String,
        command: String,
        args: Vec<String>,
        env: Vec<(String, String)>,
        cols: u16,
        rows: u16,
        base_env: &HashMap<String, String>,
        workspace: Option<String>,
        additional_directories: Vec<String>,
        owner_client_id: Option<Uuid>,
    ) -> Result<Uuid, WireError> {
        self.reap_stale_exited().await;

        let cwd_canon = if let Some(ref ws) = workspace {
            let target = if cwd.trim().is_empty() || cwd == "." {
                canonical_workspace_root(ws)?
            } else {
                resolve_confined_read_path(ws, &cwd, &additional_directories, false)?
            };
            if !target.is_dir() {
                return Err(WireError::new(
                    WireErrorCode::WorkspaceMissing,
                    format!("remote PTY cwd `{}` is not a directory", target.display()),
                ));
            }
            target
        } else {
            let target = canonical_workspace_root(&cwd)?;
            if !target.is_dir() {
                return Err(WireError::new(
                    WireErrorCode::WorkspaceMissing,
                    format!("remote PTY cwd `{}` is not a directory", target.display()),
                ));
            }
            target
        };

        let pty_id = Uuid::new_v4();
        let shared = Arc::new(StdMutex::new(PtySharedState {
            buf: Vec::new(),
            truncated: false,
            exited: false,
            exited_at: None,
            exit_code: None,
            signal: None,
            stream_sink: None,
        }));
        let exit_notify = Arc::new(Notify::new());
        let writer_cancel = Arc::new(Notify::new());
        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel::<Vec<u8>>();

        #[cfg(unix)]
        let spawned = spawn_unix_pty_or_pipe(
            &cwd_canon,
            &command,
            &args,
            &env,
            base_env,
            cols,
            rows,
            Arc::clone(&shared),
            Arc::clone(&exit_notify),
            Arc::clone(&writer_cancel),
            stdin_rx,
        )?;
        #[cfg(not(unix))]
        let spawned = spawn_piped_command(
            &cwd_canon,
            &command,
            &args,
            &env,
            base_env,
            Arc::clone(&shared),
            Arc::clone(&exit_notify),
            Arc::clone(&writer_cancel),
            stdin_rx,
        )?;

        let entry = Arc::new(RemotePtyEntry {
            owner_client_id,
            shared,
            exit_notify,
            writer_cancel,
            stdin_tx,
            pgid: spawned.pgid,
            #[cfg(unix)]
            pty_master_fd: spawned.master_fd,
        });
        self.ptys.lock().await.insert(pty_id, entry);
        Ok(pty_id)
    }

    /// Read buffered output and current exit status of `pty_id`.
    pub async fn output(&self, pty_id: Uuid) -> Result<PtyOutputSnapshot, WireError> {
        let entry = self.get_entry(pty_id).await?;
        let st = entry.shared.lock().expect("pty lock");
        Ok(PtyOutputSnapshot {
            output: String::from_utf8_lossy(&st.buf).into_owned(),
            truncated: st.truncated,
            exit_code: st.exit_code,
            signal: st.signal.clone(),
        })
    }

    /// Wait until `pty_id` exits (optionally bounded by `timeout_ms`).
    pub async fn wait_for_exit(
        &self,
        pty_id: Uuid,
        timeout_ms: Option<u64>,
    ) -> Result<(Option<i32>, Option<String>), WireError> {
        let entry = self.get_entry(pty_id).await?;
        let wait_fut = async {
            loop {
                let notified = entry.exit_notify.notified();
                {
                    let st = entry.shared.lock().expect("pty lock");
                    if st.exited {
                        return (st.exit_code, st.signal.clone());
                    }
                }
                notified.await;
            }
        };
        if let Some(ms) = timeout_ms {
            tokio::time::timeout(std::time::Duration::from_millis(ms), wait_fut)
                .await
                .map_err(|_| {
                    WireError::new(
                        WireErrorCode::Internal,
                        format!("timed out waiting for remote PTY {pty_id} after {ms}ms"),
                    )
                })
        } else {
            Ok(wait_fut.await)
        }
    }

    /// Resize a PTY window if backed by a real Unix PTY.
    pub async fn resize(&self, pty_id: Uuid, cols: u16, rows: u16) -> Result<(), WireError> {
        let entry = self.get_entry(pty_id).await?;
        #[cfg(unix)]
        if let Some(fd) = entry.pty_master_fd.lock().expect("pty master lock").clone() {
            let ws = rustix::termios::Winsize {
                ws_row: rows.max(1),
                ws_col: cols.max(1),
                ws_xpixel: 0,
                ws_ypixel: 0,
            };
            let _ = rustix::termios::tcsetwinsize(fd.as_ref(), ws);
        }
        #[cfg(not(unix))]
        {
            let _ = (entry, cols, rows);
        }
        Ok(())
    }

    /// Write raw stdin bytes to `pty_id` (used by Mux v3 `StreamOpenMeta::RemotePty`).
    pub async fn write_input(&self, pty_id: Uuid, data: Vec<u8>) -> Result<(), WireError> {
        let entry = self.get_entry(pty_id).await?;
        let _ = entry.stdin_tx.send(data);
        Ok(())
    }

    /// Attach a live output stream receiver for `StreamOpenMeta::RemotePty`.
    pub async fn attach_stream(
        &self,
        pty_id: Uuid,
    ) -> Result<(Vec<u8>, mpsc::UnboundedReceiver<Vec<u8>>), WireError> {
        let entry = self.get_entry(pty_id).await?;
        let (tx, rx) = mpsc::unbounded_channel();
        let initial = {
            let mut st = entry.shared.lock().expect("pty lock");
            st.stream_sink = Some(tx);
            st.buf.clone()
        };
        Ok((initial, rx))
    }

    /// Terminate the process group for `pty_id`.
    pub async fn kill(&self, pty_id: Uuid) -> Result<(), WireError> {
        let entry = self.get_entry(pty_id).await?;
        entry.writer_cancel.notify_waiters();
        kill_pty_pgid(entry.pgid);
        Ok(())
    }

    /// Terminate (if still running) and remove `pty_id`.
    pub async fn release(&self, pty_id: Uuid) -> Result<(), WireError> {
        if let Some(entry) = self.ptys.lock().await.remove(&pty_id) {
            cleanup_pty_entry(&entry);
        }
        Ok(())
    }

    /// Terminate and remove all PTYs spawned by `client_id` (called when a Mux connection closes).
    pub async fn release_for_client(&self, client_id: Uuid) {
        let mut map = self.ptys.lock().await;
        let ids: Vec<Uuid> = map
            .iter()
            .filter(|(_, e)| e.owner_client_id == Some(client_id))
            .map(|(id, _)| *id)
            .collect();
        for id in ids {
            if let Some(entry) = map.remove(&id) {
                cleanup_pty_entry(&entry);
            }
        }
    }

    /// Terminate all active remote PTYs (called on daemon shutdown).
    pub async fn kill_all(&self) {
        let entries: Vec<Arc<RemotePtyEntry>> =
            self.ptys.lock().await.drain().map(|(_, v)| v).collect();
        for entry in entries {
            cleanup_pty_entry(&entry);
        }
    }

    async fn reap_stale_exited(&self) {
        let now = Instant::now();
        let mut map = self.ptys.lock().await;
        map.retain(|_, entry| {
            let st = entry.shared.lock().expect("pty lock");
            if let Some(exited_at) = st.exited_at
                && now.duration_since(exited_at) >= EXITED_PTY_REAP_TTL
            {
                entry.writer_cancel.notify_waiters();
                #[cfg(unix)]
                {
                    *entry.pty_master_fd.lock().expect("pty master lock") = None;
                }
                return false;
            }
            true
        });
    }

    async fn get_entry(&self, pty_id: Uuid) -> Result<Arc<RemotePtyEntry>, WireError> {
        self.ptys.lock().await.get(&pty_id).cloned().ok_or_else(|| {
            WireError::new(
                WireErrorCode::NotFound,
                format!("remote PTY {pty_id} not found"),
            )
        })
    }
}

fn cleanup_pty_entry(entry: &RemotePtyEntry) {
    entry.writer_cancel.notify_waiters();
    #[cfg(unix)]
    {
        *entry.pty_master_fd.lock().expect("pty master lock") = None;
    }
    kill_pty_pgid(entry.pgid);
}

struct SpawnedProcessMeta {
    pgid: Option<i32>,
    #[cfg(unix)]
    master_fd: Arc<StdMutex<Option<Arc<std::os::fd::OwnedFd>>>>,
}

#[cfg(unix)]
#[allow(clippy::too_many_arguments)]
fn spawn_unix_pty_or_pipe(
    cwd: &Path,
    command: &str,
    args: &[String],
    env: &[(String, String)],
    base_env: &HashMap<String, String>,
    cols: u16,
    rows: u16,
    shared: Arc<StdMutex<PtySharedState>>,
    exit_notify: Arc<Notify>,
    writer_cancel: Arc<Notify>,
    stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
) -> Result<SpawnedProcessMeta, WireError> {
    // Try opening a real Unix PTY first; fall back to piped stdio if `/dev/ptmx` is restricted.
    if let Ok((master_fd, slave_fd)) = open_unix_pty_pair(cols, rows) {
        let master_arc = Arc::new(master_fd);
        let master_slot = Arc::new(StdMutex::new(Some(Arc::clone(&master_arc))));
        let slave_in = slave_fd
            .try_clone()
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        let slave_out = slave_fd
            .try_clone()
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;

        let mut cmd = build_command(cwd, command, args, env, base_env);
        cmd.stdin(Stdio::from(slave_in))
            .stdout(Stdio::from(slave_out))
            .stderr(Stdio::from(slave_fd));
        unsafe {
            cmd.pre_exec(|| {
                let _ = rustix::process::setsid();
                let fd0 = std::os::fd::BorrowedFd::borrow_raw(0);
                let _ = rustix::process::ioctl_tiocsctty(fd0);
                Ok(())
            });
        }

        let mut child = cmd.spawn().map_err(|e| {
            WireError::new(
                WireErrorCode::AgentUnavailable,
                format!("failed spawning `{command}` in remote PTY: {e}"),
            )
        })?;
        let pgid = child.id().map(|pid| pid as i32);

        // Writer task: forward stdin_rx -> PTY master fd on blocking pool, exiting promptly on child exit.
        if let Ok(writer_fd) = master_arc.try_clone() {
            let mut writer_file = Some(std::fs::File::from(writer_fd));
            let mut rx = stdin_rx;
            let cancel_w = Arc::clone(&writer_cancel);
            tokio::spawn(async move {
                loop {
                    tokio::select! {
                        _ = cancel_w.notified() => break,
                        maybe = rx.recv() => match maybe {
                            Some(chunk) => {
                                if let Some(mut f) = writer_file.take() {
                                    let res = tokio::task::spawn_blocking(move || {
                                        let ok = f.write_all(&chunk).is_ok() && f.flush().is_ok();
                                        (f, ok)
                                    })
                                    .await;
                                    match res {
                                        Ok((f, true)) => writer_file = Some(f),
                                        _ => break,
                                    }
                                }
                            }
                            None => break,
                        }
                    }
                }
                drop(writer_file);
            });
        }

        // Reader thread: drain PTY master fd -> shared buffer + live stream sink
        let reader_handle = master_arc.as_ref().try_clone().ok().map(|reader_fd| {
            let shared_r = Arc::clone(&shared);
            tokio::task::spawn_blocking(move || {
                let mut reader = std::fs::File::from(reader_fd);
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => append_pty_bytes(&shared_r, &buf[..n]),
                    }
                }
            })
        });

        // Exit watcher: wait for child exit, drain reader, then release master FDs & stop writer
        let shared_e = Arc::clone(&shared);
        let notify_e = Arc::clone(&exit_notify);
        let cancel_e = Arc::clone(&writer_cancel);
        let master_slot_e = Arc::clone(&master_slot);
        tokio::spawn(async move {
            let status = child.wait().await.ok();
            cancel_e.notify_waiters();
            if let Some(rh) = reader_handle {
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), rh).await;
            }
            *master_slot_e.lock().expect("pty master lock") = None;
            record_exit_status(&shared_e, &notify_e, status);
        });

        return Ok(SpawnedProcessMeta {
            pgid,
            master_fd: master_slot,
        });
    }

    spawn_piped_command(
        cwd,
        command,
        args,
        env,
        base_env,
        shared,
        exit_notify,
        writer_cancel,
        stdin_rx,
    )
}

#[cfg(unix)]
fn open_unix_pty_pair(
    cols: u16,
    rows: u16,
) -> std::io::Result<(std::os::fd::OwnedFd, std::os::fd::OwnedFd)> {
    use rustix::pty::OpenptFlags;
    #[cfg(target_os = "linux")]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY | OpenptFlags::CLOEXEC;
    #[cfg(not(target_os = "linux"))]
    let flags = OpenptFlags::RDWR | OpenptFlags::NOCTTY;

    let master = rustix::pty::openpt(flags).map_err(std::io::Error::from)?;
    rustix::pty::grantpt(&master).map_err(std::io::Error::from)?;
    rustix::pty::unlockpt(&master).map_err(std::io::Error::from)?;

    let ws = rustix::termios::Winsize {
        ws_row: rows.max(1),
        ws_col: cols.max(1),
        ws_xpixel: 0,
        ws_ypixel: 0,
    };
    let _ = rustix::termios::tcsetwinsize(&master, ws);

    #[cfg(target_os = "linux")]
    let slave = rustix::pty::ioctl_tiocgptpeer(&master, OpenptFlags::RDWR | OpenptFlags::NOCTTY)
        .map_err(std::io::Error::from)?;

    #[cfg(not(target_os = "linux"))]
    let slave = {
        let name = rustix::pty::ptsname(&master, Vec::new()).map_err(std::io::Error::from)?;
        let path = name.to_string_lossy().into_owned();
        let file = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(path)?;
        std::os::fd::OwnedFd::from(file)
    };

    Ok((master, slave))
}

#[allow(clippy::too_many_arguments)]
fn spawn_piped_command(
    cwd: &Path,
    command: &str,
    args: &[String],
    env: &[(String, String)],
    base_env: &HashMap<String, String>,
    shared: Arc<StdMutex<PtySharedState>>,
    exit_notify: Arc<Notify>,
    writer_cancel: Arc<Notify>,
    mut stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
) -> Result<SpawnedProcessMeta, WireError> {
    let mut cmd = build_command(cwd, command, args, env, base_env);
    cmd.stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(unix)]
    unsafe {
        cmd.pre_exec(|| {
            let _ = rustix::process::setsid();
            Ok(())
        });
    }

    let mut child = cmd.spawn().map_err(|e| {
        WireError::new(
            WireErrorCode::AgentUnavailable,
            format!("failed spawning `{command}`: {e}"),
        )
    })?;
    let pgid = child.id().map(|pid| pid as i32);

    if let Some(mut stdin) = child.stdin.take() {
        let cancel_w = Arc::clone(&writer_cancel);
        tokio::spawn(async move {
            loop {
                tokio::select! {
                    _ = cancel_w.notified() => break,
                    maybe = stdin_rx.recv() => match maybe {
                        Some(chunk) => {
                            if stdin.write_all(&chunk).await.is_err() {
                                break;
                            }
                            let _ = stdin.flush().await;
                        }
                        None => break,
                    }
                }
            }
        });
    }
    let stdout_task = child.stdout.take().map(|mut out| {
        let s = Arc::clone(&shared);
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = out.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                append_pty_bytes(&s, &buf[..n]);
            }
        })
    });
    let stderr_task = child.stderr.take().map(|mut err| {
        let s = Arc::clone(&shared);
        tokio::spawn(async move {
            let mut buf = [0u8; 4096];
            while let Ok(n) = err.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                append_pty_bytes(&s, &buf[..n]);
            }
        })
    });

    tokio::spawn(async move {
        let status = child.wait().await.ok();
        writer_cancel.notify_waiters();
        if let Some(t) = stdout_task {
            let _ = t.await;
        }
        if let Some(t) = stderr_task {
            let _ = t.await;
        }
        record_exit_status(&shared, &exit_notify, status);
    });

    Ok(SpawnedProcessMeta {
        pgid,
        #[cfg(unix)]
        master_fd: Arc::new(StdMutex::new(None)),
    })
}

/// Returns true if `command` (with empty `args`) contains whitespace or POSIX shell metacharacters.
#[must_use]
pub fn needs_posix_shell(command: &str) -> bool {
    command.chars().any(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '|' | '&'
                    | ';'
                    | '<'
                    | '>'
                    | '('
                    | ')'
                    | '$'
                    | '`'
                    | '\\'
                    | '"'
                    | '\''
                    | '*'
                    | '?'
                    | '['
                    | ']'
                    | '~'
                    | '='
            )
    })
}

/// Host-bound or dangerous environment variable keys that must never be clobbered by a remote client.
#[must_use]
pub fn is_blocked_client_env_key(key: &str) -> bool {
    let upper = key.to_ascii_uppercase();
    matches!(
        upper.as_str(),
        "PATH"
            | "HOME"
            | "USER"
            | "LOGNAME"
            | "SHELL"
            | "PWD"
            | "OLDPWD"
            | "INIT_CWD"
            | "TMPDIR"
            | "TEMP"
            | "TMP"
            | "XDG_RUNTIME_DIR"
            | "LD_PRELOAD"
            | "LD_LIBRARY_PATH"
            | "LD_AUDIT"
            | "SSH_AUTH_SOCK"
            | "SSH_CONNECTION"
            | "SSH_CLIENT"
            | "SSH_TTY"
            | "VIRTUAL_ENV"
            | "CONDA_PREFIX"
            | "CONDA_DEFAULT_ENV"
    ) || upper.starts_with("DYLD_")
        || upper.starts_with("BASH_FUNC_")
}

fn build_command(
    cwd: &Path,
    command: &str,
    args: &[String],
    env: &[(String, String)],
    base_env: &HashMap<String, String>,
) -> Command {
    let mut cmd = if args.is_empty() && needs_posix_shell(command) {
        let mut sh = Command::new("sh");
        sh.args(["-c", command]);
        sh
    } else {
        let mut direct = Command::new(command);
        direct.args(args);
        direct
    };
    cmd.current_dir(cwd);
    for (k, v) in base_env {
        if k.eq_ignore_ascii_case("PWD") || k.eq_ignore_ascii_case("OLDPWD") {
            continue;
        }
        cmd.env(k, v);
    }
    for (k, v) in env {
        if is_blocked_client_env_key(k) {
            continue;
        }
        cmd.env(k, v);
    }
    cmd.env("PWD", cwd);
    cmd.env_remove("OLDPWD");
    cmd
}

fn append_pty_bytes(shared: &Arc<StdMutex<PtySharedState>>, bytes: &[u8]) {
    let mut st = shared.lock().expect("pty lock");
    if let Some(sink) = &st.stream_sink {
        let _ = sink.send(bytes.to_vec());
    }
    st.buf.extend_from_slice(bytes);
    if st.buf.len() > MAX_PTY_OUTPUT_BYTES {
        let excess = st.buf.len() - MAX_PTY_OUTPUT_BYTES;
        st.buf.drain(..excess);
        st.truncated = true;
    }
}

fn record_exit_status(
    shared: &Arc<StdMutex<PtySharedState>>,
    notify: &Arc<Notify>,
    status: Option<std::process::ExitStatus>,
) {
    let mut st = shared.lock().expect("pty lock");
    st.exited = true;
    st.exited_at = Some(Instant::now());
    if let Some(s) = status {
        st.exit_code = s.code();
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            st.signal = s.signal().map(|sig| format!("SIG{sig}"));
        }
    }
    st.stream_sink = None;
    drop(st);
    notify.notify_waiters();
}

fn kill_pty_pgid(pgid: Option<i32>) {
    #[cfg(unix)]
    if let Some(id) = pgid
        && let Some(pid) = rustix::process::Pid::from_raw(id)
    {
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::TERM);
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
    }
    #[cfg(not(unix))]
    {
        let _ = pgid;
    }
}

fn canonical_workspace_root(workspace: &str) -> Result<PathBuf, WireError> {
    let expanded = if let Some(rest) = workspace.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME")
    {
        PathBuf::from(home).join(rest)
    } else if workspace == "~"
        && let Some(home) = std::env::var_os("HOME")
    {
        PathBuf::from(home)
    } else {
        PathBuf::from(workspace)
    };
    std::fs::canonicalize(&expanded).map_err(|err| {
        WireError::new(
            WireErrorCode::WorkspaceMissing,
            format!("remote workspace `{workspace}` missing: {err}"),
        )
    })
}

fn allowed_roots(ws_canon: &Path, additional_directories: &[String]) -> Vec<PathBuf> {
    let mut roots = vec![ws_canon.to_path_buf()];
    for extra in additional_directories {
        let p = join_workspace_path(ws_canon, extra);
        if let Ok(c) = std::fs::canonicalize(p) {
            roots.push(c);
        }
    }
    roots
}

fn join_workspace_path(ws_canon: &Path, raw_path: &str) -> PathBuf {
    let p = Path::new(raw_path);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        ws_canon.join(p)
    }
}

fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[tokio::test]
    async fn confines_remote_fs_read_and_write_within_workspace() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let outside = dir.path().join("secret.txt");
        std::fs::create_dir_all(&ws).unwrap();
        std::fs::write(&outside, b"top-secret").unwrap();

        let ws_str = ws.display().to_string();
        remote_fs_write(
            ws_str.clone(),
            "src/hello.txt".into(),
            b"hello teleport".to_vec(),
            true,
            vec![],
        )
        .await
        .expect("confined write succeeds");

        let (bytes, truncated) = remote_fs_read(
            ws_str.clone(),
            "src/hello.txt".into(),
            None,
            None,
            vec![],
            false,
        )
        .await
        .expect("confined read succeeds");
        assert!(!truncated);
        assert_eq!(bytes, b"hello teleport");

        // Escape attempts must fail with WorkspaceBoundaryViolation
        let err = remote_fs_read(
            ws_str.clone(),
            "../secret.txt".into(),
            None,
            None,
            vec![],
            false,
        )
        .await
        .expect_err("must block parent traversal read");
        assert_eq!(err.code, WireErrorCode::WorkspaceBoundaryViolation);

        let err_w = remote_fs_write(ws_str, "../pwned.txt".into(), b"bad".to_vec(), true, vec![])
            .await
            .expect_err("must block parent traversal write");
        assert_eq!(err_w.code, WireErrorCode::WorkspaceBoundaryViolation);
    }

    #[tokio::test]
    async fn remote_pty_spawns_captures_output_and_exits() {
        let dir = tempdir().unwrap();
        let mgr = RemotePtyManager::new();
        let pty_id = mgr
            .spawn(
                dir.path().display().to_string(),
                "sh".into(),
                vec!["-c".into(), "printf 'hello-pty-42'".into()],
                vec![],
                80,
                24,
                &HashMap::new(),
                Some(dir.path().display().to_string()),
                vec![],
                None,
            )
            .await
            .expect("spawn remote pty");

        let (code, _sig) = mgr.wait_for_exit(pty_id, Some(5000)).await.expect("wait");
        assert_eq!(code, Some(0));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let snap = mgr.output(pty_id).await.expect("output");
        assert!(
            snap.output.contains("hello-pty-42"),
            "unexpected pty output: {:?}",
            snap.output
        );
        mgr.release(pty_id).await.expect("release");
    }

    #[tokio::test]
    async fn remote_pty_confines_cwd_to_workspace() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        let sub = ws.join("sub");
        let outside = dir.path().join("outside");
        std::fs::create_dir_all(&sub).unwrap();
        std::fs::create_dir_all(&outside).unwrap();

        let mgr = RemotePtyManager::new();
        let ws_str = ws.display().to_string();

        // Escape attempts must be rejected
        let err = mgr
            .spawn(
                "../outside".into(),
                "pwd".into(),
                vec![],
                vec![],
                80,
                24,
                &HashMap::new(),
                Some(ws_str.clone()),
                vec![],
                None,
            )
            .await
            .expect_err("must block cwd escape");
        assert_eq!(err.code, WireErrorCode::WorkspaceBoundaryViolation);

        // Relative subdir inside workspace must succeed
        let pty_id = mgr
            .spawn(
                "sub".into(),
                "pwd".into(),
                vec![],
                vec![],
                80,
                24,
                &HashMap::new(),
                Some(ws_str),
                vec![],
                None,
            )
            .await
            .expect("relative subdir succeeds");
        let (code, _) = mgr.wait_for_exit(pty_id, Some(5000)).await.unwrap();
        assert_eq!(code, Some(0));
        let snap = mgr.output(pty_id).await.unwrap();
        let canon_sub = std::fs::canonicalize(&sub).unwrap();
        assert!(
            snap.output.contains(&canon_sub.display().to_string()),
            "expected canon subdir {} in {:?}",
            canon_sub.display(),
            snap.output
        );
        mgr.release(pty_id).await.unwrap();
    }

    #[tokio::test]
    async fn remote_pty_sets_pwd_and_strips_laptop_env_and_runs_metachars() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(&ws).unwrap();
        let canon_ws = std::fs::canonicalize(&ws).unwrap();

        let mut base_env = HashMap::new();
        base_env.insert("PWD".into(), "/wrong/daemon/home".into());
        base_env.insert("HOME".into(), "/remote/home".into());
        if let Ok(sys_path) = std::env::var("PATH") {
            base_env.insert("PATH".into(), sys_path);
        }

        let client_env = vec![
            ("PATH".into(), "/Users/alice/fake/homebrew".into()),
            ("HOME".into(), "/Users/alice".into()),
            ("PWD".into(), "/Users/alice/laptop-project".into()),
            ("CUSTOM_TELEPORT_VAR".into(), "ok-42".into()),
        ];

        let mgr = RemotePtyManager::new();
        // Also test single-token shell expression with pipe (no spaces!)
        let pty_id = mgr
            .spawn(
                ws.display().to_string(),
                "printf \"$PWD|$HOME|$CUSTOM_TELEPORT_VAR\"|cat".into(),
                vec![],
                client_env,
                80,
                24,
                &base_env,
                Some(ws.display().to_string()),
                vec![],
                None,
            )
            .await
            .expect("spawn metachar command");
        let (code, _) = mgr.wait_for_exit(pty_id, Some(5000)).await.unwrap();
        assert_eq!(code, Some(0));
        let snap = mgr.output(pty_id).await.unwrap();
        let expected = format!("{}|/remote/home|ok-42", canon_ws.display());
        assert!(
            snap.output.contains(&expected),
            "expected `{expected}` in {:?}",
            snap.output
        );
        mgr.release(pty_id).await.unwrap();

        // Also test single-token pipe with zero spaces at all
        let pty2 = mgr
            .spawn(
                ws.display().to_string(),
                "echo|wc".into(),
                vec![],
                vec![],
                80,
                24,
                &base_env,
                Some(ws.display().to_string()),
                vec![],
                None,
            )
            .await
            .expect("spawn zero-space pipe");
        let (code2, _) = mgr.wait_for_exit(pty2, Some(5000)).await.unwrap();
        assert_eq!(code2, Some(0));
        mgr.release(pty2).await.unwrap();
    }

    #[tokio::test]
    async fn remote_pty_releases_client_owned_entries_on_disconnect() {
        let dir = tempdir().unwrap();
        let mgr = RemotePtyManager::new();
        let client_a = Uuid::new_v4();
        let client_b = Uuid::new_v4();
        let pty_a = mgr
            .spawn(
                dir.path().display().to_string(),
                "sleep".into(),
                vec!["30".into()],
                vec![],
                80,
                24,
                &HashMap::new(),
                None,
                vec![],
                Some(client_a),
            )
            .await
            .unwrap();
        let pty_b = mgr
            .spawn(
                dir.path().display().to_string(),
                "echo".into(),
                vec!["stay".into()],
                vec![],
                80,
                24,
                &HashMap::new(),
                None,
                vec![],
                Some(client_b),
            )
            .await
            .unwrap();

        mgr.release_for_client(client_a).await;
        assert!(mgr.output(pty_a).await.is_err());
        assert!(mgr.output(pty_b).await.is_ok());
        mgr.release(pty_b).await.unwrap();
    }

    #[tokio::test]
    async fn remote_fs_read_bounds_offset_and_limit_and_grep_confines() {
        let dir = tempdir().unwrap();
        let ws = dir.path().join("ws");
        std::fs::create_dir_all(ws.join("src")).unwrap();
        std::fs::write(ws.join("src/a.rs"), "alpha\nbeta needle\ngamma\n").unwrap();
        std::fs::write(dir.path().join("outside.txt"), "secret needle\n").unwrap();

        let (slice, truncated) = remote_fs_read(
            ws.display().to_string(),
            "src/a.rs".into(),
            Some(6),
            Some(4),
            vec![],
            false,
        )
        .await
        .unwrap();
        assert_eq!(slice, b"beta");
        assert!(truncated);

        let (matches, grep_trunc) = remote_fs_grep(
            ws.display().to_string(),
            None,
            "needle".into(),
            Some("*.rs".into()),
            false,
            10,
            vec![],
        )
        .await
        .unwrap();
        assert!(!grep_trunc);
        assert_eq!(matches.len(), 1);
        assert_eq!(matches[0].path, "src/a.rs");
        assert_eq!(matches[0].line, 2);
        assert!(matches[0].text.contains("beta needle"));

        let err = remote_fs_grep(
            ws.display().to_string(),
            Some("../outside.txt".into()),
            "needle".into(),
            None,
            false,
            10,
            vec![],
        )
        .await
        .expect_err("grep must reject escape path");
        assert_eq!(err.code, WireErrorCode::WorkspaceBoundaryViolation);
    }
}
