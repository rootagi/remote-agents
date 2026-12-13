use crate::attachments::AttachmentManager;
use crate::audit::AuditLog;
use crate::auth::{logout_provider, probe_auth_status};
use crate::broker::{BrokerChannelTable, BrokerManager, ClientBrokerLink, dispatch_broker_frame};
use crate::installer::install_agent_on_host;
use crate::remote_exec::{
    RemotePtyManager, remote_fs_grep, remote_fs_list, remote_fs_read, remote_fs_search,
    remote_fs_write,
};
use crate::session_mgr::SessionManager;
use crate::snapshots::WorkspaceSnapshotter;
use crate::store::SessionStore;
use crate::supervisor::{inspect_host_env, probe_login_env};
use crate::workspace::{inspect_git_diff, inspect_workspace, search_workspace_files};
use crate::worktree::WorktreeManager;
use ra_proto::{
    AuditAction, ChannelKind, DaemonRequest, DaemonResponse, DaemonStatusInfo, FrameType,
    MUX_PROTOCOL_VERSION, MuxFrame, RpcEnvelope, RpcReply, WireError, read_frame, write_frame,
};
use sha2::{Digest, Sha256};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicU32;
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{Mutex, broadcast, mpsc, watch};
use tracing::{error, info, warn};
use uuid::Uuid;

/// Compute SHA-256 hex digest of the currently executing `remote-agentsd` binary (cached once per process).
#[must_use]
pub fn compute_current_exe_sha256() -> Option<String> {
    static CACHED: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    CACHED
        .get_or_init(|| {
            let exe = std::env::current_exe().ok()?;
            let bytes = std::fs::read(exe).ok()?;
            let digest = Sha256::digest(&bytes);
            Some(digest.iter().map(|b| format!("{b:02x}")).collect())
        })
        .clone()
}

/// Compute a stable per-host identifier so shared network `$HOME` directories never collide.
#[must_use]
pub fn compute_host_id() -> String {
    let raw = std::fs::read_to_string("/etc/machine-id")
        .or_else(|_| std::fs::read_to_string("/etc/hostname"))
        .unwrap_or_else(|_| "unknown-host".to_string());
    let digest = Sha256::digest(raw.trim().as_bytes());
    digest.iter().take(6).map(|b| format!("{b:02x}")).collect()
}

/// Default `0600` Unix domain socket location under `$XDG_RUNTIME_DIR` (or `$HOME/.local/state`).
#[must_use]
pub fn daemon_socket_path() -> PathBuf {
    let host_id = compute_host_id();
    let base = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("remote-agents").join(host_id).join("daemon.sock")
}

/// Default isolated worktrees directory under `$XDG_DATA_HOME` (or `$HOME/.local/share`).
#[must_use]
pub fn default_worktrees_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".local/share"))
        .join("remote-agents")
        .join("worktrees")
}

/// Optional runtime path overrides used by embedded tests.
#[derive(Debug, Clone, Default)]
pub struct DaemonServerConfig {
    pub worktrees_dir: Option<PathBuf>,
    pub attachments_dir: Option<PathBuf>,
    pub audit_log_path: Option<PathBuf>,
}

/// Run the persistent user daemon Unix domain socket server until shutdown.
pub async fn run_daemon_server(socket_path: PathBuf, db_path: PathBuf) -> anyhow::Result<()> {
    run_daemon_server_with_config(socket_path, db_path, DaemonServerConfig::default()).await
}

/// Run the daemon server with explicit storage/worktree/audit path overrides.
pub async fn run_daemon_server_with_config(
    socket_path: PathBuf,
    db_path: PathBuf,
    cfg: DaemonServerConfig,
) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent() {
        ra_config::ensure_private_dir(parent)?;
    }
    if socket_path.exists() {
        let _ = std::fs::remove_file(&socket_path);
    }

    let store = Arc::new(SessionStore::open(&db_path)?);
    let now_ms = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let orphans = store.mark_orphans_interrupted(now_ms)?;
    if orphans > 0 {
        warn!(
            orphans,
            "marked orphaned sessions from prior run as interrupted"
        );
    }

    let host_id = compute_host_id();
    let hostname = std::fs::read_to_string("/etc/hostname")
        .map(|s| s.trim().to_string())
        .unwrap_or_else(|_| "linux".into());
    #[cfg(unix)]
    let actor_uid = rustix::process::getuid().as_raw();
    #[cfg(not(unix))]
    let actor_uid = 0;

    let db_dir = db_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| PathBuf::from("."));
    let audit_path = cfg
        .audit_log_path
        .unwrap_or_else(|| db_dir.join("audit.jsonl"));
    let attachments_dir = cfg
        .attachments_dir
        .unwrap_or_else(|| db_dir.join("attachments"));
    let snapshots_dir = db_dir.join("snapshots");
    let worktrees_dir = cfg.worktrees_dir.unwrap_or_else(default_worktrees_dir);

    let audit = Arc::new(AuditLog::open(audit_path, host_id.clone(), actor_uid)?);
    let broker = Arc::new(BrokerManager::new());
    let attachments = Arc::new(AttachmentManager::new(attachments_dir));
    let snapshots = Arc::new(WorkspaceSnapshotter::new(snapshots_dir));
    let worktrees = Arc::new(WorktreeManager::new(worktrees_dir));
    let remote_ptys = Arc::new(RemotePtyManager::new());

    let probed_env = probe_login_env().await;
    let env_status = inspect_host_env(&probed_env).await;
    let mgr = Arc::new(SessionManager::new(
        store,
        probed_env,
        Arc::clone(&broker),
        Arc::clone(&attachments),
        Arc::clone(&snapshots),
        Arc::clone(&audit),
        actor_uid,
    ));
    {
        let mgr_for_refresh = Arc::clone(&mgr);
        mgr.ephemeral_auth()
            .set_refresh_callback(Arc::new(move |session_id, agent_id, files| {
                let mgr_inner = Arc::clone(&mgr_for_refresh);
                tokio::spawn(async move {
                    mgr_inner
                        .send_live_event_to_controller(
                            session_id,
                            ra_proto::NormalizedSessionEvent::IdentityBundleRefreshed {
                                agent_id,
                                files,
                            },
                        )
                        .await;
                });
            }))
            .await;
    }

    let listener = UnixListener::bind(&socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))?;
    }

    info!(socket = %socket_path.display(), "remote-agentsd listening");

    let (shutdown_tx, mut shutdown_rx) = watch::channel(false);
    let binary_sha256 = Arc::new(tokio::sync::OnceCell::new());
    {
        let cell = Arc::clone(&binary_sha256);
        tokio::spawn(async move {
            let sha = tokio::task::spawn_blocking(compute_current_exe_sha256)
                .await
                .ok()
                .flatten();
            let _ = cell.set(sha);
        });
    }

    let ctx = DaemonContext {
        mgr,
        broker,
        attachments,
        worktrees,
        remote_ptys,
        audit,
        socket_path: socket_path.clone(),
        host_id,
        hostname,
        actor_uid,
        env_status,
        binary_sha256,
        shutdown_tx,
    };

    loop {
        tokio::select! {
            _ = shutdown_rx.changed() => {
                if *shutdown_rx.borrow() {
                    info!("shutting down remote-agentsd");
                    break;
                }
            }
            res = listener.accept() => {
                match res {
                    Ok((stream, _addr)) => {
                        if !verify_peer_uid(&stream) {
                            warn!("rejected Unix socket connection from mismatched UID");
                            continue;
                        }
                        let ctx = ctx.clone();
                        tokio::spawn(async move {
                            let (r, w) = stream.into_split();
                            if let Err(err) = handle_mux_connection(r, w, ctx).await {
                                error!(%err, "client mux connection error");
                            }
                        });
                    }
                    Err(err) => {
                        error!(%err, "accept failed");
                    }
                }
            }
        }
    }

    ctx.remote_ptys.kill_all().await;
    ctx.mgr.ephemeral_auth().cleanup_all().await;
    let _ = std::fs::remove_file(&socket_path);
    Ok(())
}

/// Bridge stdin/stdout directly to the running daemon Unix domain socket.
pub async fn run_stdio_bridge(socket_path: &Path) -> anyhow::Result<()> {
    use tokio::io::AsyncWriteExt;

    let mut sock = UnixStream::connect(socket_path).await?;
    let mut stdin = tokio::io::stdin();
    let mut stdout = tokio::io::stdout();
    let (mut sr, mut sw) = sock.split();

    let in_to_sock = async {
        let res = tokio::io::copy(&mut stdin, &mut sw).await;
        let _ = sw.shutdown().await;
        res
    };
    let sock_to_out = async {
        let res = tokio::io::copy(&mut sr, &mut stdout).await;
        let _ = stdout.flush().await;
        res
    };

    tokio::pin!(in_to_sock);
    tokio::pin!(sock_to_out);

    tokio::select! {
        res = &mut sock_to_out => {
            res?;
        }
        res = &mut in_to_sock => {
            if let Err(err) = res && err.kind() != std::io::ErrorKind::BrokenPipe {
                return Err(err.into());
            }
            sock_to_out.await?;
        }
    }
    Ok(())
}

/// Send a single control RPC to the daemon Unix socket (used by `status` / `stop`).
pub async fn send_single_control_request(
    socket_path: &Path,
    req: DaemonRequest,
) -> anyhow::Result<DaemonResponse> {
    let mut stream = UnixStream::connect(socket_path).await?;
    let (mut r, mut w) = stream.split();

    let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION)?;
    write_frame(&mut w, &hello).await?;
    let _daemon_hello = read_frame(&mut r).await?;

    let env = RpcEnvelope {
        request_id: 1,
        request: req,
    };
    let frame = MuxFrame::encode(0, FrameType::ControlRequest, &env)?;
    write_frame(&mut w, &frame).await?;

    while let Some(reply_frame) = read_frame(&mut r).await? {
        if reply_frame.frame_type == FrameType::ControlResponse {
            let reply: RpcReply = reply_frame.decode()?;
            return reply.response.map_err(|e| anyhow::anyhow!("{e}"));
        }
    }
    anyhow::bail!("daemon closed connection before replying")
}

#[derive(Clone)]
struct DaemonContext {
    mgr: Arc<SessionManager>,
    broker: Arc<BrokerManager>,
    attachments: Arc<AttachmentManager>,
    worktrees: Arc<WorktreeManager>,
    remote_ptys: Arc<RemotePtyManager>,
    audit: Arc<AuditLog>,
    socket_path: PathBuf,
    host_id: String,
    hostname: String,
    actor_uid: u32,
    env_status: ra_proto::HostEnvStatus,
    binary_sha256: Arc<tokio::sync::OnceCell<Option<String>>>,
    shutdown_tx: watch::Sender<bool>,
}

async fn handle_mux_connection<R, W>(
    mut reader: R,
    mut writer: W,
    ctx: DaemonContext,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let client_id = Uuid::new_v4();
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MuxFrame>();
    let writer_task = tokio::spawn(async move {
        while let Some(frame) = out_rx.recv().await {
            if write_frame(&mut writer, &frame).await.is_err() {
                break;
            }
        }
    });

    ctx.mgr
        .register_client_sink(client_id, out_tx.clone())
        .await;

    let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION)?;
    let _ = out_tx.send(hello);

    let attached_tasks: Arc<Mutex<HashMap<Uuid, tokio::task::JoinHandle<()>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let broker_channels: BrokerChannelTable = Arc::new(Mutex::new(HashMap::new()));
    let next_even_channel = Arc::new(AtomicU32::new(2));
    let mut client_stream_routes: HashMap<u32, ClientStreamRoute> = HashMap::new();

    while let Some(frame) = read_frame(&mut reader).await? {
        match frame.frame_type {
            FrameType::Hello => {}
            FrameType::Ping => {
                let _ = out_tx.send(MuxFrame::encode(0, FrameType::Pong, &())?);
            }
            FrameType::ControlRequest => {
                let env: RpcEnvelope = frame.decode()?;
                let ctx_c = ctx.clone();
                let out_c = out_tx.clone();
                let tasks_c = Arc::clone(&attached_tasks);
                let link = ClientBrokerLink {
                    client_id,
                    mux_out_tx: out_tx.clone(),
                    next_even_channel: Arc::clone(&next_even_channel),
                    channels: Arc::clone(&broker_channels),
                };
                // Dispatch RPC concurrently so AttachmentCommit / slow commands never stall the mux reader!
                tokio::spawn(async move {
                    let response =
                        dispatch_request(client_id, env.request, &ctx_c, &out_c, &tasks_c, link)
                            .await;
                    let reply = RpcReply {
                        request_id: env.request_id,
                        response,
                    };
                    if let Ok(reply_frame) = MuxFrame::encode(0, FrameType::ControlResponse, &reply)
                    {
                        let _ = out_c.send(reply_frame);
                    }
                });
            }
            FrameType::StreamOpen => match ChannelKind::classify(frame.channel_id) {
                ChannelKind::DaemonBroker => {
                    let _ = dispatch_broker_frame(&broker_channels, &frame).await;
                }
                ChannelKind::ClientData => match frame.decode::<ra_proto::StreamOpenMeta>() {
                    Ok(ra_proto::StreamOpenMeta::AttachmentUpload { .. }) => {
                        client_stream_routes
                            .insert(frame.channel_id, ClientStreamRoute::Attachment);
                        ctx.attachments
                            .handle_stream_open(frame.channel_id, &frame)
                            .await;
                    }
                    Ok(ra_proto::StreamOpenMeta::RemotePty { pty_id }) => {
                        match ctx.remote_ptys.attach_stream(pty_id).await {
                            Ok((initial, mut rx)) => {
                                client_stream_routes
                                    .insert(frame.channel_id, ClientStreamRoute::RemotePty(pty_id));
                                let ch = frame.channel_id;
                                let tx = out_tx.clone();
                                tokio::spawn(async move {
                                    if !initial.is_empty()
                                        && let Ok(f) =
                                            MuxFrame::raw(ch, FrameType::StreamData, initial)
                                    {
                                        let _ = tx.send(f);
                                    }
                                    while let Some(chunk) = rx.recv().await {
                                        if let Ok(f) =
                                            MuxFrame::raw(ch, FrameType::StreamData, chunk)
                                            && tx.send(f).is_err()
                                        {
                                            break;
                                        }
                                    }
                                    if let Ok(close) =
                                        MuxFrame::raw(ch, FrameType::StreamClose, Vec::new())
                                    {
                                        let _ = tx.send(close);
                                    }
                                });
                            }
                            Err(err) => {
                                if let Ok(ef) = MuxFrame::encode(
                                    frame.channel_id,
                                    FrameType::StreamError,
                                    &err.to_string(),
                                ) {
                                    let _ = out_tx.send(ef);
                                }
                            }
                        }
                    }
                    Ok(ra_proto::StreamOpenMeta::TcpTunnel { remote_port, .. }) => {
                        let ch = frame.channel_id;
                        let tx = out_tx.clone();
                        let (in_tx, mut in_rx) = mpsc::unbounded_channel::<Vec<u8>>();
                        client_stream_routes.insert(ch, ClientStreamRoute::TcpTunnel(in_tx));
                        tokio::spawn(async move {
                            use tokio::io::{AsyncReadExt, AsyncWriteExt};
                            match tokio::net::TcpStream::connect(("127.0.0.1", remote_port)).await {
                                Ok(stream) => {
                                    let (mut r, mut w) = stream.into_split();
                                    let writer = tokio::spawn(async move {
                                        while let Some(chunk) = in_rx.recv().await {
                                            if w.write_all(&chunk).await.is_err() {
                                                break;
                                            }
                                        }
                                        let _ = w.shutdown().await;
                                    });
                                    let mut buf = vec![0u8; 32 * 1024];
                                    loop {
                                        match r.read(&mut buf).await {
                                            Ok(0) | Err(_) => break,
                                            Ok(n) => {
                                                if let Ok(f) = MuxFrame::raw(
                                                    ch,
                                                    FrameType::StreamData,
                                                    buf[..n].to_vec(),
                                                ) && tx.send(f).is_err()
                                                {
                                                    break;
                                                }
                                            }
                                        }
                                    }
                                    writer.abort();
                                    if let Ok(close) =
                                        MuxFrame::raw(ch, FrameType::StreamClose, Vec::new())
                                    {
                                        let _ = tx.send(close);
                                    }
                                }
                                Err(err) => {
                                    if let Ok(ef) = MuxFrame::encode(
                                        ch,
                                        FrameType::StreamError,
                                        &format!(
                                            "failed connecting to remote 127.0.0.1:{remote_port}: {err}"
                                        ),
                                    ) {
                                        let _ = tx.send(ef);
                                    }
                                }
                            }
                        });
                    }
                    _ => {}
                },
                ChannelKind::Control => {}
            },
            FrameType::StreamData => match ChannelKind::classify(frame.channel_id) {
                ChannelKind::DaemonBroker => {
                    let _ = dispatch_broker_frame(&broker_channels, &frame).await;
                }
                ChannelKind::ClientData => match client_stream_routes.get(&frame.channel_id) {
                    Some(ClientStreamRoute::RemotePty(pty_id)) => {
                        let _ = ctx.remote_ptys.write_input(*pty_id, frame.payload).await;
                    }
                    Some(ClientStreamRoute::TcpTunnel(tx)) => {
                        let _ = tx.send(frame.payload);
                    }
                    Some(ClientStreamRoute::Attachment) | None => {
                        ctx.attachments
                            .handle_stream_data(frame.channel_id, &frame.payload)
                            .await;
                    }
                },
                ChannelKind::Control => {}
            },
            FrameType::StreamClose => match ChannelKind::classify(frame.channel_id) {
                ChannelKind::DaemonBroker => {
                    let _ = dispatch_broker_frame(&broker_channels, &frame).await;
                }
                ChannelKind::ClientData => match client_stream_routes.remove(&frame.channel_id) {
                    Some(ClientStreamRoute::RemotePty(_))
                    | Some(ClientStreamRoute::TcpTunnel(_)) => {}
                    Some(ClientStreamRoute::Attachment) | None => {
                        ctx.attachments.handle_stream_close(frame.channel_id).await;
                    }
                },
                ChannelKind::Control => {}
            },
            FrameType::StreamError => match ChannelKind::classify(frame.channel_id) {
                ChannelKind::DaemonBroker => {
                    let _ = dispatch_broker_frame(&broker_channels, &frame).await;
                }
                ChannelKind::ClientData => match client_stream_routes.remove(&frame.channel_id) {
                    Some(ClientStreamRoute::RemotePty(_))
                    | Some(ClientStreamRoute::TcpTunnel(_)) => {}
                    Some(ClientStreamRoute::Attachment) | None => {
                        let reason = frame
                            .decode::<String>()
                            .unwrap_or_else(|_| "upload aborted".into());
                        ctx.attachments
                            .handle_stream_error(frame.channel_id, reason)
                            .await;
                    }
                },
                ChannelKind::Control => {}
            },
            FrameType::Pong | FrameType::ControlResponse | FrameType::SessionEvent => {}
        }
    }

    ctx.mgr.unregister_client(client_id).await;
    for (_, handle) in attached_tasks.lock().await.drain() {
        handle.abort();
    }
    drop(out_tx);
    let _ = writer_task.await;
    Ok(())
}

async fn dispatch_request(
    client_id: Uuid,
    req: DaemonRequest,
    ctx: &DaemonContext,
    out_tx: &mpsc::UnboundedSender<MuxFrame>,
    attached_tasks: &Arc<Mutex<HashMap<Uuid, tokio::task::JoinHandle<()>>>>,
    broker_link: ClientBrokerLink,
) -> Result<DaemonResponse, WireError> {
    match req {
        DaemonRequest::Ping => Ok(DaemonResponse::Pong {
            version: env!("CARGO_PKG_VERSION").to_string(),
        }),
        DaemonRequest::Status => {
            let active_sessions = ctx.mgr.active_count().await;
            let binary_sha256 = ctx
                .binary_sha256
                .get_or_init(|| async {
                    tokio::task::spawn_blocking(compute_current_exe_sha256)
                        .await
                        .ok()
                        .flatten()
                })
                .await
                .clone();
            Ok(DaemonResponse::Status(DaemonStatusInfo {
                daemon_version: env!("CARGO_PKG_VERSION").to_string(),
                host_id: ctx.host_id.clone(),
                hostname: ctx.hostname.clone(),
                uid: ctx.actor_uid,
                pid: std::process::id(),
                socket_path: ctx.socket_path.display().to_string(),
                active_sessions,
                env_status: ctx.env_status.clone(),
                binary_sha256,
            }))
        }
        DaemonRequest::Shutdown => {
            let _ = ctx.shutdown_tx.send(true);
            Ok(DaemonResponse::ShutdownAck)
        }
        DaemonRequest::WorkspaceInspect { path } => {
            Ok(DaemonResponse::Workspace(inspect_workspace(&path).await))
        }
        DaemonRequest::AgentPreflight {
            agent_id,
            command,
            args,
            env_allowlist,
            protocol_preference,
        } => Ok(DaemonResponse::AgentPreflight(
            ctx.mgr
                .preflight(
                    &agent_id,
                    &command,
                    &args,
                    &env_allowlist,
                    protocol_preference,
                )
                .await,
        )),
        DaemonRequest::AgentInstall {
            agent_id,
            command,
            npm_package,
            binary_url,
            sha256,
        } => Ok(DaemonResponse::AgentInstalled(
            install_agent_on_host(
                &agent_id,
                &command,
                npm_package.as_deref(),
                binary_url.as_deref(),
                sha256.as_deref(),
                ctx.mgr.probed_env(),
            )
            .await,
        )),
        DaemonRequest::AuthStatus {
            agent_id,
            command,
            args,
            env_allowlist,
        } => {
            let res = probe_auth_status(
                &agent_id,
                &command,
                &args,
                &env_allowlist,
                ctx.mgr.probed_env(),
            )
            .await;
            let _ = ctx.audit.record(
                &client_id.to_string(),
                AuditAction::AuthStatus,
                None,
                format!("agent={agent_id} authenticated={}", res.authenticated),
            );
            Ok(DaemonResponse::AuthStatus(res))
        }
        DaemonRequest::AuthLogout { agent_id } => {
            let (cleared_paths, message) = logout_provider(&agent_id, ctx.mgr.probed_env()).await;
            let _ = ctx.audit.record(
                &client_id.to_string(),
                AuditAction::AuthLogout,
                None,
                format!("agent={agent_id} cleared={}", cleared_paths.len()),
            );
            Ok(DaemonResponse::AuthLoggedOut {
                agent_id,
                cleared_paths,
                message,
            })
        }
        DaemonRequest::SessionCreate {
            agent_id,
            command,
            args,
            cwd,
            additional_directories,
            permission_mode,
            extra_env,
            protocol_preference,
            requested_session_id,
            auth_mode,
            native_codex,
        } => {
            let summary = ctx
                .mgr
                .create_session(
                    client_id,
                    agent_id,
                    command,
                    args,
                    cwd,
                    additional_directories,
                    permission_mode,
                    extra_env,
                    protocol_preference,
                    requested_session_id,
                    auth_mode,
                    native_codex,
                )
                .await?;
            Ok(DaemonResponse::SessionCreated(summary))
        }
        DaemonRequest::SessionResume {
            session_id,
            command,
            args,
            additional_directories,
            permission_mode,
            extra_env,
            protocol_preference,
            auth_mode,
            native_codex,
        } => {
            let summary = ctx
                .mgr
                .resume_session(
                    client_id,
                    session_id,
                    command,
                    args,
                    additional_directories,
                    permission_mode,
                    extra_env,
                    protocol_preference,
                    auth_mode,
                    native_codex,
                )
                .await?;
            Ok(DaemonResponse::SessionCreated(summary))
        }
        DaemonRequest::SessionList { include_closed } => Ok(DaemonResponse::SessionList(
            ctx.mgr.list_sessions(include_closed)?,
        )),
        DaemonRequest::SessionAttach {
            session_id,
            after_seq,
            mode,
        } => {
            let (session, events, maybe_rx, assigned_role, controller_client_id) = ctx
                .mgr
                .attach(client_id, session_id, after_seq, mode)
                .await?;
            if let Some(old) = attached_tasks.lock().await.remove(&session_id) {
                old.abort();
            }
            if let Some(mut rx) = maybe_rx {
                let tx = out_tx.clone();
                let last_replayed = events.last().map(|e| e.seq).unwrap_or(after_seq);
                let task = tokio::spawn(async move {
                    loop {
                        match rx.recv().await {
                            Ok(ev) => {
                                if ev.seq != 0 && ev.seq <= last_replayed {
                                    continue;
                                }
                                if let Ok(frame) = MuxFrame::encode(0, FrameType::SessionEvent, &ev)
                                    && tx.send(frame).is_err()
                                {
                                    break;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => continue,
                            Err(broadcast::error::RecvError::Closed) => break,
                        }
                    }
                });
                attached_tasks.lock().await.insert(session_id, task);
            }
            Ok(DaemonResponse::SessionAttached {
                session,
                events,
                assigned_role,
                controller_client_id,
            })
        }
        DaemonRequest::SessionTakeover { session_id } => {
            ctx.mgr.takeover(client_id, session_id).await?;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::SessionDetach { session_id } => {
            if let Some(handle) = attached_tasks.lock().await.remove(&session_id) {
                handle.abort();
            }
            ctx.mgr.detach_client(client_id, session_id).await;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::SessionSendPrompt { session_id, text } => {
            let ack = ctx.mgr.send_prompt(client_id, session_id, text).await?;
            Ok(DaemonResponse::PromptAccepted(ack))
        }
        DaemonRequest::SessionSendPromptWithAttachments {
            session_id,
            text,
            attachments,
        } => {
            let ack = ctx
                .mgr
                .send_prompt_with_attachments(client_id, session_id, text, attachments)
                .await?;
            Ok(DaemonResponse::PromptAccepted(ack))
        }
        DaemonRequest::SessionCancel { session_id } => {
            ctx.mgr.cancel(client_id, session_id).await?;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::SessionStop { session_id } => {
            ctx.mgr.stop_session(client_id, session_id).await?;
            if let Some(handle) = attached_tasks.lock().await.remove(&session_id) {
                handle.abort();
            }
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::SessionRespondPermission {
            session_id,
            approval_id,
            decision,
        } => {
            ctx.mgr
                .respond_permission(client_id, session_id, approval_id, decision)
                .await?;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::WorktreeCreate { repo_path, spec } => {
            let created = ctx.worktrees.create_worktree(&repo_path, spec).await?;
            let _ = ctx.audit.record(
                &client_id.to_string(),
                AuditAction::WorktreeCreate,
                None,
                format!("path={} branch={}", created.worktree_path, created.branch),
            );
            Ok(DaemonResponse::WorktreeReady {
                worktree_path: created.worktree_path,
                branch: created.branch,
                head_commit: created.head_commit,
            })
        }
        DaemonRequest::WorktreeRemove {
            worktree_path,
            force,
        } => {
            ctx.worktrees.remove_worktree(&worktree_path, force).await?;
            let _ = ctx.audit.record(
                &client_id.to_string(),
                AuditAction::WorktreeRemove,
                None,
                format!("path={worktree_path} force={force}"),
            );
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::WorktreeList { repo_path } => {
            let list = ctx.worktrees.list_worktrees(&repo_path).await?;
            Ok(DaemonResponse::WorktreeList(list))
        }
        DaemonRequest::AttachmentCommit {
            session_id,
            attachment_id,
        } => {
            let staged = ctx.attachments.commit(session_id, attachment_id).await?;
            let _ = ctx.audit.record(
                &client_id.to_string(),
                AuditAction::AttachmentStage,
                Some(session_id),
                format!("path={} bytes={}", staged.remote_path, staged.size_bytes),
            );
            Ok(DaemonResponse::AttachmentStaged {
                remote_path: staged.remote_path,
                sha256: staged.sha256,
                size_bytes: staged.size_bytes,
            })
        }
        DaemonRequest::BrokerRegister {
            session_id,
            providers,
        } => {
            ctx.mgr.ensure_broker_control(client_id, session_id).await?;
            let providers_snapshot = providers.clone();
            let endpoints = ctx
                .broker
                .register(session_id, providers, broker_link)
                .await?;
            ctx.mgr
                .push_broker_endpoints(session_id, &endpoints, &providers_snapshot)
                .await;
            let _ = ctx.audit.record(
                &client_id.to_string(),
                AuditAction::BrokerRegister,
                Some(session_id),
                format!("providers={}", endpoints.len()),
            );
            Ok(DaemonResponse::BrokerReady {
                session_id,
                endpoints,
            })
        }
        DaemonRequest::WorkspaceFileSearch {
            session_id,
            query,
            limit,
        } => {
            let summary = ctx.mgr.get_session_summary(session_id)?;
            let matches = search_workspace_files(&summary.workspace_cwd, &query, limit).await;
            Ok(DaemonResponse::WorkspaceFileSearchResult { matches })
        }
        DaemonRequest::WorkspaceGitDiff { session_id, path } => {
            let summary = ctx.mgr.get_session_summary(session_id)?;
            let diff = inspect_git_diff(&summary.workspace_cwd, path.as_deref()).await;
            Ok(DaemonResponse::WorkspaceGitDiffResult(diff))
        }
        DaemonRequest::AuditTail { session_id, limit } => {
            let entries = ctx
                .audit
                .read_entries()
                .map_err(|e| WireError::new(ra_proto::WireErrorCode::Internal, e.to_string()))?;
            let filtered: Vec<_> = entries
                .into_iter()
                .filter(|e| session_id.is_none_or(|sid| e.session_id == Some(sid)))
                .collect();
            let take_n = limit.clamp(1, 500);
            let start = filtered.len().saturating_sub(take_n);
            Ok(DaemonResponse::AuditTailResult(filtered[start..].to_vec()))
        }
        DaemonRequest::SessionSetConfigOption {
            session_id,
            config_id,
            value,
        } => {
            let options = ctx
                .mgr
                .set_config_option(client_id, session_id, config_id, value)
                .await?;
            Ok(DaemonResponse::SessionConfigOptions { options })
        }
        DaemonRequest::SessionSetMode {
            session_id,
            mode_id,
        } => {
            let options = ctx.mgr.set_mode(client_id, session_id, mode_id).await?;
            if options.is_empty() {
                Ok(DaemonResponse::Ack)
            } else {
                Ok(DaemonResponse::SessionConfigOptions { options })
            }
        }
        DaemonRequest::IdentityProject {
            session_id,
            agent_id,
            files,
            env,
            allow_disk_fallback,
        } => {
            let real_home = ctx.mgr.probed_env().get("HOME").map(PathBuf::from);
            let file_count = files.len();
            let env_count = env.len();
            let (runtime_dir, backed_by_tmpfs) = ctx
                .mgr
                .ephemeral_auth()
                .project(
                    session_id,
                    agent_id.clone(),
                    files,
                    env,
                    allow_disk_fallback,
                    real_home.as_deref(),
                )
                .await?;
            let _ = ctx.audit.record(
                &client_id.to_string(),
                AuditAction::IdentityProject,
                Some(session_id),
                format!(
                    "agent={agent_id} files={file_count} env={env_count} tmpfs={backed_by_tmpfs}"
                ),
            );
            Ok(DaemonResponse::IdentityProjected {
                runtime_dir,
                backed_by_tmpfs,
            })
        }
        DaemonRequest::IdentityCleanup { session_id } => {
            ctx.mgr.ephemeral_auth().cleanup_session(session_id).await;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::RemoteFsRead {
            workspace,
            path,
            offset,
            limit,
            additional_directories,
            allow_outside,
        } => {
            let (bytes, truncated) = remote_fs_read(
                workspace,
                path,
                offset,
                limit,
                additional_directories,
                allow_outside,
            )
            .await?;
            Ok(DaemonResponse::RemoteFsContent { bytes, truncated })
        }
        DaemonRequest::RemoteFsWrite {
            workspace,
            path,
            bytes,
            create_dirs,
            additional_directories,
        } => {
            remote_fs_write(workspace, path, bytes, create_dirs, additional_directories).await?;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::RemoteFsList {
            workspace,
            path,
            max_entries,
        } => {
            let entries = remote_fs_list(workspace, path, max_entries, Vec::new()).await?;
            Ok(DaemonResponse::RemoteFsEntries { entries })
        }
        DaemonRequest::RemoteFsSearch {
            workspace,
            query,
            limit,
        } => {
            let matches = remote_fs_search(workspace, query, limit).await;
            Ok(DaemonResponse::WorkspaceFileSearchResult { matches })
        }
        DaemonRequest::RemoteFsGrep {
            workspace,
            path,
            pattern,
            glob,
            case_insensitive,
            max_matches,
            additional_directories,
        } => {
            let (matches, truncated) = remote_fs_grep(
                workspace,
                path,
                pattern,
                glob,
                case_insensitive,
                max_matches,
                additional_directories,
            )
            .await?;
            Ok(DaemonResponse::RemoteFsGrepResult { matches, truncated })
        }
        DaemonRequest::RemotePtySpawn {
            cwd,
            command,
            args,
            env,
            cols,
            rows,
        } => {
            let pty_id = ctx
                .remote_ptys
                .spawn(
                    cwd,
                    command,
                    args,
                    env,
                    cols,
                    rows,
                    ctx.mgr.probed_env(),
                    None,
                    Vec::new(),
                    Some(client_id),
                )
                .await?;
            Ok(DaemonResponse::RemotePtySpawned { pty_id })
        }
        DaemonRequest::RemotePtySpawnConfined {
            workspace,
            cwd,
            command,
            args,
            env,
            cols,
            rows,
            additional_directories,
        } => {
            let pty_id = ctx
                .remote_ptys
                .spawn(
                    cwd,
                    command,
                    args,
                    env,
                    cols,
                    rows,
                    ctx.mgr.probed_env(),
                    Some(workspace),
                    additional_directories,
                    Some(client_id),
                )
                .await?;
            Ok(DaemonResponse::RemotePtySpawned { pty_id })
        }
        DaemonRequest::RemotePtyOutput { pty_id } => {
            let snap = ctx.remote_ptys.output(pty_id).await?;
            Ok(DaemonResponse::RemotePtyOutputResult {
                output: snap.output,
                truncated: snap.truncated,
                exit_code: snap.exit_code,
                signal: snap.signal,
            })
        }
        DaemonRequest::RemotePtyWait { pty_id, timeout_ms } => {
            let (exit_code, signal) = ctx.remote_ptys.wait_for_exit(pty_id, timeout_ms).await?;
            Ok(DaemonResponse::RemotePtyExit { exit_code, signal })
        }
        DaemonRequest::RemotePtyResize { pty_id, cols, rows } => {
            ctx.remote_ptys.resize(pty_id, cols, rows).await?;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::RemotePtyKill { pty_id } => {
            ctx.remote_ptys.kill(pty_id).await?;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::RemotePtyRelease { pty_id } => {
            ctx.remote_ptys.release(pty_id).await?;
            Ok(DaemonResponse::Ack)
        }
        DaemonRequest::SessionListPorts { session_id } => {
            let ports = ctx.mgr.list_listening_ports(session_id).await;
            Ok(DaemonResponse::ListeningPorts(ports))
        }
        DaemonRequest::CheckpointList { session_id } => {
            let list = ctx.mgr.list_checkpoints(session_id)?;
            Ok(DaemonResponse::CheckpointList(list))
        }
        DaemonRequest::CheckpointUndo { session_id } => {
            let res = ctx.mgr.undo_last_turn(client_id, session_id).await?;
            Ok(DaemonResponse::CheckpointRestored(res))
        }
        DaemonRequest::CheckpointRewind {
            session_id,
            turn_number,
        } => {
            let res = ctx
                .mgr
                .rewind_to_turn(client_id, session_id, turn_number)
                .await?;
            Ok(DaemonResponse::CheckpointRestored(res))
        }
        DaemonRequest::CheckpointDiff {
            session_id,
            turn_number,
        } => {
            let diff = ctx.mgr.diff_checkpoint(session_id, turn_number).await?;
            Ok(DaemonResponse::WorkspaceGitDiffResult(diff))
        }
        DaemonRequest::CheckpointFork {
            session_id,
            turn_number,
            name,
            branch,
        } => {
            let forked = ctx
                .mgr
                .fork_checkpoint(
                    client_id,
                    session_id,
                    turn_number,
                    &ctx.worktrees,
                    name,
                    branch,
                )
                .await?;
            Ok(DaemonResponse::CheckpointForked(forked))
        }
        DaemonRequest::SessionPrune {
            max_age_days,
            keep_latest,
            max_events_per_session,
            include_snapshots,
        } => {
            let report = ctx
                .mgr
                .prune_sessions(
                    client_id,
                    max_age_days,
                    keep_latest,
                    max_events_per_session,
                    include_snapshots,
                )
                .await?;
            Ok(DaemonResponse::PruneReport(report))
        }
    }
}

enum ClientStreamRoute {
    Attachment,
    RemotePty(Uuid),
    TcpTunnel(mpsc::UnboundedSender<Vec<u8>>),
}

fn verify_peer_uid(stream: &UnixStream) -> bool {
    #[cfg(target_os = "linux")]
    {
        match rustix::net::sockopt::socket_peercred(stream) {
            Ok(cred) => cred.uid.as_raw() == rustix::process::getuid().as_raw(),
            Err(_) => false,
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = stream;
        true
    }
}
