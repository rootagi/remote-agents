use ra_proto::{
    NormalizedSessionEvent, PermissionMode, SequencedEvent, SessionStatus, SessionSummary,
};
use rusqlite::{Connection, OptionalExtension, params};
use std::path::Path;
use std::sync::Mutex;
use thiserror::Error;
use uuid::Uuid;

#[derive(Debug, Error)]
pub enum StoreError {
    #[error("SQLite error: {0}")]
    Sql(#[from] rusqlite::Error),
    #[error("JSON serialization error: {0}")]
    Json(#[from] serde_json::Error),
    #[error("invalid UUID in database: {0}")]
    Uuid(#[from] uuid::Error),
}

/// Crash-safe SQLite WAL store for session metadata and sequential event journals.
pub struct SessionStore {
    conn: Mutex<Connection>,
}

impl SessionStore {
    /// Open or initialize the SQLite database in WAL mode.
    pub fn open(path: &Path) -> Result<Self, StoreError> {
        if let Some(parent) = path.parent() {
            let _ = ra_config::ensure_private_dir(parent);
        }
        let conn = Connection::open(path)?;
        conn.execute_batch(
            "PRAGMA journal_mode = WAL;
             PRAGMA synchronous = NORMAL;
             PRAGMA foreign_keys = ON;
             PRAGMA journal_size_limit = 67108864;

             CREATE TABLE IF NOT EXISTS sessions (
                 ra_session_id TEXT PRIMARY KEY,
                 agent_id TEXT NOT NULL,
                 upstream_session_id TEXT,
                 workspace_cwd TEXT NOT NULL,
                 title TEXT,
                 status TEXT NOT NULL,
                 permission_mode TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 updated_at_ms INTEGER NOT NULL,
                 last_seq INTEGER NOT NULL DEFAULT 0
             );

             CREATE TABLE IF NOT EXISTS session_events (
                 session_id TEXT NOT NULL,
                 seq INTEGER NOT NULL,
                 timestamp_ms INTEGER NOT NULL,
                 payload_json TEXT NOT NULL,
                 PRIMARY KEY (session_id, seq),
                 FOREIGN KEY (session_id) REFERENCES sessions(ra_session_id) ON DELETE CASCADE
             );

             CREATE TABLE IF NOT EXISTS pending_approvals (
                 approval_id TEXT PRIMARY KEY,
                 session_id TEXT NOT NULL,
                 title TEXT NOT NULL,
                 created_at_ms INTEGER NOT NULL,
                 resolved INTEGER NOT NULL DEFAULT 0,
                 FOREIGN KEY (session_id) REFERENCES sessions(ra_session_id) ON DELETE CASCADE
             );",
        )?;
        Ok(Self {
            conn: Mutex::new(conn),
        })
    }

    /// Transition any sessions left non-idle from a prior daemon run to `Interrupted`.
    pub fn mark_orphans_interrupted(&self, now_ms: i64) -> Result<usize, StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        let count = conn.execute(
            "UPDATE sessions SET status = ?1, updated_at_ms = ?2
             WHERE status IN (?3, ?4, ?5)",
            params![
                status_to_str(SessionStatus::Interrupted),
                now_ms,
                status_to_str(SessionStatus::Initializing),
                status_to_str(SessionStatus::Running),
                status_to_str(SessionStatus::WaitingApproval),
            ],
        )?;
        Ok(count)
    }

    /// Insert a newly created session record.
    pub fn insert_session(&self, s: &SessionSummary) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        conn.execute(
            "INSERT INTO sessions (
                ra_session_id, agent_id, upstream_session_id, workspace_cwd, title,
                status, permission_mode, created_at_ms, updated_at_ms, last_seq
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                s.ra_session_id.to_string(),
                s.agent_id,
                s.upstream_session_id,
                s.workspace_cwd,
                s.title,
                status_to_str(s.status),
                mode_to_str(s.permission_mode),
                s.created_at_ms,
                s.updated_at_ms,
                s.last_seq as i64,
            ],
        )?;
        Ok(())
    }

    /// Update a session's status and updated timestamp.
    pub fn update_status(
        &self,
        session_id: Uuid,
        status: SessionStatus,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        conn.execute(
            "UPDATE sessions SET status = ?1, updated_at_ms = ?2 WHERE ra_session_id = ?3",
            params![status_to_str(status), now_ms, session_id.to_string()],
        )?;
        Ok(())
    }

    /// Append a `NormalizedSessionEvent`, returning its assigned `SequencedEvent`.
    pub fn append_event(
        &self,
        session_id: Uuid,
        timestamp_ms: i64,
        event: NormalizedSessionEvent,
    ) -> Result<SequencedEvent, StoreError> {
        let mut conn = self.conn.lock().expect("sqlite lock");
        let tx = conn.transaction()?;
        let sid_str = session_id.to_string();
        let current_seq: i64 = tx.query_row(
            "SELECT last_seq FROM sessions WHERE ra_session_id = ?1",
            params![&sid_str],
            |row| row.get(0),
        )?;
        let next_seq = (current_seq as u64) + 1;
        let payload_json = serde_json::to_string(&event)?;
        tx.execute(
            "INSERT INTO session_events (session_id, seq, timestamp_ms, payload_json)
             VALUES (?1, ?2, ?3, ?4)",
            params![&sid_str, next_seq as i64, timestamp_ms, &payload_json],
        )?;
        tx.execute(
            "UPDATE sessions SET last_seq = ?1, updated_at_ms = ?2 WHERE ra_session_id = ?3",
            params![next_seq as i64, timestamp_ms, &sid_str],
        )?;
        tx.commit()?;

        Ok(SequencedEvent {
            session_id,
            seq: next_seq,
            timestamp_ms,
            event,
        })
    }

    /// Fetch a single session summary by ID.
    pub fn get_session(&self, session_id: Uuid) -> Result<Option<SessionSummary>, StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        conn.query_row(
            "SELECT ra_session_id, agent_id, upstream_session_id, workspace_cwd, title,
                    status, permission_mode, created_at_ms, updated_at_ms, last_seq
             FROM sessions WHERE ra_session_id = ?1",
            params![session_id.to_string()],
            row_to_summary,
        )
        .optional()?
        .transpose()
    }

    /// List known sessions ordered by most recently updated.
    pub fn list_sessions(&self, include_closed: bool) -> Result<Vec<SessionSummary>, StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        let sql = if include_closed {
            "SELECT ra_session_id, agent_id, upstream_session_id, workspace_cwd, title,
                    status, permission_mode, created_at_ms, updated_at_ms, last_seq
             FROM sessions ORDER BY updated_at_ms DESC"
        } else {
            "SELECT ra_session_id, agent_id, upstream_session_id, workspace_cwd, title,
                    status, permission_mode, created_at_ms, updated_at_ms, last_seq
             FROM sessions WHERE status != 'closed' ORDER BY updated_at_ms DESC"
        };
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], row_to_summary)?;
        let mut out = Vec::new();
        for item in rows {
            out.push(item??);
        }
        Ok(out)
    }

    /// Load persisted events for `session_id` strictly after `after_seq`.
    pub fn events_after(
        &self,
        session_id: Uuid,
        after_seq: u64,
    ) -> Result<Vec<SequencedEvent>, StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        let mut stmt = conn.prepare(
            "SELECT seq, timestamp_ms, payload_json
             FROM session_events
             WHERE session_id = ?1 AND seq > ?2
             ORDER BY seq ASC",
        )?;
        let rows = stmt.query_map(params![session_id.to_string(), after_seq as i64], |row| {
            let seq: i64 = row.get(0)?;
            let timestamp_ms: i64 = row.get(1)?;
            let payload_json: String = row.get(2)?;
            Ok((seq, timestamp_ms, payload_json))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (seq, timestamp_ms, payload_json) = row?;
            let event: NormalizedSessionEvent = serde_json::from_str(&payload_json)?;
            out.push(SequencedEvent {
                session_id,
                seq: seq as u64,
                timestamp_ms,
                event,
            });
        }
        Ok(out)
    }

    /// Record an outstanding permission request in SQLite.
    pub fn insert_pending_approval(
        &self,
        approval_id: &str,
        session_id: Uuid,
        title: &str,
        created_at_ms: i64,
    ) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        conn.execute(
            "INSERT OR REPLACE INTO pending_approvals (approval_id, session_id, title, created_at_ms, resolved)
             VALUES (?1, ?2, ?3, ?4, 0)",
            params![approval_id, session_id.to_string(), title, created_at_ms],
        )?;
        Ok(())
    }

    /// Mark an outstanding permission approval resolved.
    pub fn mark_approval_resolved(&self, approval_id: &str) -> Result<(), StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        conn.execute(
            "UPDATE pending_approvals SET resolved = 1 WHERE approval_id = ?1",
            params![approval_id],
        )?;
        Ok(())
    }

    /// Return IDs of unresolved permission approvals for `session_id`.
    pub fn list_unresolved_approvals(&self, session_id: Uuid) -> Result<Vec<String>, StoreError> {
        let conn = self.conn.lock().expect("sqlite lock");
        let mut stmt = conn.prepare(
            "SELECT approval_id FROM pending_approvals
             WHERE session_id = ?1 AND resolved = 0
             ORDER BY created_at_ms ASC",
        )?;
        let rows = stmt.query_map(params![session_id.to_string()], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }
}

fn row_to_summary(row: &rusqlite::Row<'_>) -> rusqlite::Result<Result<SessionSummary, StoreError>> {
    let id_str: String = row.get(0)?;
    let agent_id: String = row.get(1)?;
    let upstream_session_id: Option<String> = row.get(2)?;
    let workspace_cwd: String = row.get(3)?;
    let title: Option<String> = row.get(4)?;
    let status_str: String = row.get(5)?;
    let mode_str: String = row.get(6)?;
    let created_at_ms: i64 = row.get(7)?;
    let updated_at_ms: i64 = row.get(8)?;
    let last_seq: i64 = row.get(9)?;

    Ok(Uuid::parse_str(&id_str)
        .map(|ra_session_id| SessionSummary {
            ra_session_id,
            agent_id,
            upstream_session_id,
            workspace_cwd,
            title,
            status: str_to_status(&status_str),
            permission_mode: str_to_mode(&mode_str),
            created_at_ms,
            updated_at_ms,
            last_seq: last_seq as u64,
        })
        .map_err(StoreError::Uuid))
}

fn status_to_str(status: SessionStatus) -> &'static str {
    match status {
        SessionStatus::Initializing => "initializing",
        SessionStatus::Idle => "idle",
        SessionStatus::Running => "running",
        SessionStatus::WaitingApproval => "waiting_approval",
        SessionStatus::Interrupted => "interrupted",
        SessionStatus::Failed => "failed",
        SessionStatus::Closed => "closed",
    }
}

fn str_to_status(s: &str) -> SessionStatus {
    match s {
        "initializing" => SessionStatus::Initializing,
        "idle" => SessionStatus::Idle,
        "running" => SessionStatus::Running,
        "waiting_approval" => SessionStatus::WaitingApproval,
        "interrupted" => SessionStatus::Interrupted,
        "failed" => SessionStatus::Failed,
        "closed" => SessionStatus::Closed,
        _ => SessionStatus::Interrupted,
    }
}

fn mode_to_str(mode: PermissionMode) -> &'static str {
    match mode {
        PermissionMode::Ask => "ask",
        PermissionMode::AcceptEdits => "accept_edits",
        PermissionMode::Plan => "plan",
        PermissionMode::Bypass => "bypass",
    }
}

fn str_to_mode(s: &str) -> PermissionMode {
    match s {
        "accept_edits" => PermissionMode::AcceptEdits,
        "plan" => PermissionMode::Plan,
        "bypass" => PermissionMode::Bypass,
        _ => PermissionMode::Ask,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn persists_events_and_recovers_orphans() {
        let dir = tempdir().unwrap();
        let store = SessionStore::open(&dir.path().join("sessions.db")).unwrap();
        let sid = Uuid::now_v7();
        store
            .insert_session(&SessionSummary {
                ra_session_id: sid,
                agent_id: "claude".into(),
                upstream_session_id: Some("up_1".into()),
                workspace_cwd: "/tmp".into(),
                title: None,
                status: SessionStatus::Running,
                permission_mode: PermissionMode::Ask,
                created_at_ms: 100,
                updated_at_ms: 100,
                last_seq: 0,
            })
            .unwrap();

        let e1 = store
            .append_event(
                sid,
                101,
                NormalizedSessionEvent::MessageChunk {
                    text: "hello".into(),
                },
            )
            .unwrap();
        assert_eq!(e1.seq, 1);

        let recovered = store.mark_orphans_interrupted(200).unwrap();
        assert_eq!(recovered, 1);
        assert_eq!(
            store.get_session(sid).unwrap().unwrap().status,
            SessionStatus::Interrupted
        );
        assert_eq!(store.events_after(sid, 0).unwrap().len(), 1);
    }
}
