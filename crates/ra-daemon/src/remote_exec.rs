use crate::workspace::{is_within_roots, search_workspace_files};
use ra_proto::{RemoteFileMatch, WireError, WireErrorCode};
use std::collections::HashMap;
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex as StdMutex};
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
        let raw = std::fs::read(&canon)
            .map_err(|e| WireError::new(WireErrorCode::Internal, e.to_string()))?;
        let start = offset.unwrap_or(0).min(raw.len() as u64) as usize;
        let max_len = limit
            .map(|l| (l as usize).min(MAX_REMOTE_FS_READ_BYTES))
            .unwrap_or(MAX_REMOTE_FS_READ_BYTES);
        let remaining = raw.len().saturating_sub(start);
        let take = remaining.min(max_len);
        let truncated = remaining > take;
        Ok((raw[start..start + take].to_vec(), truncated))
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

/// List immediate directory entries inside a confined path within `workspace`.
pub async fn remote_fs_list(
    workspace: String,
    path: String,
    max_entries: usize,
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
            resolve_confined_read_path(&workspace, &path, &[], false)?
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
    exit_code: Option<i32>,
    signal: Option<String>,
    stream_sink: Option<mpsc::UnboundedSender<Vec<u8>>>,
}

struct RemotePtyEntry {
    shared: Arc<StdMutex<PtySharedState>>,
    exit_notify: Arc<Notify>,
    stdin_tx: mpsc::UnboundedSender<Vec<u8>>,
    pgid: Option<i32>,
    #[cfg(unix)]
    pty_master_fd: Option<Arc<std::os::fd::OwnedFd>>,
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
    ) -> Result<Uuid, WireError> {
        let cwd_canon = canonical_workspace_root(&cwd)?;
        let pty_id = Uuid::new_v4();
        let shared = Arc::new(StdMutex::new(PtySharedState {
            buf: Vec::new(),
            truncated: false,
            exited: false,
            exit_code: None,
            signal: None,
            stream_sink: None,
        }));
        let exit_notify = Arc::new(Notify::new());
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
            stdin_rx,
        )?;

        let entry = Arc::new(RemotePtyEntry {
            shared,
            exit_notify,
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
        if let Some(fd) = &entry.pty_master_fd {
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
        kill_pty_pgid(entry.pgid);
        Ok(())
    }

    /// Terminate (if still running) and remove `pty_id`.
    pub async fn release(&self, pty_id: Uuid) -> Result<(), WireError> {
        if let Some(entry) = self.ptys.lock().await.remove(&pty_id) {
            kill_pty_pgid(entry.pgid);
        }
        Ok(())
    }

    /// Terminate all active remote PTYs (called on daemon shutdown).
    pub async fn kill_all(&self) {
        let entries: Vec<Arc<RemotePtyEntry>> =
            self.ptys.lock().await.drain().map(|(_, v)| v).collect();
        for entry in entries {
            kill_pty_pgid(entry.pgid);
        }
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

struct SpawnedProcessMeta {
    pgid: Option<i32>,
    #[cfg(unix)]
    master_fd: Option<Arc<std::os::fd::OwnedFd>>,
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
    stdin_rx: mpsc::UnboundedReceiver<Vec<u8>>,
) -> Result<SpawnedProcessMeta, WireError> {
    // Try opening a real Unix PTY first; fall back to piped stdio if `/dev/ptmx` is restricted.
    if let Ok((master_fd, slave_fd)) = open_unix_pty_pair(cols, rows) {
        let master_arc = Arc::new(master_fd);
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

        // Writer thread: forward stdin_rx -> PTY master fd
        if let Ok(writer_fd) = master_arc.try_clone() {
            let mut writer_file = std::fs::File::from(writer_fd);
            let mut rx = stdin_rx;
            tokio::spawn(async move {
                while let Some(chunk) = rx.recv().await {
                    let _ = writer_file.write_all(&chunk);
                    let _ = writer_file.flush();
                }
            });
        }

        // Reader thread: drain PTY master fd -> shared buffer + live stream sink
        let reader_handle = master_arc.as_ref().try_clone().ok().map(|reader_fd| {
            let shared_r = Arc::clone(&shared);
            tokio::task::spawn_blocking(move || {
                use std::io::Read;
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

        // Exit watcher: wait for child exit and brief drain of PTY reader before notifying waiters
        let shared_e = Arc::clone(&shared);
        let notify_e = Arc::clone(&exit_notify);
        tokio::spawn(async move {
            let status = child.wait().await.ok();
            if let Some(rh) = reader_handle {
                let _ = tokio::time::timeout(std::time::Duration::from_millis(500), rh).await;
            }
            record_exit_status(&shared_e, &notify_e, status);
        });

        return Ok(SpawnedProcessMeta {
            pgid,
            master_fd: Some(master_arc),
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
        tokio::spawn(async move {
            while let Some(chunk) = stdin_rx.recv().await {
                if stdin.write_all(&chunk).await.is_err() {
                    break;
                }
                let _ = stdin.flush().await;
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
        master_fd: None,
    })
}

fn build_command(
    cwd: &Path,
    command: &str,
    args: &[String],
    env: &[(String, String)],
    base_env: &HashMap<String, String>,
) -> Command {
    let mut cmd = if args.is_empty() && command.contains(char::is_whitespace) {
        let mut sh = Command::new("sh");
        sh.args(["-lc", command]);
        sh
    } else {
        let mut direct = Command::new(command);
        direct.args(args);
        direct
    };
    cmd.current_dir(cwd);
    for (k, v) in base_env {
        cmd.env(k, v);
    }
    for (k, v) in env {
        cmd.env(k, v);
    }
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
            )
            .await
            .expect("spawn remote pty");

        let (code, _sig) = mgr.wait_for_exit(pty_id, Some(5000)).await.expect("wait");
        assert_eq!(code, Some(0));
        // Brief yield so PTY reader drains final bytes
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        let snap = mgr.output(pty_id).await.expect("output");
        assert!(
            snap.output.contains("hello-pty-42"),
            "unexpected pty output: {:?}",
            snap.output
        );
        mgr.release(pty_id).await.expect("release");
    }
}
