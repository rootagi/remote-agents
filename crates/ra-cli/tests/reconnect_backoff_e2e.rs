mod common;

use common::InMemoryMuxServer;
use proptest::prelude::*;
use ra_cli::client::guess_mime_type;
use ra_cli::orchestrator::reconnect_backoff_ms;
use ra_proto::{
    AttachmentRole, DaemonRequest, DaemonResponse, MAX_ATTACHMENT_BYTES, MAX_STREAM_CHUNK_BYTES,
    NormalizedSessionEvent, PermissionMode, SequencedEvent, SessionStatus, SessionSummary,
    WireError, WireErrorCode,
};
use sha2::{Digest, Sha256};
use std::io::Write;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use tempfile::TempDir;
use uuid::Uuid;

#[test]
fn reconnect_backoff_ms_respects_exponential_cap_and_twenty_percent_jitter() {
    for attempt in 0..=15 {
        let base_secs = (1_u64 << attempt.min(5)).min(30);
        let base_ms = base_secs * 1000;
        let expected_min = (base_ms * 80 / 100).max(200);
        let expected_max = base_ms * 120 / 100;
        for seed in 0..=82_u64 {
            let ms = reconnect_backoff_ms(attempt, seed);
            assert!(
                ms >= expected_min && ms <= expected_max,
                "attempt={attempt}, seed={seed}, ms={ms} outside [{expected_min}, {expected_max}]"
            );
        }
    }
    // Attempt 5..15 all share base=30_000ms (with +-20% jitter => 24_000..=36_000)
    assert!(reconnect_backoff_ms(5, 20) == 30_000);
    assert!(reconnect_backoff_ms(10, 0) == 24_000);
    assert!(reconnect_backoff_ms(10, 40) == 36_000);
}

#[test]
fn guess_mime_type_identifies_common_image_text_and_binary_extensions() {
    let cases = [
        ("screen.png", "image/png"),
        ("photo.JPG", "image/jpeg"),
        ("photo.jpeg", "image/jpeg"),
        ("anim.gif", "image/gif"),
        ("pic.webp", "image/webp"),
        ("icon.svg", "image/svg+xml"),
        ("payload.json", "application/json"),
        ("Cargo.toml", "application/toml"),
        ("README.md", "text/markdown"),
        ("unknown.bin", "application/octet-stream"),
        ("noext", "application/octet-stream"),
    ];
    for (filename, expected) in cases {
        assert_eq!(guess_mime_type(Path::new(filename)), expected, "{filename}");
    }
}

#[tokio::test]
async fn daemon_client_stages_multi_chunk_attachment_with_exact_sha256_and_odd_channel_parity() {
    let (client, server) = InMemoryMuxServer::connect_client(|req| match req {
        DaemonRequest::Ping => Ok(DaemonResponse::Pong {
            version: "test-v3".into(),
        }),
        _ => Err(WireError::new(
            WireErrorCode::InvalidRequest,
            "unhandled request",
        )),
    })
    .await;

    let tmp = TempDir::new().unwrap();
    let img_path = tmp.path().join("architecture-diagram.png");
    // Write 192 KiB + 17 bytes to span 4 mux chunks (`MAX_STREAM_CHUNK_BYTES = 64 KiB`)
    let total_len = MAX_STREAM_CHUNK_BYTES * 3 + 17;
    let payload: Vec<u8> = (0..total_len).map(|i| ((i * 31 + 7) % 251) as u8).collect();
    std::fs::write(&img_path, &payload).unwrap();

    let expected_hex = {
        let d = Sha256::digest(&payload);
        let mut s = String::with_capacity(64);
        for b in d {
            use std::fmt::Write;
            let _ = write!(&mut s, "{b:02x}");
        }
        s
    };

    let sid = Uuid::new_v4();
    let (att_ref, sha, size_bytes) = client
        .stage_attachment(sid, &img_path)
        .await
        .expect("stage multi-chunk png");

    assert_eq!(att_ref.filename, "architecture-diagram.png");
    assert_eq!(att_ref.mime_type, "image/png");
    assert_eq!(size_bytes, total_len as u64);
    assert_eq!(sha, expected_hex);
    assert!(att_ref.remote_path.contains(&sid.to_string()));

    // Upload a second small file and ensure distinct odd channel IDs are allocated (1, 3, ...)
    let md_path = tmp.path().join("notes.md");
    std::fs::write(&md_path, b"# Notes\nStage 3").unwrap();
    let (att2, _, size2) = client
        .stage_attachment(sid, &md_path)
        .await
        .expect("stage second file");
    assert_eq!(att2.mime_type, "text/markdown");
    assert_eq!(size2, 15);

    let uploads = server.staged_uploads.lock().unwrap();
    assert_eq!(uploads.len(), 2);
    assert_eq!(uploads[0].channel_id % 2, 1);
    assert_eq!(uploads[1].channel_id % 2, 1);
    assert_ne!(uploads[0].channel_id, uploads[1].channel_id);
    assert_eq!(uploads[0].declared_size, uploads[0].actual_size);
}

#[tokio::test]
async fn daemon_client_rejects_oversized_directory_and_missing_attachments_before_wire_send() {
    let (client, server) = InMemoryMuxServer::connect_client(|_| {
        Ok(DaemonResponse::Pong {
            version: "0".into(),
        })
    })
    .await;
    let sid = Uuid::new_v4();
    let tmp = TempDir::new().unwrap();

    // 1) Missing file
    let missing = tmp.path().join("does-not-exist.png");
    let err = client.stage_attachment(sid, &missing).await.unwrap_err();
    assert!(err.to_string().contains("failed reading attachment"));

    // 2) Directory path instead of regular file
    let dir = tmp.path().join("subdir");
    std::fs::create_dir(&dir).unwrap();
    let err = client.stage_attachment(sid, &dir).await.unwrap_err();
    assert!(err.to_string().contains("not a regular file"));

    // 3) Over 10 MiB boundary (`MAX_ATTACHMENT_BYTES + 1`)
    let huge = tmp.path().join("oversized.bin");
    {
        let mut f = std::fs::File::create(&huge).unwrap();
        f.set_len((MAX_ATTACHMENT_BYTES + 1) as u64).unwrap();
        f.flush().unwrap();
    }
    let err = client.stage_attachment(sid, &huge).await.unwrap_err();
    assert!(err.to_string().contains("exceeds 10 MiB"));

    // Zero uploads should have reached the daemon
    assert!(server.staged_uploads.lock().unwrap().is_empty());
    assert!(server.received_requests.lock().unwrap().is_empty());
}

#[tokio::test]
async fn daemon_client_multiplexes_concurrent_rpcs_and_preserves_event_order() {
    let seen_count = Arc::new(AtomicUsize::new(0));
    let seen_bg = Arc::clone(&seen_count);

    let (client, server) = InMemoryMuxServer::connect_client(move |req| match req {
        DaemonRequest::Ping => {
            let n = seen_bg.fetch_add(1, Ordering::Relaxed) + 1;
            Ok(DaemonResponse::Pong {
                version: format!("v3-{n}"),
            })
        }
        DaemonRequest::SessionAttach { session_id, .. } => Ok(DaemonResponse::SessionAttached {
            session: SessionSummary {
                ra_session_id: *session_id,
                agent_id: "mock".into(),
                upstream_session_id: Some("up-1".into()),
                workspace_cwd: "/srv/repo".into(),
                title: None,
                status: SessionStatus::Running,
                permission_mode: PermissionMode::Ask,
                created_at_ms: 0,
                updated_at_ms: 0,
                last_seq: 0,
            },
            events: Vec::new(),
            assigned_role: AttachmentRole::Controller,
            controller_client_id: Some("ctrl-1".into()),
        }),
        _ => Err(WireError::new(
            WireErrorCode::Conflict,
            "locked by another client",
        )),
    })
    .await;

    let client = Arc::new(client);
    let mut handles = Vec::new();
    for _ in 1..=32 {
        let c = Arc::clone(&client);
        handles.push(tokio::spawn(async move {
            let resp = c.request(DaemonRequest::Ping).await.unwrap();
            match resp {
                DaemonResponse::Pong { version } => assert!(version.starts_with("v3-")),
                other => panic!("unexpected response: {other:?}"),
            }
        }));
    }
    for h in handles {
        h.await.unwrap();
    }
    assert_eq!(seen_count.load(Ordering::Relaxed), 32);

    // Push interleaved regular sequenced events and OOB seq=0 DetachedByTakeover
    let sid = Uuid::new_v4();
    server.push_event(SequencedEvent {
        session_id: sid,
        seq: 1,
        timestamp_ms: 100,
        event: NormalizedSessionEvent::StateChanged {
            status: SessionStatus::Running,
            detail: None,
        },
    });
    server.push_event(SequencedEvent {
        session_id: sid,
        seq: 0,
        timestamp_ms: 101,
        event: NormalizedSessionEvent::DetachedByTakeover {
            by_client: "new-ctrl".into(),
        },
    });
    server.push_event(SequencedEvent {
        session_id: sid,
        seq: 2,
        timestamp_ms: 102,
        event: NormalizedSessionEvent::TurnCompleted {
            stop_reason: "EndTurn".into(),
        },
    });

    let e1 = client.next_event().await.unwrap();
    let e2 = client.next_event().await.unwrap();
    let e3 = client.next_event().await.unwrap();
    assert_eq!(e1.seq, 1);
    assert_eq!(e2.seq, 0);
    assert!(matches!(
        e2.event,
        NormalizedSessionEvent::DetachedByTakeover { .. }
    ));
    assert_eq!(e3.seq, 2);

    // Typed wire error propagation from server RPC failure
    let err = client
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await
        .unwrap_err();
    assert!(err.to_string().contains("locked by another client"));
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    #[test]
    fn prop_reconnect_backoff_bounds_and_monotonic_cap(
        attempt in 0u32..=32,
        seed in any::<u64>(),
    ) {
        let delay = reconnect_backoff_ms(attempt, seed);
        let base_ms = (1_u64 << attempt.min(5)).min(30) * 1000;
        let low = (base_ms * 80 / 100).max(200);
        let high = base_ms * 120 / 100;
        prop_assert!(delay >= low, "delay {delay} < {low}");
        prop_assert!(delay <= high, "delay {delay} > {high}");
        prop_assert!(delay >= 200);
        prop_assert!(delay <= 36_000);
    }
}
