use crate::broker::BrokerStreamEvent;
use anyhow::Context;
use ra_proto::{
    AttachmentRef, ChannelKind, DaemonRequest, DaemonResponse, FrameType, MAX_ATTACHMENT_BYTES,
    MAX_STREAM_CHUNK_BYTES, MUX_PROTOCOL_VERSION, MuxFrame, RpcEnvelope, RpcReply, SequencedEvent,
    StreamOpenMeta, read_frame, write_frame,
};
use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite};
use tokio::sync::{Mutex, mpsc, oneshot};
use uuid::Uuid;

type PendingRpcMap =
    Arc<Mutex<HashMap<u64, oneshot::Sender<Result<DaemonResponse, ra_proto::WireError>>>>>;
type BrokerTxSlot = Arc<Mutex<Option<mpsc::UnboundedSender<(u32, BrokerStreamEvent)>>>>;
type ClientStreamTable = Arc<Mutex<HashMap<u32, mpsc::UnboundedSender<ClientStreamEvent>>>>;

/// Incoming daemon-to-client events on an odd `ClientData` stream (e.g. `TcpTunnel` / `RemotePty`).
#[derive(Debug)]
pub enum ClientStreamEvent {
    Data(Vec<u8>),
    Close,
    Error(String),
}

/// Active local TCP listener forwarding `127.0.0.1:<local_port>` -> remote `127.0.0.1:<remote_port>`
/// over `Mux v3` (works even when SSH `AllowTcpForwarding no` is enforced).
pub struct TcpTunnelHandle {
    pub local_port: u16,
    pub remote_port: u16,
    task: tokio::task::JoinHandle<()>,
}

impl Drop for TcpTunnelHandle {
    fn drop(&mut self) {
        self.task.abort();
    }
}

/// Multiplexed RPC, event-stream, attachment-upload, TCP-tunnel, and Model B broker client connected to `remote-agentsd`.
pub struct DaemonClient {
    out_tx: mpsc::UnboundedSender<MuxFrame>,
    pending: PendingRpcMap,
    events_rx: Mutex<mpsc::UnboundedReceiver<SequencedEvent>>,
    broker_tx_slot: BrokerTxSlot,
    client_streams: ClientStreamTable,
    next_id: AtomicU64,
    next_odd_channel: AtomicU32,
    _io_tasks: Vec<tokio::task::JoinHandle<()>>,
}

impl DaemonClient {
    /// Wrap a bidirectional stream (SSH stdio bridge or local Unix socket) into a `DaemonClient`.
    pub async fn connect_stream<R, W>(mut reader: R, mut writer: W) -> anyhow::Result<Self>
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION)?;
        write_frame(&mut writer, &hello).await?;

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MuxFrame>();
        let (events_tx, events_rx) = mpsc::unbounded_channel::<SequencedEvent>();
        let pending: PendingRpcMap = Arc::new(Mutex::new(HashMap::new()));
        let broker_tx_slot: BrokerTxSlot = Arc::new(Mutex::new(None));
        let client_streams: ClientStreamTable = Arc::new(Mutex::new(HashMap::new()));

        let write_handle = tokio::spawn(async move {
            while let Some(frame) = out_rx.recv().await {
                if write_frame(&mut writer, &frame).await.is_err() {
                    break;
                }
            }
        });

        let pending_reader = Arc::clone(&pending);
        let broker_slot_reader = Arc::clone(&broker_tx_slot);
        let client_streams_reader = Arc::clone(&client_streams);
        let read_handle = tokio::spawn(async move {
            while let Ok(Some(frame)) = read_frame(&mut reader).await {
                match frame.frame_type {
                    FrameType::ControlResponse => {
                        if let Ok(reply) = frame.decode::<RpcReply>()
                            && let Some(tx) = pending_reader.lock().await.remove(&reply.request_id)
                        {
                            let _ = tx.send(reply.response);
                        }
                    }
                    FrameType::SessionEvent => {
                        if let Ok(ev) = frame.decode::<SequencedEvent>() {
                            if let ra_proto::NormalizedSessionEvent::IdentityBundleRefreshed {
                                ref agent_id,
                                ref files,
                            } = ev.event
                            {
                                if let Err(err) = ra_config::apply_refreshed_identity_files_default(
                                    agent_id, files,
                                ) {
                                    tracing::warn!(
                                        %agent_id,
                                        %err,
                                        "failed syncing rotated OAuth credentials back to local machine"
                                    );
                                } else {
                                    tracing::info!(
                                        %agent_id,
                                        file_count = files.len(),
                                        "synced rotated OAuth credentials back to local machine"
                                    );
                                }
                            }
                            let _ = events_tx.send(ev);
                        }
                    }
                    FrameType::StreamOpen
                    | FrameType::StreamData
                    | FrameType::StreamClose
                    | FrameType::StreamError => match ChannelKind::classify(frame.channel_id) {
                        ChannelKind::DaemonBroker => {
                            if let Some(tx) = broker_slot_reader.lock().await.as_ref().cloned() {
                                let ev = match frame.frame_type {
                                    FrameType::StreamOpen => {
                                        if let Ok(meta) = frame.decode::<StreamOpenMeta>() {
                                            Some(BrokerStreamEvent::Open(meta))
                                        } else {
                                            None
                                        }
                                    }
                                    FrameType::StreamData => {
                                        Some(BrokerStreamEvent::Data(frame.payload))
                                    }
                                    FrameType::StreamClose => Some(BrokerStreamEvent::Close),
                                    FrameType::StreamError => {
                                        let msg = frame.decode::<String>().unwrap_or_else(|_| {
                                            String::from_utf8_lossy(&frame.payload).into_owned()
                                        });
                                        Some(BrokerStreamEvent::Error(msg))
                                    }
                                    _ => None,
                                };
                                if let Some(e) = ev {
                                    let _ = tx.send((frame.channel_id, e));
                                }
                            }
                        }
                        ChannelKind::ClientData => {
                            let ch = frame.channel_id;
                            match frame.frame_type {
                                FrameType::StreamData => {
                                    if let Some(tx) =
                                        client_streams_reader.lock().await.get(&ch).cloned()
                                    {
                                        let _ = tx.send(ClientStreamEvent::Data(frame.payload));
                                    }
                                }
                                FrameType::StreamClose => {
                                    if let Some(tx) = client_streams_reader.lock().await.remove(&ch)
                                    {
                                        let _ = tx.send(ClientStreamEvent::Close);
                                    }
                                }
                                FrameType::StreamError => {
                                    let msg = frame.decode::<String>().unwrap_or_else(|_| {
                                        String::from_utf8_lossy(&frame.payload).into_owned()
                                    });
                                    if let Some(tx) = client_streams_reader.lock().await.remove(&ch)
                                    {
                                        let _ = tx.send(ClientStreamEvent::Error(msg));
                                    }
                                }
                                _ => {}
                            }
                        }
                        ChannelKind::Control => {}
                    },
                    FrameType::Hello
                    | FrameType::Pong
                    | FrameType::Ping
                    | FrameType::ControlRequest => {}
                }
            }
            let mut map = pending_reader.lock().await;
            for (_, tx) in map.drain() {
                let _ = tx.send(Err(ra_proto::WireError::new(
                    ra_proto::WireErrorCode::Internal,
                    "connection to remote daemon closed",
                )));
            }
        });

        Ok(Self {
            out_tx,
            pending,
            events_rx: Mutex::new(events_rx),
            broker_tx_slot,
            client_streams,
            next_id: AtomicU64::new(1),
            next_odd_channel: AtomicU32::new(1),
            _io_tasks: vec![write_handle, read_handle],
        })
    }

    /// Return a clone of the outbound mux frame sender (used by `LocalHttpBroker`).
    #[must_use]
    pub fn mux_sender(&self) -> mpsc::UnboundedSender<MuxFrame> {
        self.out_tx.clone()
    }

    /// Install a receiver channel for incoming `BrokerHttp` mux streams (even `channel_id`s).
    pub async fn install_broker_handler(
        &self,
    ) -> mpsc::UnboundedReceiver<(u32, BrokerStreamEvent)> {
        let (tx, rx) = mpsc::unbounded_channel();
        *self.broker_tx_slot.lock().await = Some(tx);
        rx
    }

    /// Execute a request-response RPC against `remote-agentsd`.
    pub async fn request(&self, req: DaemonRequest) -> anyhow::Result<DaemonResponse> {
        let request_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        self.pending.lock().await.insert(request_id, tx);

        let envelope = RpcEnvelope {
            request_id,
            request: req,
        };
        let frame = MuxFrame::encode(0, FrameType::ControlRequest, &envelope)?;
        self.out_tx
            .send(frame)
            .context("daemon mux writer closed")?;

        let reply = rx
            .await
            .context("daemon closed connection before replying")?;
        reply.map_err(|e| anyhow::anyhow!("{e}"))
    }

    /// Receive the next live `SequencedEvent` pushed by an attached session.
    pub async fn next_event(&self) -> Option<SequencedEvent> {
        self.events_rx.lock().await.recv().await
    }

    /// Stream a local file/image (`<= 10 MiB`) over an odd `MuxFrame` upload channel and commit it.
    pub async fn stage_attachment(
        &self,
        session_id: Uuid,
        local_path: &Path,
    ) -> anyhow::Result<(AttachmentRef, String, u64)> {
        let meta = tokio::fs::metadata(local_path)
            .await
            .with_context(|| format!("failed reading attachment {}", local_path.display()))?;
        if !meta.is_file() {
            anyhow::bail!(
                "attachment `{}` is not a regular file",
                local_path.display()
            );
        }
        let size_bytes = meta.len();
        if size_bytes as usize > MAX_ATTACHMENT_BYTES {
            anyhow::bail!(
                "attachment `{}` exceeds 10 MiB limit ({size_bytes} bytes)",
                local_path.display()
            );
        }

        let filename = local_path
            .file_name()
            .and_then(|n| n.to_str())
            .context("attachment path has invalid UTF-8 filename")?
            .to_string();
        let mime_type = guess_mime_type(local_path);
        let attachment_id = Uuid::new_v4();
        let ch = self.next_odd_channel.fetch_add(2, Ordering::Relaxed);

        let open = MuxFrame::encode(
            ch,
            FrameType::StreamOpen,
            &StreamOpenMeta::AttachmentUpload {
                session_id,
                attachment_id,
                filename: filename.clone(),
                mime_type: mime_type.clone(),
                size_bytes,
            },
        )?;
        self.out_tx.send(open).context("mux writer closed")?;

        let mut file = tokio::fs::File::open(local_path).await?;
        let mut buf = vec![0u8; MAX_STREAM_CHUNK_BYTES];
        loop {
            let n = file.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            let df = MuxFrame::raw(ch, FrameType::StreamData, buf[..n].to_vec())?;
            self.out_tx.send(df).context("mux writer closed")?;
        }

        let close = MuxFrame::raw(ch, FrameType::StreamClose, Vec::new())?;
        self.out_tx.send(close).context("mux writer closed")?;

        let DaemonResponse::AttachmentStaged {
            remote_path,
            sha256,
            size_bytes: staged_bytes,
        } = self
            .request(DaemonRequest::AttachmentCommit {
                session_id,
                attachment_id,
            })
            .await?
        else {
            anyhow::bail!("unexpected AttachmentCommit response");
        };

        Ok((
            AttachmentRef {
                remote_path,
                mime_type,
                filename,
            },
            sha256,
            staged_bytes,
        ))
    }

    /// Stream an in-memory attachment (`<= 10 MiB`, e.g. an IDE clipboard image) over an odd
    /// `MuxFrame` upload channel and commit it.
    pub async fn stage_attachment_bytes(
        &self,
        session_id: Uuid,
        filename: String,
        mime_type: String,
        bytes: &[u8],
    ) -> anyhow::Result<AttachmentRef> {
        if bytes.len() > MAX_ATTACHMENT_BYTES {
            anyhow::bail!(
                "attachment `{filename}` exceeds 10 MiB limit ({} bytes)",
                bytes.len()
            );
        }
        let attachment_id = Uuid::new_v4();
        let ch = self.next_odd_channel.fetch_add(2, Ordering::Relaxed);
        let open = MuxFrame::encode(
            ch,
            FrameType::StreamOpen,
            &StreamOpenMeta::AttachmentUpload {
                session_id,
                attachment_id,
                filename: filename.clone(),
                mime_type: mime_type.clone(),
                size_bytes: bytes.len() as u64,
            },
        )?;
        self.out_tx.send(open).context("mux writer closed")?;

        for chunk in bytes.chunks(MAX_STREAM_CHUNK_BYTES) {
            let df = MuxFrame::raw(ch, FrameType::StreamData, chunk.to_vec())?;
            self.out_tx.send(df).context("mux writer closed")?;
        }
        let close = MuxFrame::raw(ch, FrameType::StreamClose, Vec::new())?;
        self.out_tx.send(close).context("mux writer closed")?;

        let DaemonResponse::AttachmentStaged { remote_path, .. } = self
            .request(DaemonRequest::AttachmentCommit {
                session_id,
                attachment_id,
            })
            .await?
        else {
            anyhow::bail!("unexpected AttachmentCommit response");
        };

        Ok(AttachmentRef {
            remote_path,
            mime_type,
            filename,
        })
    }

    /// Open a local TCP listener on `127.0.0.1:<local_port>` that multiplexes connections to
    /// remote `127.0.0.1:<remote_port>` over `Mux v3` (works even with `AllowTcpForwarding no`).
    pub async fn open_tcp_tunnel(
        self: &Arc<Self>,
        session_id: Option<Uuid>,
        remote_port: u16,
        preferred_local_port: Option<u16>,
    ) -> anyhow::Result<TcpTunnelHandle> {
        let listener = match preferred_local_port {
            Some(lp) => tokio::net::TcpListener::bind(("127.0.0.1", lp))
                .await
                .with_context(|| format!("failed binding local port 127.0.0.1:{lp}"))?,
            None => match tokio::net::TcpListener::bind(("127.0.0.1", remote_port)).await {
                Ok(l) => l,
                Err(_) => tokio::net::TcpListener::bind(("127.0.0.1", 0))
                    .await
                    .context("failed binding ephemeral local tunnel port")?,
            },
        };
        let local_port = listener.local_addr()?.port();
        let client = Arc::clone(self);
        let task = tokio::spawn(async move {
            use tokio::io::AsyncWriteExt;
            while let Ok((stream, _peer)) = listener.accept().await {
                let c = Arc::clone(&client);
                tokio::spawn(async move {
                    let ch = c.next_odd_channel.fetch_add(2, Ordering::Relaxed);
                    let (in_tx, mut in_rx) = mpsc::unbounded_channel::<ClientStreamEvent>();
                    c.client_streams.lock().await.insert(ch, in_tx);

                    let Ok(open) = MuxFrame::encode(
                        ch,
                        FrameType::StreamOpen,
                        &StreamOpenMeta::TcpTunnel {
                            session_id,
                            remote_port,
                        },
                    ) else {
                        c.client_streams.lock().await.remove(&ch);
                        return;
                    };
                    if c.out_tx.send(open).is_err() {
                        c.client_streams.lock().await.remove(&ch);
                        return;
                    }

                    let (mut r, mut w) = stream.into_split();
                    let out_tx = c.out_tx.clone();
                    let upload = tokio::spawn(async move {
                        let mut buf = vec![0u8; 32 * 1024];
                        loop {
                            match r.read(&mut buf).await {
                                Ok(0) | Err(_) => break,
                                Ok(n) => {
                                    if let Ok(f) =
                                        MuxFrame::raw(ch, FrameType::StreamData, buf[..n].to_vec())
                                        && out_tx.send(f).is_err()
                                    {
                                        break;
                                    }
                                }
                            }
                        }
                        if let Ok(close) = MuxFrame::raw(ch, FrameType::StreamClose, Vec::new()) {
                            let _ = out_tx.send(close);
                        }
                    });

                    while let Some(ev) = in_rx.recv().await {
                        match ev {
                            ClientStreamEvent::Data(bytes) => {
                                if w.write_all(&bytes).await.is_err() {
                                    break;
                                }
                            }
                            ClientStreamEvent::Close | ClientStreamEvent::Error(_) => break,
                        }
                    }
                    let _ = w.shutdown().await;
                    upload.abort();
                    c.client_streams.lock().await.remove(&ch);
                });
            }
        });

        Ok(TcpTunnelHandle {
            local_port,
            remote_port,
            task,
        })
    }
}

#[must_use]
pub fn guess_mime_type(path: &Path) -> String {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png".into(),
        Some("jpg" | "jpeg") => "image/jpeg".into(),
        Some("gif") => "image/gif".into(),
        Some("webp") => "image/webp".into(),
        Some("svg") => "image/svg+xml".into(),
        Some("json") => "application/json".into(),
        Some("toml") => "application/toml".into(),
        Some("md") => "text/markdown".into(),
        Some("rs" | "py" | "ts" | "js" | "txt" | "sh" | "yml" | "yaml") => "text/plain".into(),
        _ => "application/octet-stream".into(),
    }
}
