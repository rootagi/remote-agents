mod common;

use common::{MockUpstreamMode, MockUpstreamServer};
use ra_cli::broker::{BrokerProviderTarget, BrokerStreamEvent, LocalHttpBroker, UpstreamPolicy};
use ra_cli::secrets::{InMemorySecretVault, SecretVault};
use ra_cli::tui::{PermissionModalState, TuiApp, render};
use ra_proto::{
    AttachmentRole, AuthMode, BrokerLlmApi, FrameType, MAX_FRAME_LEN, PermissionOptionKindLite,
    PermissionOptionSummary, StreamOpenMeta, ToolCallKindLite,
};
use ratatui::Terminal;
use ratatui::backend::TestBackend;
use ratatui::style::{Color, Modifier};
use std::sync::Arc;
use tokio::sync::mpsc;
use uuid::Uuid;

fn find_cell_with_text<'a>(
    buf: &'a ratatui::buffer::Buffer,
    width: u16,
    height: u16,
    needle: &str,
) -> Option<(u16, u16, &'a ratatui::buffer::Cell)> {
    for y in 0..height {
        let mut row = String::with_capacity(width as usize);
        for x in 0..width {
            row.push_str(buf[(x, y)].symbol());
        }
        if let Some(byte_idx) = row.find(needle) {
            let char_idx = row[..byte_idx].chars().count() as u16;
            return Some((char_idx, y, &buf[(char_idx, y)]));
        }
    }
    None
}

fn draw_buf(app: &TuiApp, width: u16, height: u16) -> ratatui::buffer::Buffer {
    let backend = TestBackend::new(width, height);
    let mut term = Terminal::new(backend).unwrap();
    term.draw(|f| render(f, app)).unwrap();
    term.backend().buffer().clone()
}

#[test]
fn tui_header_and_modal_cell_colors_match_role_auth_connection_and_selection_state() {
    let sid = Uuid::new_v4();
    let mut app = TuiApp::new(sid, "codex".into(), "host-style".into(), "/repo".into());
    app.set_role(AttachmentRole::Controller);
    app.set_auth_mode(AuthMode::LocalBroker);
    app.set_connection_state(true, None);

    let buf = draw_buf(&app, 100, 24);
    let (_, _, ctrl_cell) =
        find_cell_with_text(&buf, 100, 24, "[Controller]").expect("[Controller] cell");
    assert_eq!(ctrl_cell.fg, Color::Black);
    assert_eq!(ctrl_cell.bg, Color::Green);
    assert!(ctrl_cell.modifier.contains(Modifier::BOLD));

    let (_, _, broker_cell) =
        find_cell_with_text(&buf, 100, 24, "[Model B Broker]").expect("Broker cell");
    assert_eq!(broker_cell.fg, Color::Magenta);
    assert!(broker_cell.modifier.contains(Modifier::BOLD));

    let (_, _, conn_cell) =
        find_cell_with_text(&buf, 100, 24, "[SSH OK]").expect("SSH connected cell");
    assert_eq!(conn_cell.fg, Color::Green);

    // Switch to Observer + Model A + Disconnected
    app.set_role(AttachmentRole::Observer);
    app.set_auth_mode(AuthMode::RemoteStorage);
    app.set_connection_state(false, None);
    let buf2 = draw_buf(&app, 100, 24);
    let (_, _, obs_cell) = find_cell_with_text(&buf2, 100, 24, "[ReadOnly]").unwrap();
    assert_eq!(obs_cell.fg, Color::Black);
    assert_eq!(obs_cell.bg, Color::Yellow);
    let (_, _, ma_cell) = find_cell_with_text(&buf2, 100, 24, "[Model A]").unwrap();
    assert_eq!(ma_cell.fg, Color::Cyan);
    let (_, _, disc_cell) = find_cell_with_text(&buf2, 100, 24, "[Disconnected]").unwrap();
    assert_eq!(disc_cell.fg, Color::Red);

    // Modal selection row uses inverted cyan background highlight vs unselected white text
    app.set_role(AttachmentRole::Controller);
    app.pending_permission = Some(PermissionModalState {
        approval_id: "apr-style".into(),
        title: "Verify highlight".into(),
        kind: ToolCallKindLite::Execute,
        locations: vec![],
        options: vec![
            PermissionOptionSummary {
                option_id: "o1".into(),
                name: "SelectedOption".into(),
                kind: PermissionOptionKindLite::AllowOnce,
            },
            PermissionOptionSummary {
                option_id: "o2".into(),
                name: "UnselectedOption".into(),
                kind: PermissionOptionKindLite::RejectOnce,
            },
        ],
        selected_idx: 0,
    });
    let mbuf = draw_buf(&app, 100, 24);
    let (_, _, sel_cell) = find_cell_with_text(&mbuf, 100, 24, "SelectedOption").unwrap();
    assert_eq!(sel_cell.fg, Color::Black);
    assert_eq!(sel_cell.bg, Color::Cyan);
    let (_, _, unsel_cell) = find_cell_with_text(&mbuf, 100, 24, "UnselectedOption").unwrap();
    assert_eq!(unsel_cell.fg, Color::White);
}

#[tokio::test]
async fn local_broker_reassembles_fragmented_request_chunks_and_guards_max_frame_len() {
    let upstream = MockUpstreamServer::start(MockUpstreamMode::Fixed {
        status: 200,
        content_type: "application/json".into(),
        body: br#"{"ok":true}"#.to_vec(),
    })
    .await;

    let vault = Arc::new(InMemorySecretVault::default());
    vault.set_secret("openai", "sk-frag-secret".into()).unwrap();

    let broker = Arc::new(LocalHttpBroker::with_policy(
        vault,
        vec![BrokerProviderTarget {
            provider_id: "openai".into(),
            api_type: BrokerLlmApi::OpenAi,
            upstream_base_url: upstream.base_url.clone(),
        }],
        UpstreamPolicy::CustomAllowlist(vec![upstream.addr.clone()]),
    ));

    let (ev_tx, ev_rx) = mpsc::unbounded_channel();
    let (mux_out_tx, mut mux_out_rx) = mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        broker.run(ev_rx, mux_out_tx).await;
    });

    // 1. Send 50 small fragmented Data chunks on ch=20 -> upstream must receive exact concatenated JSON
    ev_tx
        .send((
            20,
            BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                session_id: Uuid::new_v4(),
                target_provider: "openai".into(),
                method: "POST".into(),
                path_and_query: "/v1/responses".into(),
                headers: vec![("content-type".into(), "application/json".into())],
            }),
        ))
        .unwrap();
    let mut expected_body = Vec::new();
    for i in 0..50_u32 {
        let part = format!("{{\"k\":{i}}}");
        expected_body.extend_from_slice(part.as_bytes());
        ev_tx
            .send((20, BrokerStreamEvent::Data(part.into_bytes())))
            .unwrap();
    }
    ev_tx.send((20, BrokerStreamEvent::Close)).unwrap();

    loop {
        let f = tokio::time::timeout(std::time::Duration::from_secs(5), mux_out_rx.recv())
            .await
            .unwrap()
            .unwrap();
        if f.channel_id == 20 && f.frame_type == FrameType::StreamClose {
            break;
        }
    }
    assert_eq!(upstream.requests.lock().unwrap()[0].body, expected_body);

    // 2. Oversized fragmented body > MAX_FRAME_LEN aborts stream immediately with StreamError
    ev_tx
        .send((
            22,
            BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                session_id: Uuid::new_v4(),
                target_provider: "openai".into(),
                method: "POST".into(),
                path_and_query: "/v1/responses".into(),
                headers: vec![],
            }),
        ))
        .unwrap();
    ev_tx
        .send((22, BrokerStreamEvent::Data(vec![0x41; MAX_FRAME_LEN])))
        .unwrap();
    ev_tx
        .send((22, BrokerStreamEvent::Data(vec![0x42; 16])))
        .unwrap();
    let err_frame = tokio::time::timeout(std::time::Duration::from_secs(5), mux_out_rx.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(err_frame.channel_id, 22);
    assert_eq!(err_frame.frame_type, FrameType::StreamError);
    assert!(
        err_frame
            .decode::<String>()
            .unwrap()
            .contains("exceeds max frame len")
    );

    // 3. Explicit BrokerStreamEvent::Error cleans inflight buffer cleanly without upstream call
    ev_tx
        .send((
            24,
            BrokerStreamEvent::Open(StreamOpenMeta::BrokerHttpRequest {
                session_id: Uuid::new_v4(),
                target_provider: "openai".into(),
                method: "POST".into(),
                path_and_query: "/v1/responses".into(),
                headers: vec![],
            }),
        ))
        .unwrap();
    ev_tx
        .send((24, BrokerStreamEvent::Data(b"partial".to_vec())))
        .unwrap();
    ev_tx
        .send((24, BrokerStreamEvent::Error("remote cancelled".into())))
        .unwrap();
    ev_tx.send((24, BrokerStreamEvent::Close)).unwrap();

    drop(ev_tx);
    let _ = runner.await;
    assert_eq!(upstream.requests.lock().unwrap().len(), 1);
}
