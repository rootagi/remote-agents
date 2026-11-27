#![allow(dead_code)]

use ra_cli::broker::BrokerStreamEvent;
use ra_cli::client::DaemonClient;
use ra_cli::tui::{TuiApp, render};
use ra_proto::{
    ChannelKind, DaemonRequest, DaemonResponse, FrameType, MUX_PROTOCOL_VERSION, MuxFrame,
    RpcEnvelope, RpcReply, SequencedEvent, StreamOpenMeta, WireError, read_frame, write_frame,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct CapturedHttpRequest {
    pub method: String,
    pub path_and_query: String,
    pub headers: BTreeMap<String, String>,
    pub body: Vec<u8>,
}

#[derive(Debug, Clone)]
pub enum MockUpstreamMode {
    Fixed {
        status: u16,
        content_type: String,
        body: Vec<u8>,
    },
    ChunkedSse {
        chunks: Vec<String>,
    },
    EchoAuthHeader,
}

pub struct MockUpstreamServer {
    pub base_url: String,
    pub addr: String,
    pub requests: Arc<Mutex<Vec<CapturedHttpRequest>>>,
    task: JoinHandle<()>,
}

impl Drop for MockUpstreamServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockUpstreamServer {
    pub async fn start(mode: MockUpstreamMode) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind mock upstream listener");
        let addr = listener.local_addr().expect("local addr").to_string();
        let base_url = format!("http://{addr}");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_bg = Arc::clone(&requests);

        let task = tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mode_c = mode.clone();
                let reqs_c = Arc::clone(&reqs_bg);
                tokio::spawn(async move {
                    let mut raw = Vec::new();
                    let mut tmp = [0u8; 4096];
                    let mut header_end = None;
                    let mut content_len = 0usize;

                    loop {
                        let n = sock.read(&mut tmp).await.unwrap_or(0);
                        if n == 0 {
                            break;
                        }
                        raw.extend_from_slice(&tmp[..n]);
                        if header_end.is_none()
                            && let Some(pos) = raw.windows(4).position(|w| w == b"\r\n\r\n")
                        {
                            let end = pos + 4;
                            header_end = Some(end);
                            let head = String::from_utf8_lossy(&raw[..pos]);
                            for line in head.lines().skip(1) {
                                if let Some((k, v)) = line.split_once(':')
                                    && k.trim().eq_ignore_ascii_case("content-length")
                                {
                                    content_len = v.trim().parse().unwrap_or(0);
                                }
                            }
                        }
                        if let Some(end) = header_end
                            && raw.len() >= end + content_len
                        {
                            break;
                        }
                    }

                    let Some(end) = header_end else {
                        return;
                    };
                    let head = String::from_utf8_lossy(&raw[..end - 4]);
                    let mut lines = head.lines();
                    let req_line = lines.next().unwrap_or("GET / HTTP/1.1");
                    let mut parts = req_line.split_whitespace();
                    let method = parts.next().unwrap_or("GET").to_string();
                    let path_and_query = parts.next().unwrap_or("/").to_string();
                    let mut headers = BTreeMap::new();
                    for line in lines {
                        if let Some((k, v)) = line.split_once(':') {
                            headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                        }
                    }
                    let body = if raw.len() >= end + content_len {
                        raw[end..end + content_len].to_vec()
                    } else {
                        raw[end..].to_vec()
                    };
                    reqs_c.lock().expect("lock reqs").push(CapturedHttpRequest {
                        method,
                        path_and_query,
                        headers: headers.clone(),
                        body,
                    });

                    match mode_c {
                        MockUpstreamMode::Fixed {
                            status,
                            content_type,
                            body,
                        } => {
                            let reason = match status {
                                200 => "OK",
                                401 => "Unauthorized",
                                429 => "Too Many Requests",
                                500 => "Internal Server Error",
                                _ => "Status",
                            };
                            let mut resp = format!(
                                "HTTP/1.1 {status} {reason}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                body.len()
                            )
                            .into_bytes();
                            resp.extend_from_slice(&body);
                            let _ = sock.write_all(&resp).await;
                        }
                        MockUpstreamMode::ChunkedSse { chunks } => {
                            let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n";
                            let _ = sock.write_all(head.as_bytes()).await;
                            for chunk in chunks {
                                let frame = format!("{:x}\r\n{chunk}\r\n", chunk.len());
                                let _ = sock.write_all(frame.as_bytes()).await;
                                let _ = sock.flush().await;
                                tokio::time::sleep(std::time::Duration::from_millis(5)).await;
                            }
                            let _ = sock.write_all(b"0\r\n\r\n").await;
                        }
                        MockUpstreamMode::EchoAuthHeader => {
                            let json_bytes = serde_json::to_vec(&headers).unwrap_or_default();
                            let mut resp = format!(
                                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                                json_bytes.len()
                            )
                            .into_bytes();
                            resp.extend_from_slice(&json_bytes);
                            let _ = sock.write_all(&resp).await;
                        }
                    }
                    let _ = sock.flush().await;
                    let _ = sock.shutdown().await;
                });
            }
        });

        Self {
            base_url,
            addr,
            requests,
            task,
        }
    }
}

#[derive(Debug, Clone)]
pub struct StagedUploadRecord {
    pub channel_id: u32,
    pub session_id: Uuid,
    pub attachment_id: Uuid,
    pub filename: String,
    pub mime_type: String,
    pub declared_size: u64,
    pub actual_size: u64,
    pub sha256_hex: String,
}

pub struct InMemoryMuxServer {
    pub seen_client_hello: Arc<Mutex<Option<u16>>>,
    pub received_requests: Arc<Mutex<Vec<DaemonRequest>>>,
    pub staged_uploads: Arc<Mutex<Vec<StagedUploadRecord>>>,
    pub out_tx: mpsc::UnboundedSender<MuxFrame>,
    task: JoinHandle<()>,
}

impl Drop for InMemoryMuxServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl InMemoryMuxServer {
    pub async fn connect_client<F>(responder: F) -> (DaemonClient, Self)
    where
        F: FnMut(&DaemonRequest) -> Result<DaemonResponse, WireError> + Send + 'static,
    {
        let (client_io, server_io) = tokio::io::duplex(256 * 1024);
        let (srv_read, mut srv_write) = tokio::io::split(server_io);
        let (cli_read, cli_write) = tokio::io::split(client_io);

        let seen_client_hello = Arc::new(Mutex::new(None));
        let seen_hello_bg = Arc::clone(&seen_client_hello);
        let received_requests = Arc::new(Mutex::new(Vec::new()));
        let reqs_bg = Arc::clone(&received_requests);
        let staged_uploads = Arc::new(Mutex::new(Vec::new()));
        let uploads_bg = Arc::clone(&staged_uploads);

        let (out_tx, mut out_rx) = mpsc::unbounded_channel::<MuxFrame>();
        let out_tx_srv = out_tx.clone();

        let task = tokio::spawn(async move {
            let mut reader = srv_read;
            let mut responder = responder;
            let mut upload_meta: BTreeMap<u32, StreamOpenMeta> = BTreeMap::new();
            let mut upload_bufs: BTreeMap<u32, Vec<u8>> = BTreeMap::new();
            let mut completed_by_attachment: BTreeMap<Uuid, StagedUploadRecord> = BTreeMap::new();

            let writer_task = tokio::spawn(async move {
                while let Some(frame) = out_rx.recv().await {
                    if write_frame(&mut srv_write, &frame).await.is_err() {
                        break;
                    }
                }
            });

            while let Ok(Some(frame)) = read_frame(&mut reader).await {
                match frame.frame_type {
                    FrameType::Hello => {
                        if let Ok(ver) = frame.decode::<u16>() {
                            *seen_hello_bg.lock().expect("lock hello") = Some(ver);
                        }
                        if let Ok(hello) =
                            MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION)
                        {
                            let _ = out_tx_srv.send(hello);
                        }
                    }
                    FrameType::ControlRequest => {
                        if let Ok(env) = frame.decode::<RpcEnvelope>() {
                            reqs_bg.lock().expect("lock reqs").push(env.request.clone());
                            let response = match &env.request {
                                DaemonRequest::AttachmentCommit {
                                    session_id,
                                    attachment_id,
                                } => {
                                    if let Some(rec) = completed_by_attachment.get(attachment_id) {
                                        Ok(DaemonResponse::AttachmentStaged {
                                            remote_path: format!(
                                                "/tmp/ra-attach/{session_id}/{}",
                                                rec.filename
                                            ),
                                            sha256: rec.sha256_hex.clone(),
                                            size_bytes: rec.actual_size,
                                        })
                                    } else {
                                        responder(&env.request)
                                    }
                                }
                                _ => responder(&env.request),
                            };
                            let reply = RpcReply {
                                request_id: env.request_id,
                                response,
                            };
                            if let Ok(f) = MuxFrame::encode(0, FrameType::ControlResponse, &reply) {
                                let _ = out_tx_srv.send(f);
                            }
                        }
                    }
                    FrameType::StreamOpen => {
                        if ChannelKind::classify(frame.channel_id) == ChannelKind::ClientData
                            && let Ok(meta) = frame.decode::<StreamOpenMeta>()
                        {
                            upload_meta.insert(frame.channel_id, meta);
                            upload_bufs.insert(frame.channel_id, Vec::new());
                        }
                    }
                    FrameType::StreamData => {
                        if let Some(buf) = upload_bufs.get_mut(&frame.channel_id) {
                            buf.extend_from_slice(&frame.payload);
                        }
                    }
                    FrameType::StreamClose => {
                        if let Some(StreamOpenMeta::AttachmentUpload {
                            session_id,
                            attachment_id,
                            filename,
                            mime_type,
                            size_bytes,
                        }) = upload_meta.remove(&frame.channel_id)
                        {
                            let data = upload_bufs.remove(&frame.channel_id).unwrap_or_default();
                            let digest = Sha256::digest(&data);
                            let mut hex = String::with_capacity(64);
                            for b in digest {
                                use std::fmt::Write;
                                let _ = write!(&mut hex, "{b:02x}");
                            }
                            let rec = StagedUploadRecord {
                                channel_id: frame.channel_id,
                                session_id,
                                attachment_id,
                                filename,
                                mime_type,
                                declared_size: size_bytes,
                                actual_size: data.len() as u64,
                                sha256_hex: hex,
                            };
                            completed_by_attachment.insert(attachment_id, rec.clone());
                            uploads_bg.lock().expect("lock uploads").push(rec);
                        }
                    }
                    _ => {}
                }
            }
            writer_task.abort();
        });

        let client = DaemonClient::connect_stream(cli_read, cli_write)
            .await
            .expect("connect duplex DaemonClient");

        (
            client,
            Self {
                seen_client_hello,
                received_requests,
                staged_uploads,
                out_tx,
                task,
            },
        )
    }

    pub fn push_event(&self, ev: SequencedEvent) {
        let frame = MuxFrame::encode(0, FrameType::SessionEvent, &ev).expect("encode event");
        self.out_tx.send(frame).expect("send event frame");
    }

    pub fn push_broker_stream_event(&self, channel_id: u32, ev: BrokerStreamEvent) {
        let frame = match ev {
            BrokerStreamEvent::Open(meta) => {
                MuxFrame::encode(channel_id, FrameType::StreamOpen, &meta).unwrap()
            }
            BrokerStreamEvent::Data(bytes) => {
                MuxFrame::raw(channel_id, FrameType::StreamData, bytes).unwrap()
            }
            BrokerStreamEvent::Close => {
                MuxFrame::raw(channel_id, FrameType::StreamClose, Vec::new()).unwrap()
            }
            BrokerStreamEvent::Error(msg) => {
                MuxFrame::encode(channel_id, FrameType::StreamError, &msg).unwrap()
            }
        };
        self.out_tx.send(frame).expect("send broker frame");
    }
}

pub fn render_tui_to_string(app: &TuiApp, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).expect("create test terminal");
    terminal
        .draw(|f| render(f, app))
        .expect("draw ratatui frame");
    let buf = terminal.backend().buffer();
    let mut lines = Vec::with_capacity(height as usize);
    for y in 0..height {
        let mut line = String::with_capacity(width as usize);
        for x in 0..width {
            line.push_str(buf[(x, y)].symbol());
        }
        lines.push(line.trim_end().to_string());
    }
    lines.join("\n")
}
