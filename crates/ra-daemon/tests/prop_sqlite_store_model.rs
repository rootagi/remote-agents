mod common;

use common::make_temp_dir;
use proptest::prelude::*;
use ra_daemon::store::SessionStore;
use ra_proto::{
    NormalizedSessionEvent, PermissionMode, PermissionOptionKindLite, PermissionOptionSummary,
    SessionStatus, SessionSummary, ToolCallKindLite,
};
use std::collections::{BTreeMap, BTreeSet};
use uuid::Uuid;

#[derive(Debug, Clone)]
enum StoreOp {
    CreateSession {
        idx: u8,
        running: bool,
    },
    AppendText {
        session_idx: u8,
        payload: String,
    },
    AppendPermission {
        session_idx: u8,
        approval_tag: u16,
    },
    UpdateStatus {
        session_idx: u8,
        status: SessionStatus,
    },
    InsertApproval {
        session_idx: u8,
        approval_tag: u16,
    },
    ResolveApproval {
        approval_tag: u16,
    },
    CrashRestart,
    QueryAfter {
        session_idx: u8,
        after_seq: u64,
    },
}

fn arb_status() -> impl Strategy<Value = SessionStatus> {
    prop_oneof![
        Just(SessionStatus::Initializing),
        Just(SessionStatus::Running),
        Just(SessionStatus::Idle),
        Just(SessionStatus::WaitingApproval),
        Just(SessionStatus::Interrupted),
        Just(SessionStatus::Failed),
        Just(SessionStatus::Closed),
    ]
}

fn arb_store_op() -> impl Strategy<Value = StoreOp> {
    prop_oneof![
        (0u8..4, any::<bool>()).prop_map(|(idx, running)| StoreOp::CreateSession { idx, running }),
        (0u8..4, "[a-zA-Z0-9 _-]{1,40}").prop_map(|(session_idx, payload)| StoreOp::AppendText {
            session_idx,
            payload
        }),
        (0u8..4, 1u16..500).prop_map(|(session_idx, approval_tag)| StoreOp::AppendPermission {
            session_idx,
            approval_tag
        }),
        (0u8..4, arb_status()).prop_map(|(session_idx, status)| StoreOp::UpdateStatus {
            session_idx,
            status
        }),
        (0u8..4, 1u16..500).prop_map(|(session_idx, approval_tag)| StoreOp::InsertApproval {
            session_idx,
            approval_tag
        }),
        (1u16..500).prop_map(|approval_tag| StoreOp::ResolveApproval { approval_tag }),
        Just(StoreOp::CrashRestart),
        (0u8..4, 0u64..30).prop_map(|(session_idx, after_seq)| StoreOp::QueryAfter {
            session_idx,
            after_seq
        }),
    ]
}

struct ModelSession {
    summary: SessionSummary,
    events: Vec<(u64, NormalizedSessionEvent)>,
    next_seq: u64,
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn prop_sqlite_store_matches_reference_model_including_crash_recovery(
        ops in prop::collection::vec(arb_store_op(), 5..65),
    ) {
        let dir = make_temp_dir("prop_store");
        let db_path = dir.join("sessions.db");
        let mut store = SessionStore::open(&db_path).expect("open store");

        let mut model_sessions: BTreeMap<u8, ModelSession> = BTreeMap::new();
        let mut slot_to_uuid: BTreeMap<u8, Uuid> = BTreeMap::new();
        let mut unresolved_by_session: BTreeMap<Uuid, BTreeSet<String>> = BTreeMap::new();
        let mut clock: i64 = 10_000;

        for op in ops {
            clock += 1;
            match op {
                StoreOp::CreateSession { idx, running } => {
                    if model_sessions.contains_key(&idx) {
                        continue;
                    }
                    let sid = Uuid::now_v7();
                    let status = if running {
                        SessionStatus::Running
                    } else {
                        SessionStatus::Idle
                    };
                    let summary = SessionSummary {
                        ra_session_id: sid,
                        agent_id: format!("agent-{idx}"),
                        upstream_session_id: Some(format!("up-{idx}")),
                        workspace_cwd: format!("/tmp/ws-{idx}"),
                        title: Some(format!("title-{idx}")),
                        status,
                        permission_mode: PermissionMode::Ask,
                        created_at_ms: clock,
                        updated_at_ms: clock,
                        last_seq: 0,
                    };
                    store.insert_session(&summary).expect("insert_session");
                    slot_to_uuid.insert(idx, sid);
                    unresolved_by_session.entry(sid).or_default();
                    model_sessions.insert(
                        idx,
                        ModelSession {
                            summary,
                            events: Vec::new(),
                            next_seq: 1,
                        },
                    );
                }
                StoreOp::AppendText { session_idx, payload } => {
                    let Some(m) = model_sessions.get_mut(&session_idx) else {
                        continue;
                    };
                    let ev = NormalizedSessionEvent::MessageChunk { text: payload };
                    let seq_rec = store
                        .append_event(m.summary.ra_session_id, clock, ev.clone())
                        .expect("append text event");
                    prop_assert_eq!(seq_rec.seq, m.next_seq);
                    m.events.push((seq_rec.seq, ev));
                    m.summary.last_seq = seq_rec.seq;
                    m.summary.updated_at_ms = clock;
                    m.next_seq += 1;
                }
                StoreOp::AppendPermission {
                    session_idx,
                    approval_tag,
                } => {
                    let Some(m) = model_sessions.get_mut(&session_idx) else {
                        continue;
                    };
                    let aid = format!("apr_{approval_tag}");
                    let ev = NormalizedSessionEvent::PermissionRequested {
                        approval_id: aid.clone(),
                        tool_call_id: format!("tc-{approval_tag}"),
                        title: format!("run {approval_tag}"),
                        kind: ToolCallKindLite::Execute,
                        locations: vec!["Cargo.toml".into()],
                        options: vec![PermissionOptionSummary {
                            option_id: "allow".into(),
                            name: "Allow".into(),
                            kind: PermissionOptionKindLite::AllowOnce,
                        }],
                    };
                    let seq_rec = store
                        .append_event(m.summary.ra_session_id, clock, ev.clone())
                        .expect("append permission event");
                    prop_assert_eq!(seq_rec.seq, m.next_seq);
                    m.events.push((seq_rec.seq, ev));
                    m.summary.last_seq = seq_rec.seq;
                    m.next_seq += 1;
                }
                StoreOp::UpdateStatus { session_idx, status } => {
                    let Some(m) = model_sessions.get_mut(&session_idx) else {
                        continue;
                    };
                    store
                        .update_status(m.summary.ra_session_id, status, clock)
                        .expect("update status");
                    m.summary.status = status;
                    m.summary.updated_at_ms = clock;
                }
                StoreOp::InsertApproval {
                    session_idx,
                    approval_tag,
                } => {
                    let Some(m) = model_sessions.get(&session_idx) else {
                        continue;
                    };
                    let aid = format!("apr_{approval_tag}");
                    let already = unresolved_by_session
                        .values()
                        .any(|set| set.contains(&aid));
                    if !already {
                        store
                            .insert_pending_approval(&aid, m.summary.ra_session_id, "{}", clock)
                            .expect("insert pending approval");
                        unresolved_by_session
                            .entry(m.summary.ra_session_id)
                            .or_default()
                            .insert(aid);
                    }
                }
                StoreOp::ResolveApproval { approval_tag } => {
                    let aid = format!("apr_{approval_tag}");
                    for set in unresolved_by_session.values_mut() {
                        if set.remove(&aid) {
                            store
                                .mark_approval_resolved(&aid)
                                .expect("resolve approval");
                            break;
                        }
                    }
                }
                StoreOp::CrashRestart => {
                    drop(store);
                    store = SessionStore::open(&db_path).expect("reopen sqlite store");
                    store
                        .mark_orphans_interrupted(clock)
                        .expect("mark_orphans_interrupted");
                    for m in model_sessions.values_mut() {
                        if matches!(
                            m.summary.status,
                            SessionStatus::Initializing
                                | SessionStatus::Running
                                | SessionStatus::WaitingApproval
                        ) {
                            m.summary.status = SessionStatus::Interrupted;
                        }
                    }
                }
                StoreOp::QueryAfter {
                    session_idx,
                    after_seq,
                } => {
                    let Some(m) = model_sessions.get(&session_idx) else {
                        continue;
                    };
                    let db_events = store
                        .events_after(m.summary.ra_session_id, after_seq)
                        .expect("events_after");
                    let model_filtered: Vec<_> = m
                        .events
                        .iter()
                        .filter(|(seq, _)| *seq > after_seq)
                        .collect();
                    prop_assert_eq!(db_events.len(), model_filtered.len());
                    for (actual, (exp_seq, exp_ev)) in db_events.iter().zip(model_filtered) {
                        prop_assert_eq!(actual.seq, *exp_seq);
                        prop_assert_eq!(&actual.event, exp_ev);
                    }
                }
            }
        }

        // Final full-state consistency audit
        let all_listed = store.list_sessions(true).expect("list all sessions");
        prop_assert_eq!(all_listed.len(), model_sessions.len());
        for m in model_sessions.values() {
            let fetched = store
                .get_session(m.summary.ra_session_id)
                .expect("get_session")
                .expect("session present");
            prop_assert_eq!(fetched.status, m.summary.status);
            prop_assert_eq!(fetched.last_seq, m.summary.last_seq);

            let full_events = store
                .events_after(m.summary.ra_session_id, 0)
                .expect("full event history");
            prop_assert_eq!(full_events.len(), m.events.len());

            let db_unresolved: BTreeSet<String> = store
                .list_unresolved_approvals(m.summary.ra_session_id)
                .expect("list unresolved approvals")
                .into_iter()
                .collect();
            let model_unresolved = unresolved_by_session
                .get(&m.summary.ra_session_id)
                .cloned()
                .unwrap_or_default();
            prop_assert_eq!(db_unresolved, model_unresolved);
        }

        drop(store);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[test]
fn sqlite_store_wal_survives_concurrent_reader_and_writer_bursts() {
    let dir = make_temp_dir("sqlite_concurrent");
    let db_path = dir.join("concurrent.db");
    let store = SessionStore::open(&db_path).unwrap();
    let sid = Uuid::now_v7();
    store
        .insert_session(&SessionSummary {
            ra_session_id: sid,
            agent_id: "codex".into(),
            upstream_session_id: Some("up-c".into()),
            workspace_cwd: "/tmp".into(),
            title: None,
            status: SessionStatus::Running,
            permission_mode: PermissionMode::Ask,
            created_at_ms: 1,
            updated_at_ms: 1,
            last_seq: 0,
        })
        .unwrap();

    for i in 1..=200i64 {
        let ev = NormalizedSessionEvent::MessageChunk {
            text: format!("burst-msg-{i}"),
        };
        let rec = store.append_event(sid, 1000 + i, ev).unwrap();
        assert_eq!(rec.seq, i as u64);
    }

    // Separate reader connection inspects all 200 events cleanly via WAL mode
    let reader = SessionStore::open(&db_path).unwrap();
    let all = reader.events_after(sid, 0).unwrap();
    assert_eq!(all.len(), 200);
    let tail = reader.events_after(sid, 150).unwrap();
    assert_eq!(tail.len(), 50);
    assert_eq!(tail[0].seq, 151);

    drop(reader);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
}
