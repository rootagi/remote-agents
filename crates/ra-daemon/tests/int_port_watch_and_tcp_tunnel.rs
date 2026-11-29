use ra_daemon::server::{DaemonServerConfig, run_daemon_server_with_config};
use ra_proto::{
    DaemonRequest, DaemonResponse, FrameType, MUX_PROTOCOL_VERSION, MuxFrame, RpcEnvelope,
    RpcReply, StreamOpenMeta, read_frame, write_frame,
};
use tempfile::tempdir;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, UnixStream};

#[tokio::test]
async fn discovers_listening_port_and_tunnels_http_over_mux_v3() {
    // 1. Start an ephemeral local HTTP server inside the "remote" daemon host.
    let http_listener = TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind ephemeral http server");
    let http_port = http_listener.local_addr().unwrap().port();
    let http_task = tokio::spawn(async move {
        if let Ok((mut sock, _)) = http_listener.accept().await {
            let mut req_buf = [0u8; 1024];
            let _ = sock.read(&mut req_buf).await;
            let _ = sock
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 13\r\n\r\nhello-mux-tcp")
                .await;
            let _ = sock.shutdown().await;
        }
    });

    // 2. Start remote-agentsd on a temporary Unix socket.
    let tmp = tempdir().expect("tempdir");
    let socket_path = tmp.path().join("daemon.sock");
    let db_path = tmp.path().join("state.db");
    let cfg = DaemonServerConfig {
        worktrees_dir: Some(tmp.path().join("worktrees")),
        attachments_dir: Some(tmp.path().join("attachments")),
        audit_log_path: Some(tmp.path().join("audit.jsonl")),
    };
    let sock_clone = socket_path.clone();
    let daemon_task = tokio::spawn(async move {
        let _ = run_daemon_server_with_config(sock_clone, db_path, cfg).await;
    });

    let mut stream = loop {
        match UnixStream::connect(&socket_path).await {
            Ok(s) => break s,
            Err(_) => tokio::time::sleep(std::time::Duration::from_millis(25)).await,
        }
    };
    let (mut r, mut w) = stream.split();

    // Mux v3 Hello handshake.
    let hello = MuxFrame::encode(0, FrameType::Hello, &MUX_PROTOCOL_VERSION).unwrap();
    write_frame(&mut w, &hello).await.unwrap();
    let ack = read_frame(&mut r).await.unwrap().expect("hello ack");
    assert_eq!(ack.frame_type, FrameType::Hello);

    // 3. Query DaemonRequest::SessionListPorts { session_id: None } and verify our HTTP port shows up on Linux.
    let list_req = RpcEnvelope {
        request_id: 1,
        request: DaemonRequest::SessionListPorts { session_id: None },
    };
    let req_frame = MuxFrame::encode(0, FrameType::ControlRequest, &list_req).unwrap();
    write_frame(&mut w, &req_frame).await.unwrap();

    let ports = loop {
        let frame = read_frame(&mut r).await.unwrap().expect("rpc reply");
        if frame.frame_type == FrameType::ControlResponse {
            let reply: RpcReply = frame.decode().unwrap();
            match reply.response.expect("SessionListPorts ok") {
                DaemonResponse::ListeningPorts(ports) => break ports,
                other => panic!("unexpected response: {other:?}"),
            }
        }
    };

    #[cfg(target_os = "linux")]
    assert!(
        ports.iter().any(|p| p.port == http_port),
        "expected ephemeral HTTP port {http_port} in discovered listening ports: {ports:?}"
    );
    #[cfg(not(target_os = "linux"))]
    let _ = ports;

    // 4. Open a Mux v3 TcpTunnel stream on odd channel 3 (zero SSH -L) and perform an HTTP GET.
    let tunnel_ch: u32 = 3;
    let open = MuxFrame::encode(
        tunnel_ch,
        FrameType::StreamOpen,
        &StreamOpenMeta::TcpTunnel {
            session_id: None,
            remote_port: http_port,
        },
    )
    .unwrap();
    write_frame(&mut w, &open).await.unwrap();

    let http_req = MuxFrame::raw(
        tunnel_ch,
        FrameType::StreamData,
        b"GET / HTTP/1.1\r\nHost: localhost\r\n\r\n".to_vec(),
    )
    .unwrap();
    write_frame(&mut w, &http_req).await.unwrap();

    let mut received = Vec::new();
    while let Some(frame) =
        tokio::time::timeout(std::time::Duration::from_secs(5), read_frame(&mut r))
            .await
            .expect("mux read timeout")
            .expect("mux frame read")
    {
        if frame.channel_id != tunnel_ch {
            continue;
        }
        match frame.frame_type {
            FrameType::StreamData => {
                received.extend_from_slice(&frame.payload);
                if received.windows(13).any(|w| w == b"hello-mux-tcp") {
                    break;
                }
            }
            FrameType::StreamClose => break,
            FrameType::StreamError => {
                let msg: String = frame.decode().unwrap_or_default();
                panic!("unexpected StreamError: {msg}");
            }
            _ => {}
        }
    }

    let response_text = String::from_utf8_lossy(&received);
    assert!(
        response_text.contains("HTTP/1.1 200 OK") && response_text.contains("hello-mux-tcp"),
        "expected HTTP response over Mux v3 tunnel, got: {response_text:?}"
    );

    let close = MuxFrame::raw(tunnel_ch, FrameType::StreamClose, Vec::new()).unwrap();
    let _ = write_frame(&mut w, &close).await;
    http_task.abort();
    daemon_task.abort();
}
