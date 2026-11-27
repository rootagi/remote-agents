use criterion::{BatchSize, Criterion, criterion_group, criterion_main};
use ra_daemon::audit::AuditLog;
use ra_daemon::broker::constant_time_eq;
use ra_daemon::store::SessionStore;
use ra_proto::{
    AuditAction, NormalizedSessionEvent, PermissionMode, SessionStatus, SessionSummary,
};
use std::hint::black_box;
use tempfile::tempdir;
use uuid::Uuid;

fn bench_sqlite_store(c: &mut Criterion) {
    let mut group = c.benchmark_group("ra_daemon_store");

    group.bench_function("append_and_query_100_events", |b| {
        b.iter_batched(
            || {
                let dir = tempdir().unwrap();
                let store = SessionStore::open(&dir.path().join("sessions.db")).unwrap();
                let sid = Uuid::now_v7();
                store
                    .insert_session(&SessionSummary {
                        ra_session_id: sid,
                        agent_id: "codex".into(),
                        upstream_session_id: Some("up_1".into()),
                        workspace_cwd: "/tmp".into(),
                        title: None,
                        status: SessionStatus::Running,
                        permission_mode: PermissionMode::Ask,
                        created_at_ms: 1,
                        updated_at_ms: 1,
                        last_seq: 0,
                    })
                    .unwrap();
                (dir, store, sid)
            },
            |(_dir, store, sid)| {
                for i in 0..100 {
                    store
                        .append_event(
                            sid,
                            100 + i,
                            NormalizedSessionEvent::MessageChunk {
                                text: format!("chunk-{i}"),
                            },
                        )
                        .unwrap();
                }
                let events = store.events_after(sid, 50).unwrap();
                black_box(events.len());
            },
            BatchSize::SmallInput,
        )
    });

    group.bench_function("audit_log_record", |b| {
        let dir = tempdir().unwrap();
        let audit =
            AuditLog::open(dir.path().join("audit.jsonl"), "host-bench".into(), 1000).unwrap();
        let sid = Uuid::now_v7();
        b.iter(|| {
            audit
                .record(
                    "client-1",
                    AuditAction::PermissionDecision,
                    Some(sid),
                    black_box("approval=apr_1 decision=allow_once"),
                )
                .unwrap();
        });
    });

    group.bench_function("constant_time_eq_64b", |b| {
        let lhs = b"tok_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcd";
        let rhs = b"tok_0123456789abcdef0123456789abcdef0123456789abcdef0123456789abce";
        b.iter(|| constant_time_eq(black_box(lhs), black_box(rhs)));
    });

    group.finish();
}

criterion_group!(benches, bench_sqlite_store);
criterion_main!(benches);
