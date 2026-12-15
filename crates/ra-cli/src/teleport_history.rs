use anyhow::{Context, bail};
use ra_config::{AppConfig, AppPaths, ensure_private_dir};
use ra_proto::{
    NormalizedSessionEvent, PermissionDecision, SequencedEvent, ToolCallDiffSummary,
    ToolCallKindLite, ToolCallStatusLite,
};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};
use uuid::Uuid;

/// Execution topology recorded in local transcript headers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LocalSessionMode {
    #[default]
    Teleport,
    Mesh,
}

impl std::fmt::Display for LocalSessionMode {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Teleport => f.write_str("teleport"),
            Self::Mesh => f.write_str("mesh"),
        }
    }
}

/// Metadata required to open a local transcript recorder.
#[derive(Debug, Clone)]
pub struct TeleportHistoryParams {
    pub dir: PathBuf,
    pub mode: LocalSessionMode,
    pub session_id: Uuid,
    pub upstream_session_id: Option<String>,
    pub agent_id: String,
    pub host_alias: String,
    pub remote_hostname: Option<String>,
    pub workspace: String,
    pub git_branch: Option<String>,
    pub worktree: Option<String>,
}

/// Header line written at the start of a local transcript `.jsonl` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeleportHistoryHeader {
    pub version: u32,
    #[serde(default)]
    pub mode: LocalSessionMode,
    pub session_id: Uuid,
    #[serde(default)]
    pub upstream_session_id: Option<String>,
    pub agent_id: String,
    pub host_alias: String,
    #[serde(default)]
    pub remote_hostname: Option<String>,
    pub workspace: String,
    #[serde(default)]
    pub git_branch: Option<String>,
    #[serde(default)]
    pub worktree: Option<String>,
    pub created_at_ms: i64,
}

/// Footer line written on clean finalization of a local transcript `.jsonl` file.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TeleportHistoryFooter {
    pub ended_at_ms: i64,
    pub exit_reason: String,
    pub total_events: u64,
    pub turn_count: u64,
}

/// Single JSONL record in a local `--teleport` / `mesh` transcript file.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TeleportHistoryLine {
    Header(TeleportHistoryHeader),
    Event { event: SequencedEvent },
    Footer(TeleportHistoryFooter),
}

/// Result returned when a non-empty transcript is finalized to `.jsonl` + `.md`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SavedTeleportTranscript {
    pub session_id: Uuid,
    pub jsonl_path: PathBuf,
    pub markdown_path: PathBuf,
    pub turn_count: u64,
    pub total_events: u64,
}

/// Summary of a locally persisted `--teleport` or `mesh` session for `sessions --local`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalTeleportSessionSummary {
    pub session_id: Uuid,
    pub mode: LocalSessionMode,
    pub agent_id: String,
    pub host_alias: String,
    pub workspace: String,
    pub git_branch: Option<String>,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub turn_count: u64,
    pub total_events: u64,
    pub exit_reason: Option<String>,
    pub prompt_preview: Option<String>,
    pub jsonl_path: PathBuf,
    pub markdown_path: Option<PathBuf>,
    pub size_bytes: u64,
}

/// Report returned by `sessions prune --local`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalPruneReport {
    pub sessions_deleted: usize,
    pub files_deleted: usize,
    pub reclaimed_bytes: u64,
}

struct RecorderState {
    writer: Option<BufWriter<File>>,
    total_events: u64,
    user_turns: u64,
    has_meaningful_activity: bool,
    pending_delta_chunks: u32,
    finalized: bool,
    saved: Option<SavedTeleportTranscript>,
}

/// Crash-safe incremental local transcript recorder for `--teleport` and `mesh` sessions.
pub struct TeleportHistoryRecorder {
    session_id: Uuid,
    jsonl_path: PathBuf,
    markdown_path: PathBuf,
    state: Mutex<RecorderState>,
}

impl Drop for TeleportHistoryRecorder {
    fn drop(&mut self) {
        if let Ok(mut st) = self.state.lock()
            && let Some(writer) = st.writer.as_mut()
        {
            let _ = writer.flush();
        }
    }
}

impl TeleportHistoryRecorder {
    /// Create and initialize a private (`0700`/`0600`) `.jsonl` transcript file and write its header.
    pub fn open(params: TeleportHistoryParams) -> anyhow::Result<Self> {
        ensure_private_dir(&params.dir).with_context(|| {
            format!(
                "failed creating local transcript directory {}",
                params.dir.display()
            )
        })?;

        let now_ms = current_unix_ms();
        let ts_stamp = format_utc_filename_stamp(now_ms);
        let host_slug = sanitize_filename_component(&params.host_alias, 32);
        let stem = format!("{ts_stamp}_{host_slug}_{}", params.session_id);
        let jsonl_path = params.dir.join(format!("{stem}.jsonl"));
        let markdown_path = params.dir.join(format!("{stem}.md"));

        let file = open_private_append(&jsonl_path)?;
        let mut writer = BufWriter::new(file);

        let header = TeleportHistoryLine::Header(TeleportHistoryHeader {
            version: 1,
            mode: params.mode,
            session_id: params.session_id,
            upstream_session_id: params.upstream_session_id,
            agent_id: params.agent_id,
            host_alias: params.host_alias,
            remote_hostname: params.remote_hostname,
            workspace: params.workspace,
            git_branch: params.git_branch,
            worktree: params.worktree,
            created_at_ms: now_ms,
        });
        write_jsonl_line(&mut writer, &header)?;
        writer.flush()?;

        Ok(Self {
            session_id: params.session_id,
            jsonl_path,
            markdown_path,
            state: Mutex::new(RecorderState {
                writer: Some(writer),
                total_events: 0,
                user_turns: 0,
                has_meaningful_activity: false,
                pending_delta_chunks: 0,
                finalized: false,
                saved: None,
            }),
        })
    }

    #[must_use]
    pub fn jsonl_path(&self) -> &Path {
        &self.jsonl_path
    }

    #[must_use]
    pub fn markdown_path(&self) -> &Path {
        &self.markdown_path
    }

    /// Append a `SequencedEvent` to the `.jsonl` log, flushing immediately on durable boundaries.
    pub fn record_event(&self, event: &SequencedEvent) {
        if matches!(
            event.event,
            NormalizedSessionEvent::IdentityBundleRefreshed { .. }
        ) {
            return;
        }
        let Ok(mut st) = self.state.lock() else {
            return;
        };
        if st.finalized {
            return;
        }
        let is_delta = matches!(
            event.event,
            NormalizedSessionEvent::MessageChunk { .. }
                | NormalizedSessionEvent::ThoughtChunk { .. }
                | NormalizedSessionEvent::ToolCallOutputDelta { .. }
        );
        if matches!(event.event, NormalizedSessionEvent::UserMessage { .. }) {
            st.user_turns += 1;
            st.has_meaningful_activity = true;
        } else if matches!(
            event.event,
            NormalizedSessionEvent::MessageChunk { .. }
                | NormalizedSessionEvent::ThoughtChunk { .. }
                | NormalizedSessionEvent::ToolCallUpdate { .. }
                | NormalizedSessionEvent::ToolCallOutputDelta { .. }
                | NormalizedSessionEvent::ToolCallDiff { .. }
                | NormalizedSessionEvent::PlanUpdate { .. }
                | NormalizedSessionEvent::TurnCompleted { .. }
                | NormalizedSessionEvent::PermissionRequested { .. }
                | NormalizedSessionEvent::AuthRequired { .. }
        ) {
            st.has_meaningful_activity = true;
        }

        let line = TeleportHistoryLine::Event {
            event: event.clone(),
        };
        let write_ok = match st.writer.as_mut() {
            Some(writer) => write_jsonl_line(writer, &line).is_ok(),
            None => return,
        };
        if !write_ok {
            return;
        }
        st.total_events += 1;
        let should_flush = if is_delta {
            st.pending_delta_chunks += 1;
            if st.pending_delta_chunks >= 16 {
                st.pending_delta_chunks = 0;
                true
            } else {
                false
            }
        } else {
            st.pending_delta_chunks = 0;
            true
        };
        if should_flush && let Some(writer) = st.writer.as_mut() {
            let _ = writer.flush();
        }
    }

    /// Finalize the transcript idempotently. Empty 0-turn sessions are removed cleanly; non-empty
    /// sessions append a footer and render a sibling `.md` transcript.
    pub fn finalize(&self, exit_reason: &str) -> anyhow::Result<Option<SavedTeleportTranscript>> {
        let (should_render, total_events, turn_count) = {
            let mut st = self
                .state
                .lock()
                .map_err(|_| anyhow::anyhow!("transcript recorder lock poisoned"))?;
            if st.finalized {
                return Ok(st.saved.clone());
            }
            st.finalized = true;

            if !st.has_meaningful_activity {
                if let Some(mut writer) = st.writer.take() {
                    let _ = writer.flush();
                }
                let _ = std::fs::remove_file(&self.jsonl_path);
                return Ok(None);
            }

            let total_events = st.total_events;
            let turn_count = st.user_turns;
            if let Some(mut writer) = st.writer.take() {
                let footer = TeleportHistoryLine::Footer(TeleportHistoryFooter {
                    ended_at_ms: current_unix_ms(),
                    exit_reason: exit_reason.to_string(),
                    total_events,
                    turn_count,
                });
                write_jsonl_line(&mut writer, &footer)?;
                writer.flush()?;
            }
            (true, total_events, turn_count)
        };

        if !should_render {
            return Ok(None);
        }

        let markdown = render_jsonl_file_to_markdown(&self.jsonl_path)?;
        write_private_atomic(&self.markdown_path, markdown.as_bytes())?;

        let saved = SavedTeleportTranscript {
            session_id: self.session_id,
            jsonl_path: self.jsonl_path.clone(),
            markdown_path: self.markdown_path.clone(),
            turn_count,
            total_events,
        };
        if let Ok(mut st) = self.state.lock() {
            st.saved = Some(saved.clone());
        }
        Ok(Some(saved))
    }
}

/// Resolve the local directory for `--teleport` / `mesh` transcripts:
/// CLI `--save-history-dir` > `defaults.teleport_history_dir` > `paths.teleport_sessions_dir()`.
#[must_use]
pub fn resolve_teleport_history_dir(
    cfg: &AppConfig,
    paths: &AppPaths,
    cli_override: Option<&Path>,
) -> PathBuf {
    if let Some(p) = cli_override {
        return expand_tilde_path(p);
    }
    if let Some(raw) = cfg
        .defaults
        .teleport_history_dir
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return expand_tilde_path(Path::new(raw));
    }
    paths.teleport_sessions_dir()
}

fn expand_tilde_path(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from);
    if raw == "~"
        && let Some(h) = home
    {
        return h;
    }
    if let Some(rest) = raw.strip_prefix("~/").or_else(|| raw.strip_prefix("~\\"))
        && let Some(h) = home
    {
        return h.join(rest);
    }
    path.to_path_buf()
}

/// Return the current UNIX timestamp in milliseconds.
#[must_use]
pub fn current_unix_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Suppress an agent-echoed `UserMessage` that matches a prompt recently submitted by the client.
pub fn should_suppress_prompt_echo(echoes: &mut VecDeque<String>, incoming: &str) -> bool {
    if let Some(front) = echoes.front_mut() {
        if *front == incoming || front.trim() == incoming.trim() {
            echoes.pop_front();
            return true;
        }
        if let Some(rest) = front.strip_prefix(incoming) {
            if rest.is_empty() {
                echoes.pop_front();
            } else {
                *front = rest.to_string();
            }
            return true;
        }
    }
    false
}

/// Open a `TeleportHistoryRecorder` when `enabled` is true, logging a non-fatal warning on failure.
pub fn open_optional(
    enabled: bool,
    params: TeleportHistoryParams,
    json_mode: bool,
    tag: &str,
) -> Option<std::sync::Arc<TeleportHistoryRecorder>> {
    if !enabled {
        return None;
    }
    match TeleportHistoryRecorder::open(params) {
        Ok(rec) => Some(std::sync::Arc::new(rec)),
        Err(err) => {
            if !json_mode {
                eprintln!("[{tag}/warn] unable to open local transcript log: {err}");
            }
            None
        }
    }
}

/// Coordinates sequence numbers, prompt-echo suppression, and incremental history recording for
/// plain (non-TUI) `--teleport` and `mesh` sessions.
pub struct PlainHistoryEmitter {
    recorder: Option<std::sync::Arc<TeleportHistoryRecorder>>,
    seq: AtomicU64,
    pending_echoes: tokio::sync::Mutex<VecDeque<String>>,
}

impl PlainHistoryEmitter {
    #[must_use]
    pub fn new(recorder: Option<std::sync::Arc<TeleportHistoryRecorder>>) -> Self {
        Self {
            recorder,
            seq: AtomicU64::new(0),
            pending_echoes: tokio::sync::Mutex::new(VecDeque::new()),
        }
    }

    fn wrap(&self, event: NormalizedSessionEvent) -> SequencedEvent {
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        SequencedEvent {
            session_id: self
                .recorder
                .as_ref()
                .map_or_else(Uuid::nil, |r| r.session_id),
            seq,
            timestamp_ms: current_unix_ms(),
            event,
        }
    }

    pub async fn record_user_prompt(&self, text: &str) {
        self.pending_echoes.lock().await.push_back(text.to_string());
        if let Some(ref rec) = self.recorder {
            let sev = self.wrap(NormalizedSessionEvent::UserMessage {
                text: text.to_string(),
            });
            rec.record_event(&sev);
        }
    }

    pub async fn record_turn_completed(&self, stop_reason: &str) {
        self.pending_echoes.lock().await.clear();
        if let Some(ref rec) = self.recorder {
            let sev = self.wrap(NormalizedSessionEvent::TurnCompleted {
                stop_reason: stop_reason.to_string(),
            });
            rec.record_event(&sev);
        }
    }

    pub async fn record_error_notice(&self, message: &str) {
        self.pending_echoes.lock().await.clear();
        if let Some(ref rec) = self.recorder {
            let sev = self.wrap(NormalizedSessionEvent::Notice {
                level: "error".into(),
                message: message.to_string(),
            });
            rec.record_event(&sev);
        }
    }

    pub async fn wrap_and_record_agent_event(
        &self,
        session_id: Uuid,
        ev: NormalizedSessionEvent,
    ) -> SequencedEvent {
        let suppress_for_history = match &ev {
            NormalizedSessionEvent::UserMessage { text } => {
                let mut echoes = self.pending_echoes.lock().await;
                should_suppress_prompt_echo(&mut echoes, text)
            }
            NormalizedSessionEvent::TurnCompleted { .. }
            | NormalizedSessionEvent::AuthRequired { .. }
            | NormalizedSessionEvent::AgentExited { .. } => {
                self.pending_echoes.lock().await.clear();
                false
            }
            _ => false,
        };
        let seq = self.seq.fetch_add(1, Ordering::Relaxed) + 1;
        let wrapped = SequencedEvent {
            session_id,
            seq,
            timestamp_ms: current_unix_ms(),
            event: ev,
        };
        if !suppress_for_history && let Some(ref rec) = self.recorder {
            rec.record_event(&wrapped);
        }
        wrapped
    }
}

/// Finalize a local transcript recorder (if active) and print its saved path when not in `--json` mode.
pub fn finalize_and_report(
    recorder: Option<&TeleportHistoryRecorder>,
    exit_reason: &str,
    json_mode: bool,
    tag: &str,
) {
    let Some(rec) = recorder else {
        return;
    };
    match rec.finalize(exit_reason) {
        Ok(Some(saved)) => {
            if !json_mode {
                println!(
                    "[{tag}] transcript saved: {}",
                    saved.markdown_path.display()
                );
            }
        }
        Ok(None) => {}
        Err(err) => {
            if !json_mode {
                eprintln!("[{tag}/warn] failed finalizing local transcript: {err}");
            }
        }
    }
}

/// List all locally saved `--teleport` and `mesh` sessions in `dir`, newest first.
pub fn list_local_teleport_sessions(
    dir: &Path,
    host_filter: Option<&str>,
) -> anyhow::Result<Vec<LocalTeleportSessionSummary>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut entries = Vec::new();
    for entry in std::fs::read_dir(dir)
        .with_context(|| format!("failed reading transcript directory {}", dir.display()))?
    {
        let Ok(entry) = entry else {
            continue;
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
            continue;
        }
        let Ok(Some(summary)) = summarize_jsonl_file(&path) else {
            continue;
        };
        if let Some(filter) = host_filter {
            let f_lower = filter.to_ascii_lowercase();
            if !summary.host_alias.to_ascii_lowercase().contains(&f_lower) {
                continue;
            }
        }
        entries.push(summary);
    }
    entries.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| b.session_id.cmp(&a.session_id))
    });
    Ok(entries)
}

/// Locate a saved `.jsonl` transcript file in `dir` by exact UUID or unique UUID prefix.
pub fn find_local_teleport_session(dir: &Path, id_or_prefix: &str) -> anyhow::Result<PathBuf> {
    let needle = id_or_prefix.trim().to_ascii_lowercase();
    if needle.is_empty() {
        bail!("session ID must not be empty");
    }
    let all = list_local_teleport_sessions(dir, None)?;
    let mut matches = Vec::new();
    for s in all {
        let sid = s.session_id.to_string().to_ascii_lowercase();
        if sid == needle {
            return Ok(s.jsonl_path);
        }
        if sid.starts_with(&needle) {
            matches.push(s);
        }
    }
    match matches.len() {
        0 => bail!(
            "no local teleport session matching `{id_or_prefix}` in {}",
            dir.display()
        ),
        1 => Ok(matches.into_iter().next().expect("single match").jsonl_path),
        n => {
            let preview: Vec<String> = matches
                .iter()
                .take(5)
                .map(|m| m.session_id.to_string())
                .collect();
            bail!(
                "ambiguous session prefix `{id_or_prefix}` matches {n} sessions ({})",
                preview.join(", ")
            );
        }
    }
}

/// Prune local `.jsonl` + sibling `.md` transcript pairs in `dir` according to `older_than_days`
/// and/or `keep_latest`.
pub fn prune_local_teleport_sessions(
    dir: &Path,
    older_than_days: Option<u32>,
    keep_latest: Option<usize>,
) -> anyhow::Result<LocalPruneReport> {
    let sessions = list_local_teleport_sessions(dir, None)?;
    if sessions.is_empty() {
        return Ok(LocalPruneReport {
            sessions_deleted: 0,
            files_deleted: 0,
            reclaimed_bytes: 0,
        });
    }

    let now_ms = current_unix_ms();
    let max_age_ms = older_than_days.map(|d| i64::from(d) * 86_400_000);

    let mut sessions_deleted = 0usize;
    let mut files_deleted = 0usize;
    let mut reclaimed_bytes = 0u64;

    for (idx, session) in sessions.iter().enumerate() {
        let too_old = max_age_ms.is_some_and(|limit| {
            let ref_ts = session.updated_at_ms.max(session.created_at_ms);
            now_ms.saturating_sub(ref_ts) > limit
        });
        let beyond_keep = keep_latest.is_some_and(|k| idx >= k);
        if !too_old && !beyond_keep {
            continue;
        }

        sessions_deleted += 1;
        if let Ok(meta) = std::fs::metadata(&session.jsonl_path)
            && std::fs::remove_file(&session.jsonl_path).is_ok()
        {
            files_deleted += 1;
            reclaimed_bytes += meta.len();
        }
        if let Some(md_path) = &session.markdown_path
            && let Ok(meta) = std::fs::metadata(md_path)
            && std::fs::remove_file(md_path).is_ok()
        {
            files_deleted += 1;
            reclaimed_bytes += meta.len();
        }
    }

    Ok(LocalPruneReport {
        sessions_deleted,
        files_deleted,
        reclaimed_bytes,
    })
}

/// Render a `.jsonl` transcript file on disk into a clean, standalone Markdown document.
pub fn render_jsonl_file_to_markdown(jsonl_path: &Path) -> anyhow::Result<String> {
    let file = File::open(jsonl_path)
        .with_context(|| format!("failed opening transcript {}", jsonl_path.display()))?;
    let reader = BufReader::new(file);
    let mut lines = Vec::new();
    for raw in reader.lines() {
        let Ok(raw) = raw else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        // Tolerate a partially-written trailing line if the process crashed mid-write.
        if let Ok(parsed) = serde_json::from_str::<TeleportHistoryLine>(trimmed) {
            lines.push(parsed);
        }
    }
    Ok(render_lines_to_markdown(&lines))
}

#[derive(Default)]
struct ToolRenderState {
    tool_call_id: String,
    title: String,
    kind: Option<ToolCallKindLite>,
    status: Option<ToolCallStatusLite>,
    detail: Option<String>,
    locations: Vec<String>,
    output: String,
    diffs: Vec<ToolCallDiffSummary>,
}

struct TurnRenderState {
    turn_number: u64,
    prompt_text: String,
    blocks: Vec<RenderedBlock>,
    active_thought: String,
    active_response: String,
    tool_order: Vec<String>,
    tools: HashMap<String, ToolRenderState>,
    stop_reason: Option<String>,
}

enum RenderedBlock {
    Thought(String),
    Response(String),
    Plan(Vec<String>),
    Tool(ToolRenderState),
    Permission(String),
    Notice { level: String, message: String },
}

impl TurnRenderState {
    fn new(turn_number: u64, prompt_text: String) -> Self {
        Self {
            turn_number,
            prompt_text,
            blocks: Vec::new(),
            active_thought: String::new(),
            active_response: String::new(),
            tool_order: Vec::new(),
            tools: HashMap::new(),
            stop_reason: None,
        }
    }

    fn flush_thought(&mut self) {
        if !self.active_thought.trim().is_empty() {
            let text = std::mem::take(&mut self.active_thought);
            self.blocks.push(RenderedBlock::Thought(text));
        } else {
            self.active_thought.clear();
        }
    }

    fn flush_response(&mut self) {
        if !self.active_response.trim().is_empty() {
            let text = std::mem::take(&mut self.active_response);
            self.blocks.push(RenderedBlock::Response(text));
        } else {
            self.active_response.clear();
        }
    }

    fn flush_tools(&mut self) {
        let order = std::mem::take(&mut self.tool_order);
        for id in order {
            if let Some(tool) = self.tools.remove(&id) {
                self.blocks.push(RenderedBlock::Tool(tool));
            }
        }
    }

    fn ensure_tool(&mut self, id: &str) -> &mut ToolRenderState {
        if !self.tools.contains_key(id) {
            self.tool_order.push(id.to_string());
            self.tools.insert(
                id.to_string(),
                ToolRenderState {
                    tool_call_id: id.to_string(),
                    ..Default::default()
                },
            );
        }
        self.tools.get_mut(id).expect("inserted tool")
    }

    fn finish(&mut self) {
        self.flush_thought();
        self.flush_tools();
        self.flush_response();
    }
}

/// Render parsed `TeleportHistoryLine` records into a clean, readable Markdown document.
#[must_use]
pub fn render_lines_to_markdown(lines: &[TeleportHistoryLine]) -> String {
    let mut header: Option<&TeleportHistoryHeader> = None;
    let mut footer: Option<&TeleportHistoryFooter> = None;
    let mut upstream_sid: Option<String> = None;
    let mut active_model: Option<String> = None;
    let mut last_event_ms: Option<i64> = None;

    let mut turns: Vec<TurnRenderState> = Vec::new();
    let mut turn_counter = 0u64;
    let mut pending_permissions: HashMap<String, String> = HashMap::new();

    for line in lines {
        match line {
            TeleportHistoryLine::Header(h) => {
                header = Some(h);
                if upstream_sid.is_none() {
                    upstream_sid = h.upstream_session_id.clone();
                }
            }
            TeleportHistoryLine::Footer(f) => {
                footer = Some(f);
            }
            TeleportHistoryLine::Event { event: sev } => {
                if sev.timestamp_ms > 0 {
                    last_event_ms = Some(sev.timestamp_ms);
                }
                match &sev.event {
                    NormalizedSessionEvent::SessionCreated {
                        upstream_session_id,
                        ..
                    } => {
                        if !upstream_session_id.is_empty() {
                            upstream_sid = Some(upstream_session_id.clone());
                        }
                    }
                    NormalizedSessionEvent::ConfigOptionsUpdated { options } => {
                        if let Some(m) = options.iter().find(|o| {
                            o.category.as_deref() == Some("model") || o.config_id == "model"
                        }) {
                            let label = m
                                .choices
                                .iter()
                                .find(|c| c.value == m.current_value)
                                .map(|c| c.name.clone())
                                .unwrap_or_else(|| m.current_value.clone());
                            if !label.is_empty() {
                                active_model = Some(label);
                            }
                        }
                    }
                    NormalizedSessionEvent::UserMessage { text } => {
                        if let Some(prev) = turns.last_mut() {
                            prev.finish();
                        }
                        turn_counter += 1;
                        turns.push(TurnRenderState::new(turn_counter, text.clone()));
                    }
                    NormalizedSessionEvent::ThoughtChunk { text } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        turn.flush_response();
                        turn.active_thought.push_str(text);
                    }
                    NormalizedSessionEvent::MessageChunk { text } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        turn.flush_thought();
                        turn.flush_tools();
                        turn.active_response.push_str(text);
                    }
                    NormalizedSessionEvent::ToolCallUpdate {
                        tool_call_id,
                        title,
                        kind,
                        status,
                        detail,
                        locations,
                    } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        turn.flush_thought();
                        turn.flush_response();
                        let t = turn.ensure_tool(tool_call_id);
                        if let Some(title) = title
                            && !title.is_empty()
                        {
                            t.title = title.clone();
                        }
                        if kind.is_some() {
                            t.kind = kind.clone();
                        }
                        if status.is_some() {
                            t.status = status.clone();
                        }
                        if let Some(detail) = detail
                            && !detail.is_empty()
                        {
                            t.detail = Some(detail.clone());
                        }
                        if !locations.is_empty() {
                            t.locations = locations.clone();
                        }
                    }
                    NormalizedSessionEvent::ToolCallOutputDelta { tool_call_id, text } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        let t = turn.ensure_tool(tool_call_id);
                        t.output.push_str(text);
                    }
                    NormalizedSessionEvent::ToolCallDiff {
                        tool_call_id,
                        diffs,
                    } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        let t = turn.ensure_tool(tool_call_id);
                        t.diffs.extend(diffs.clone());
                    }
                    NormalizedSessionEvent::PlanUpdate { entries } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        turn.flush_thought();
                        turn.flush_response();
                        turn.blocks.push(RenderedBlock::Plan(entries.clone()));
                    }
                    NormalizedSessionEvent::PermissionRequested {
                        approval_id, title, ..
                    } => {
                        pending_permissions.insert(approval_id.clone(), title.clone());
                    }
                    NormalizedSessionEvent::PermissionResolved {
                        approval_id,
                        decision,
                    } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        let title = pending_permissions
                            .remove(approval_id)
                            .unwrap_or_else(|| approval_id.clone());
                        let outcome = match decision {
                            PermissionDecision::Selected(opt) => format!("Approved (`{opt}`)"),
                            PermissionDecision::Cancelled => "Cancelled".to_string(),
                        };
                        turn.blocks
                            .push(RenderedBlock::Permission(format!("{title} — {outcome}")));
                    }
                    NormalizedSessionEvent::Notice { level, message } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        turn.blocks.push(RenderedBlock::Notice {
                            level: level.clone(),
                            message: message.clone(),
                        });
                    }
                    NormalizedSessionEvent::AuthRequired { message } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        turn.blocks.push(RenderedBlock::Notice {
                            level: "auth_required".into(),
                            message: message.clone(),
                        });
                    }
                    NormalizedSessionEvent::AgentExited {
                        exit_code,
                        stderr_tail,
                    } => {
                        let turn = ensure_turn(&mut turns, &mut turn_counter);
                        let msg = if stderr_tail.trim().is_empty() {
                            format!("Agent exited (code: {exit_code:?})")
                        } else {
                            format!("Agent exited (code: {exit_code:?}): {}", stderr_tail.trim())
                        };
                        turn.blocks.push(RenderedBlock::Notice {
                            level: "agent_exited".into(),
                            message: msg,
                        });
                    }
                    NormalizedSessionEvent::TurnCompleted { stop_reason } => {
                        if let Some(turn) = turns.last_mut() {
                            turn.finish();
                            turn.stop_reason = Some(stop_reason.clone());
                        }
                    }
                    NormalizedSessionEvent::StateChanged { .. }
                    | NormalizedSessionEvent::ControllerChanged { .. }
                    | NormalizedSessionEvent::DetachedByTakeover { .. }
                    | NormalizedSessionEvent::BrokerDisconnected { .. }
                    | NormalizedSessionEvent::AvailableCommandsUpdated { .. }
                    | NormalizedSessionEvent::CurrentModeUpdated { .. }
                    | NormalizedSessionEvent::UsageUpdated { .. }
                    | NormalizedSessionEvent::IdentityBundleRefreshed { .. }
                    | NormalizedSessionEvent::ListeningPortsChanged { .. }
                    | NormalizedSessionEvent::CheckpointCaptured { .. } => {}
                }
            }
        }
    }

    for turn in &mut turns {
        turn.finish();
    }

    let mut out = String::new();
    out.push_str("# Remote Agents Local Session Transcript\n\n");
    if let Some(h) = header {
        out.push_str(&format!("- **Session**: `{}`\n", h.session_id));
        out.push_str(&format!("- **Mode**: `{}`\n", h.mode));
        if let Some(up) = upstream_sid.as_deref().filter(|s| !s.is_empty()) {
            out.push_str(&format!("- **Upstream Session**: `{up}`\n"));
        }
        let host_disp = match &h.remote_hostname {
            Some(rh) if rh != &h.host_alias => format!("{} ({rh})", h.host_alias),
            _ => h.host_alias.clone(),
        };
        out.push_str(&format!("- **Host**: `{host_disp}`\n"));
        out.push_str(&format!("- **Workspace**: `{}`\n", h.workspace));
        if let Some(br) = h.git_branch.as_deref().filter(|s| !s.is_empty()) {
            out.push_str(&format!("- **Branch**: `{br}`\n"));
        }
        if let Some(wt) = h.worktree.as_deref().filter(|s| !s.is_empty()) {
            out.push_str(&format!("- **Worktree**: `{wt}`\n"));
        }
        let agent_model = match active_model.as_deref() {
            Some(m) => format!("{} ({m})", h.agent_id),
            None => h.agent_id.clone(),
        };
        out.push_str(&format!("- **Agent**: `{agent_model}`\n"));
        out.push_str(&format!(
            "- **Started**: {}\n",
            format_utc_iso(h.created_at_ms)
        ));
    }
    if let Some(f) = footer {
        out.push_str(&format!("- **Ended**: {}\n", format_utc_iso(f.ended_at_ms)));
        out.push_str(&format!("- **Exit Reason**: `{}`\n", f.exit_reason));
    } else {
        if let Some(last_ms) = last_event_ms {
            out.push_str(&format!("- **Last Event**: {}\n", format_utc_iso(last_ms)));
        }
        out.push_str("- **Exit Reason**: `unfinalized (interrupted or crashed)`\n");
    }
    let display_turns = turns.iter().filter(|t| t.turn_number > 0).count();
    out.push_str(&format!("- **Turns**: {display_turns}\n\n"));

    for turn in &turns {
        out.push_str("---\n\n");
        if turn.turn_number == 0 {
            out.push_str("## Session Startup / Events\n\n");
        } else {
            out.push_str(&format!("## Turn {}\n\n", turn.turn_number));
        }
        if !turn.prompt_text.trim().is_empty() {
            out.push_str("### Prompt\n\n");
            out.push_str(turn.prompt_text.trim_end());
            out.push_str("\n\n");
        }
        for block in &turn.blocks {
            match block {
                RenderedBlock::Thought(txt) => {
                    out.push_str("<details><summary>Thought</summary>\n\n");
                    out.push_str(txt.trim_end());
                    out.push_str("\n\n</details>\n\n");
                }
                RenderedBlock::Response(txt) => {
                    out.push_str("### Response\n\n");
                    out.push_str(txt.trim_end());
                    out.push_str("\n\n");
                }
                RenderedBlock::Plan(steps) => {
                    if !steps.is_empty() {
                        out.push_str("### Plan\n\n");
                        for step in steps {
                            out.push_str("- ");
                            out.push_str(step);
                            out.push('\n');
                        }
                        out.push('\n');
                    }
                }
                RenderedBlock::Tool(tool) => {
                    let title = if tool.title.is_empty() {
                        tool.tool_call_id.as_str()
                    } else {
                        tool.title.as_str()
                    };
                    let status_str = tool
                        .status
                        .as_ref()
                        .map(|s| format!(" ({s:?})"))
                        .unwrap_or_default();
                    out.push_str(&format!("### Tool: `{title}`{status_str}\n\n"));
                    if let Some(detail) = tool.detail.as_deref().filter(|d| !d.trim().is_empty()) {
                        out.push_str(detail.trim_end());
                        out.push_str("\n\n");
                    }
                    if !tool.locations.is_empty() {
                        out.push_str(&format!(
                            "- **Paths**: `{}`\n\n",
                            tool.locations.join("`, `")
                        ));
                    }
                    if !tool.output.trim().is_empty() {
                        out.push_str("```text\n");
                        out.push_str(tool.output.trim_end());
                        out.push_str("\n```\n\n");
                    }
                    for diff in &tool.diffs {
                        out.push_str(&format!("#### Diff: `{}`\n\n", diff.path));
                        if let Some(patch) = diff.patch.as_deref().filter(|p| !p.trim().is_empty())
                        {
                            out.push_str("```diff\n");
                            out.push_str(patch.trim_end());
                            out.push_str("\n```\n\n");
                        } else if diff.old_text.is_some() || diff.new_text.is_some() {
                            if let Some(old) = diff.old_text.as_deref() {
                                out.push_str("```text\n--- old\n");
                                out.push_str(old.trim_end());
                                out.push_str("\n```\n\n");
                            }
                            if let Some(new) = diff.new_text.as_deref() {
                                out.push_str("```text\n+++ new\n");
                                out.push_str(new.trim_end());
                                out.push_str("\n```\n\n");
                            }
                        }
                    }
                }
                RenderedBlock::Permission(msg) => {
                    out.push_str(&format!("- **Permission**: {msg}\n\n"));
                }
                RenderedBlock::Notice { level, message } => {
                    out.push_str(&format!("> **[{level}]** {}\n\n", message.trim()));
                }
            }
        }
        if let Some(reason) = &turn.stop_reason {
            out.push_str(&format!("*Turn completed: `{reason}`*\n\n"));
        }
    }

    out.trim_end().to_string() + "\n"
}

fn ensure_turn<'a>(
    turns: &'a mut Vec<TurnRenderState>,
    turn_counter: &mut u64,
) -> &'a mut TurnRenderState {
    if turns.is_empty() {
        turns.push(TurnRenderState::new(0, String::new()));
    }
    let _ = turn_counter;
    turns.last_mut().expect("non-empty turns")
}

fn summarize_jsonl_file(path: &Path) -> anyhow::Result<Option<LocalTeleportSessionSummary>> {
    let meta = std::fs::metadata(path)?;
    let file = File::open(path)?;
    let reader = BufReader::new(file);

    let mut header: Option<TeleportHistoryHeader> = None;
    let mut footer: Option<TeleportHistoryFooter> = None;
    let mut turn_count = 0u64;
    let mut total_events = 0u64;
    let mut last_ts = 0i64;
    let mut prompt_preview: Option<String> = None;

    for raw in reader.lines() {
        let Ok(raw) = raw else {
            break;
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(line) = serde_json::from_str::<TeleportHistoryLine>(trimmed) else {
            continue;
        };
        match line {
            TeleportHistoryLine::Header(h) => {
                last_ts = last_ts.max(h.created_at_ms);
                header = Some(h);
            }
            TeleportHistoryLine::Event { event } => {
                total_events += 1;
                last_ts = last_ts.max(event.timestamp_ms);
                if let NormalizedSessionEvent::UserMessage { text } = &event.event {
                    turn_count += 1;
                    if prompt_preview.is_none() {
                        let first_line = text.lines().next().unwrap_or("").trim();
                        if !first_line.is_empty() {
                            let clipped: String = first_line.chars().take(80).collect();
                            prompt_preview = Some(clipped);
                        }
                    }
                }
            }
            TeleportHistoryLine::Footer(f) => {
                last_ts = last_ts.max(f.ended_at_ms);
                footer = Some(f);
            }
        }
    }

    let Some(h) = header else {
        return Ok(None);
    };

    let md_candidate = path.with_extension("md");
    let markdown_path = md_candidate.exists().then_some(md_candidate);
    let size_bytes = meta.len()
        + markdown_path
            .as_ref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map_or(0, |m| m.len());

    Ok(Some(LocalTeleportSessionSummary {
        session_id: h.session_id,
        mode: h.mode,
        agent_id: h.agent_id,
        host_alias: h.host_alias,
        workspace: h.workspace,
        git_branch: h.git_branch,
        created_at_ms: h.created_at_ms,
        updated_at_ms: last_ts.max(h.created_at_ms),
        turn_count: footer.as_ref().map_or(turn_count, |f| f.turn_count),
        total_events: footer.as_ref().map_or(total_events, |f| f.total_events),
        exit_reason: footer.map(|f| f.exit_reason),
        prompt_preview,
        jsonl_path: path.to_path_buf(),
        markdown_path,
        size_bytes,
    }))
}

fn write_jsonl_line(
    writer: &mut BufWriter<File>,
    line: &TeleportHistoryLine,
) -> anyhow::Result<()> {
    serde_json::to_writer(&mut *writer, line)?;
    writer.write_all(b"\n")?;
    Ok(())
}

fn open_private_append(path: &Path) -> std::io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let file = OpenOptions::new()
            .create(true)
            .append(true)
            .mode(0o600)
            .open(path)?;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
        Ok(file)
    }
    #[cfg(not(unix))]
    {
        OpenOptions::new().create(true).append(true).open(path)
    }
}

fn write_private_atomic(path: &Path, bytes: &[u8]) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("missing parent directory for {}", path.display()))?;
    let fname = path
        .file_name()
        .and_then(|s| s.to_str())
        .unwrap_or("transcript.md");
    let tmp = parent.join(format!(".{fname}.tmp-{}", Uuid::new_v4().simple()));
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .mode(0o600)
            .open(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        drop(f);
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    #[cfg(not(unix))]
    {
        std::fs::write(&tmp, bytes)?;
    }
    std::fs::rename(&tmp, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&tmp);
    })?;
    Ok(())
}

fn sanitize_filename_component(raw: &str, max_len: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-');
    let clipped: String = trimmed.chars().take(max_len).collect();
    let final_part = clipped.trim_matches('-');
    if final_part.is_empty() {
        "session".to_string()
    } else {
        final_part.to_string()
    }
}

/// Convert UNIX milliseconds into UTC `(year, month, day, hour, minute, second)`.
fn utc_parts_from_ms(ms: i64) -> (i64, u32, u32, u32, u32, u32) {
    let total_secs = ms.div_euclid(1000);
    let days = total_secs.div_euclid(86_400);
    let sod = total_secs.rem_euclid(86_400) as u32;
    let hour = sod / 3600;
    let minute = (sod % 3600) / 60;
    let second = sod % 60;

    // Howard Hinnant's civil-from-days algorithm (days since 1970-01-01).
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = (z - era * 146_097) as u32;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = (yoe as i64) + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = y + if month <= 2 { 1 } else { 0 };
    (year, month, day, hour, minute, second)
}

fn format_utc_filename_stamp(ms: i64) -> String {
    let (y, m, d, hh, mm, ss) = utc_parts_from_ms(ms);
    format!("{y:04}{m:02}{d:02}-{hh:02}{mm:02}{ss:02}")
}

/// Format UNIX milliseconds as an ISO-8601 UTC timestamp string.
#[must_use]
pub fn format_utc_iso(ms: i64) -> String {
    let (y, m, d, hh, mm, ss) = utc_parts_from_ms(ms);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

#[cfg(test)]
mod tests {
    use super::*;
    use ra_proto::EphemeralAuthFile;
    use tempfile::TempDir;

    fn sample_params(dir: PathBuf, session_id: Uuid) -> TeleportHistoryParams {
        TeleportHistoryParams {
            dir,
            mode: LocalSessionMode::Teleport,
            session_id,
            upstream_session_id: Some("upstream-123".into()),
            agent_id: "opencode".into(),
            host_alias: "gpu/box:1".into(),
            remote_hostname: Some("gpu-01".into()),
            workspace: "/srv/app".into(),
            git_branch: Some("main".into()),
            worktree: None,
        }
    }

    #[test]
    fn incremental_record_and_finalize_creates_private_jsonl_and_markdown() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("teleport-sessions");
        let sid = Uuid::now_v7();
        let rec = TeleportHistoryRecorder::open(sample_params(target_dir.clone(), sid))
            .expect("open recorder");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir_mode = std::fs::metadata(&target_dir).unwrap().permissions().mode() & 0o777;
            let file_mode = std::fs::metadata(rec.jsonl_path())
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(dir_mode, 0o700);
            assert_eq!(file_mode, 0o600);
        }

        // IdentityBundleRefreshed must never be persisted to disk.
        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 0,
            timestamp_ms: 1000,
            event: NormalizedSessionEvent::IdentityBundleRefreshed {
                agent_id: "claude".into(),
                files: vec![EphemeralAuthFile {
                    relative_path: "creds.json".into(),
                    bytes: b"secret-token-xyz".to_vec(),
                }],
            },
        });

        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 1,
            timestamp_ms: 1001,
            event: NormalizedSessionEvent::UserMessage {
                text: "Check Cargo.toml".into(),
            },
        });
        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 2,
            timestamp_ms: 1002,
            event: NormalizedSessionEvent::ThoughtChunk {
                text: "Inspecting workspace".into(),
            },
        });
        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 3,
            timestamp_ms: 1003,
            event: NormalizedSessionEvent::ToolCallUpdate {
                tool_call_id: "tc-1".into(),
                title: Some("remote_read_file".into()),
                kind: Some(ToolCallKindLite::Read),
                status: Some(ToolCallStatusLite::Completed),
                detail: Some("path=Cargo.toml".into()),
                locations: vec!["Cargo.toml".into()],
            },
        });
        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 4,
            timestamp_ms: 1004,
            event: NormalizedSessionEvent::ToolCallOutputDelta {
                tool_call_id: "tc-1".into(),
                text: "[package]\nname = \"demo\"\n".into(),
            },
        });
        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 5,
            timestamp_ms: 1005,
            event: NormalizedSessionEvent::MessageChunk {
                text: "Found `demo` ".into(),
            },
        });
        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 6,
            timestamp_ms: 1006,
            event: NormalizedSessionEvent::MessageChunk {
                text: "package.".into(),
            },
        });
        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 7,
            timestamp_ms: 1007,
            event: NormalizedSessionEvent::TurnCompleted {
                stop_reason: "EndTurn".into(),
            },
        });

        let saved = rec
            .finalize("user_exit")
            .expect("finalize")
            .expect("non-empty saved");
        assert_eq!(saved.turn_count, 1);
        assert_eq!(saved.total_events, 7);
        assert!(saved.jsonl_path.exists());
        assert!(saved.markdown_path.exists());

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let md_mode = std::fs::metadata(&saved.markdown_path)
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(md_mode, 0o600);
        }

        let raw_jsonl = std::fs::read_to_string(&saved.jsonl_path).unwrap();
        assert!(!raw_jsonl.contains("secret-token-xyz"));

        let md = std::fs::read_to_string(&saved.markdown_path).unwrap();
        assert!(md.contains(&sid.to_string()));
        assert!(md.contains("Check Cargo.toml"));
        assert!(md.contains("Inspecting workspace"));
        assert!(md.contains("remote_read_file"));
        assert!(md.contains("Found `demo` package."));
        assert!(md.contains("`user_exit`"));

        // Finalize is idempotent.
        let again = rec.finalize("second_call").unwrap().unwrap();
        assert_eq!(again.markdown_path, saved.markdown_path);
    }

    #[test]
    fn empty_zero_turn_session_is_cleaned_up_on_finalize() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("teleport-sessions");
        let sid = Uuid::now_v7();
        let rec = TeleportHistoryRecorder::open(sample_params(target_dir, sid)).unwrap();
        let jsonl = rec.jsonl_path().to_path_buf();
        let md = rec.markdown_path().to_path_buf();

        rec.record_event(&SequencedEvent {
            session_id: sid,
            seq: 1,
            timestamp_ms: 1000,
            event: NormalizedSessionEvent::SessionCreated {
                agent_id: "opencode".into(),
                upstream_session_id: "up-1".into(),
                cwd: "/srv/app".into(),
            },
        });

        let res = rec.finalize("user_exit").unwrap();
        assert!(res.is_none());
        assert!(!jsonl.exists(), "empty jsonl should be removed");
        assert!(!md.exists(), "markdown should not be created");
    }

    #[test]
    fn crash_recovery_renders_unfinalized_jsonl_and_ignores_truncated_tail() {
        let tmp = TempDir::new().unwrap();
        let target_dir = tmp.path().join("teleport-sessions");
        let sid = Uuid::now_v7();
        let jsonl_path = {
            let rec =
                TeleportHistoryRecorder::open(sample_params(target_dir.clone(), sid)).unwrap();
            rec.record_event(&SequencedEvent {
                session_id: sid,
                seq: 1,
                timestamp_ms: 2000,
                event: NormalizedSessionEvent::UserMessage {
                    text: "Recover me".into(),
                },
            });
            rec.record_event(&SequencedEvent {
                session_id: sid,
                seq: 2,
                timestamp_ms: 2001,
                event: NormalizedSessionEvent::MessageChunk {
                    text: "Partial answer".into(),
                },
            });
            rec.jsonl_path().to_path_buf()
            // Dropped without finalize()!
        };

        // Simulate truncated trailing line from mid-write crash.
        let mut f = OpenOptions::new().append(true).open(&jsonl_path).unwrap();
        writeln!(f, "{{\"kind\":\"event\",\"truncated").unwrap();

        let md = render_jsonl_file_to_markdown(&jsonl_path).unwrap();
        assert!(md.contains("Recover me"));
        assert!(md.contains("Partial answer"));
        assert!(md.contains("unfinalized"));

        let listed = list_local_teleport_sessions(&target_dir, None).unwrap();
        assert_eq!(listed.len(), 1);
        assert_eq!(listed[0].session_id, sid);
        assert!(listed[0].markdown_path.is_none());
        assert_eq!(listed[0].prompt_preview.as_deref(), Some("Recover me"));
    }

    #[test]
    fn list_find_and_prune_local_sessions() {
        let tmp = TempDir::new().unwrap();
        let dir = tmp.path().join("teleport-sessions");
        let mut sids = Vec::new();
        for (i, host) in ["alpha", "beta", "alpha"].iter().enumerate() {
            let sid = Uuid::now_v7();
            sids.push(sid);
            let mut p = sample_params(dir.clone(), sid);
            p.host_alias = (*host).into();
            if i == 2 {
                p.mode = LocalSessionMode::Mesh;
            }
            let rec = TeleportHistoryRecorder::open(p).unwrap();
            rec.record_event(&SequencedEvent {
                session_id: sid,
                seq: 1,
                timestamp_ms: (i as i64 + 1) * 1000,
                event: NormalizedSessionEvent::UserMessage {
                    text: format!("Prompt {i}"),
                },
            });
            rec.finalize("user_exit").unwrap();
            std::thread::sleep(std::time::Duration::from_millis(5));
        }

        let all = list_local_teleport_sessions(&dir, None).unwrap();
        assert_eq!(all.len(), 3);
        assert_eq!(all[0].session_id, sids[2]);
        assert_eq!(all[0].mode, LocalSessionMode::Mesh);

        let alpha_only = list_local_teleport_sessions(&dir, Some("alpha")).unwrap();
        assert_eq!(alpha_only.len(), 2);

        let found = find_local_teleport_session(&dir, &sids[1].to_string()[..18]).unwrap();
        assert!(found.to_string_lossy().contains(&sids[1].to_string()));

        let report = prune_local_teleport_sessions(&dir, None, Some(1)).unwrap();
        assert_eq!(report.sessions_deleted, 2);
        assert_eq!(report.files_deleted, 4);
        assert!(report.reclaimed_bytes > 0);
        assert_eq!(list_local_teleport_sessions(&dir, None).unwrap().len(), 1);
    }
}
