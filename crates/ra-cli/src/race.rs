use crate::client::DaemonClient;
use crate::orchestrator::connect_host_daemon;
use anyhow::{Context, bail};
use ra_config::{AppConfig, resolve_agent};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuthMode, DaemonRequest, DaemonResponse,
    NormalizedSessionEvent, PermissionDecision, PermissionMode, RemoteGitDiffSummary,
    SequencedEvent, SshBackendKind, WorktreeSpec,
};
use ra_ssh::shell_join_posix;
use serde::Serialize;
use std::collections::HashMap;
use std::io::{IsTerminal, Write};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::{Mutex, mpsc};
use uuid::Uuid;

pub struct RaceRunParams {
    pub host_alias: String,
    pub workspace: Option<String>,
    pub agents: Vec<String>,
    pub prompt: String,
    pub verify: Option<String>,
    pub repair_turns: u8,
    pub timeout_secs: Option<u64>,
    pub permission_mode: PermissionMode,
    pub protocol_preference: AcpProtocolPreference,
    pub auth_mode: AuthMode,
    pub pick: Option<String>,
    pub auto_apply_winner: bool,
    pub keep_worktrees: bool,
    pub json_mode: bool,
    pub use_tui: bool,
    pub inline_mode: bool,
    pub batch: bool,
    pub ssh_backend: SshBackendKind,
}

#[derive(Debug, Clone, Serialize)]
pub struct RaceContestantResult {
    pub agent_id: String,
    pub session_id: Option<String>,
    pub worktree_path: Option<String>,
    pub branch: Option<String>,
    pub stop_reason: Option<String>,
    pub verify_exit_code: Option<i32>,
    pub verify_passed: Option<bool>,
    pub verify_output: Option<String>,
    pub repair_attempts: u8,
    pub changed_files: u32,
    pub added: u32,
    pub removed: u32,
    #[serde(skip)]
    pub diff_summary: Option<RemoteGitDiffSummary>,
    pub unified_diff: String,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct RaceScoreboard {
    pub host: String,
    pub workspace: String,
    pub prompt: String,
    pub verify_command: Option<String>,
    pub contestants: Vec<RaceContestantResult>,
    pub applied_winner: Option<String>,
    pub cleaned_worktrees: usize,
}

/// Run multiple coding agents concurrently in isolated remote Git worktrees, automatically verify
/// each candidate with `--verify`, display a comparison scoreboard, and optionally apply the winner.
pub async fn run_worktree_race(cfg: &AppConfig, params: RaceRunParams) -> anyhow::Result<()> {
    if params.agents.is_empty() {
        bail!("--agents must list at least one agent (e.g. `--agents claude,codex,opencode`)");
    }

    let mut resolved_agents = Vec::with_capacity(params.agents.len());
    for name in &params.agents {
        let trimmed = name.trim();
        if trimmed.is_empty() {
            continue;
        }
        let spec = resolve_agent(trimmed, &cfg.agents)
            .ok_or_else(|| anyhow::anyhow!("unknown agent `{trimmed}` in --agents"))?;
        resolved_agents.push(spec);
    }
    if resolved_agents.is_empty() {
        bail!("no valid agents specified in --agents");
    }

    let (client, _bridge) =
        connect_host_daemon(cfg, &params.host_alias, params.batch, params.ssh_backend).await?;
    let client = Arc::new(client);

    let requested_ws = params
        .workspace
        .clone()
        .or_else(|| {
            cfg.hosts
                .get(&params.host_alias)
                .and_then(|h| h.default_workspace.clone())
        })
        .unwrap_or_else(|| ".".to_string());

    let DaemonResponse::Workspace(ws) = client
        .request(DaemonRequest::WorkspaceInspect {
            path: requested_ws.clone(),
        })
        .await?
    else {
        bail!("unexpected WorkspaceInspect response");
    };
    if !ws.exists || !ws.is_dir {
        bail!(
            "remote workspace `{}` does not exist or is not a directory",
            ws.canonical_path
        );
    }
    if ws.git_root.is_none() {
        bail!(
            "remote workspace `{}` is not a Git repository (`race` requires Git worktrees)",
            ws.canonical_path
        );
    }

    let canonical_ws = ws.canonical_path;
    let run_tag = &Uuid::new_v4().simple().to_string()[..6];

    if !params.json_mode {
        println!(
            "[race] launching {} contestants on `{}` ({}) [tag={run_tag}]",
            resolved_agents.len(),
            params.host_alias,
            canonical_ws
        );
    }

    // Demux live session events by `session_id` over one shared Mux v3 bridge.
    let routes: Arc<Mutex<HashMap<Uuid, mpsc::UnboundedSender<SequencedEvent>>>> =
        Arc::new(Mutex::new(HashMap::new()));
    let pump_client = Arc::clone(&client);
    let pump_routes = Arc::clone(&routes);
    let event_pump = tokio::spawn(async move {
        while let Some(ev) = pump_client.next_event().await {
            let tx = pump_routes.lock().await.get(&ev.session_id).cloned();
            if let Some(tx) = tx {
                let _ = tx.send(ev);
            }
        }
    });

    let mut futs = Vec::with_capacity(resolved_agents.len());
    for (idx, agent_entry) in resolved_agents.into_iter().enumerate() {
        let client_c = Arc::clone(&client);
        let routes_c = Arc::clone(&routes);
        let ws_c = canonical_ws.clone();
        let prompt_c = params.prompt.clone();
        let verify_c = params.verify.clone();
        let tag_c = run_tag.to_string();
        let perm = params.permission_mode;
        let proto = params.protocol_preference;
        let auth = params.auth_mode;
        let repair_turns = params.repair_turns;
        let timeout_secs = params.timeout_secs;
        let json_mode = params.json_mode;

        futs.push(async move {
            run_single_contestant(
                client_c,
                routes_c,
                ws_c,
                tag_c,
                idx + 1,
                agent_entry,
                prompt_c,
                verify_c,
                repair_turns,
                timeout_secs,
                perm,
                proto,
                auth,
                json_mode,
            )
            .await
        });
    }

    let mut contestants = futures_util::future::join_all(futs).await;
    event_pump.abort();
    rank_contestants(&mut contestants);

    let will_open_tui = params.use_tui
        && !params.json_mode
        && !params.batch
        && params.pick.is_none()
        && !params.auto_apply_winner
        && std::io::stdin().is_terminal()
        && std::io::stdout().is_terminal();

    if !params.json_mode && !will_open_tui {
        print_scoreboard(&contestants);
    }

    // Decide whether to apply a winning diff into the main remote workspace.
    let chosen_idx = select_winner_index(&canonical_ws, &contestants, &params).await?;
    let mut applied_winner: Option<String> = None;
    if let Some(idx) = chosen_idx
        && let Some(winner) = contestants.get(idx)
        && let Some(wt_path) = winner.worktree_path.as_deref()
    {
        apply_worktree_diff_to_workspace(&client, wt_path, &canonical_ws)
            .await
            .with_context(|| {
                format!(
                    "failed applying winning diff from `{}` ({wt_path}) to `{canonical_ws}`",
                    winner.agent_id
                )
            })?;
        applied_winner = Some(winner.agent_id.clone());
        if !params.json_mode {
            println!(
                "[race] applied winning changes from `{}` into `{canonical_ws}`.",
                winner.agent_id
            );
        }
    }

    let mut cleaned_worktrees = 0usize;
    if !params.keep_worktrees {
        for c in &contestants {
            if let Some(ref wt_path) = c.worktree_path
                && client
                    .request(DaemonRequest::WorktreeRemove {
                        worktree_path: wt_path.clone(),
                        force: true,
                    })
                    .await
                    .is_ok()
            {
                cleaned_worktrees += 1;
            }
        }
    }

    let scoreboard = RaceScoreboard {
        host: params.host_alias,
        workspace: canonical_ws,
        prompt: params.prompt,
        verify_command: params.verify,
        contestants,
        applied_winner,
        cleaned_worktrees,
    };

    if params.json_mode {
        println!("{}", serde_json::to_string_pretty(&scoreboard)?);
    } else if !params.keep_worktrees && cleaned_worktrees > 0 {
        println!("[race] cleaned up {cleaned_worktrees} temporary race worktree(s).");
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn run_single_contestant(
    client: Arc<DaemonClient>,
    routes: Arc<Mutex<HashMap<Uuid, mpsc::UnboundedSender<SequencedEvent>>>>,
    repo_workspace: String,
    run_tag: String,
    slot: usize,
    agent: ra_config::AgentCatalogEntry,
    prompt: String,
    verify: Option<String>,
    repair_turns: u8,
    timeout_secs: Option<u64>,
    permission_mode: PermissionMode,
    protocol_preference: AcpProtocolPreference,
    auth_mode: AuthMode,
    json_mode: bool,
) -> RaceContestantResult {
    let started = Instant::now();
    let deadline = timeout_secs.map(|s| started + Duration::from_secs(s));
    let safe_agent: String = agent
        .id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    let wt_name = format!("race-{run_tag}-{slot}-{safe_agent}");
    let branch_name = format!("ra/{wt_name}");

    let mut res = RaceContestantResult {
        agent_id: agent.id.clone(),
        session_id: None,
        worktree_path: None,
        branch: None,
        stop_reason: None,
        verify_exit_code: None,
        verify_passed: None,
        verify_output: None,
        repair_attempts: 0,
        changed_files: 0,
        added: 0,
        removed: 0,
        diff_summary: None,
        unified_diff: String::new(),
        duration_ms: 0,
        error: None,
    };

    let wt = match client
        .request(DaemonRequest::WorktreeCreate {
            repo_path: repo_workspace,
            spec: WorktreeSpec {
                name: Some(wt_name.clone()),
                branch: Some(branch_name),
                create_branch: true,
            },
        })
        .await
    {
        Ok(DaemonResponse::WorktreeReady {
            worktree_path,
            branch,
            ..
        }) => (worktree_path, branch),
        Ok(other) => {
            res.error = Some(format!("unexpected WorktreeCreate response: {other:?}"));
            res.duration_ms = started.elapsed().as_millis() as u64;
            return res;
        }
        Err(err) => {
            res.error = Some(format!("worktree creation failed: {err}"));
            res.duration_ms = started.elapsed().as_millis() as u64;
            return res;
        }
    };
    res.worktree_path = Some(wt.0.clone());
    res.branch = Some(wt.1);

    let session = match client
        .request(DaemonRequest::SessionCreate {
            agent_id: agent.id.clone(),
            command: agent.command.clone(),
            args: agent.args.clone(),
            cwd: wt.0.clone(),
            additional_directories: Vec::new(),
            permission_mode,
            extra_env: Vec::new(),
            protocol_preference,
            requested_session_id: None,
            auth_mode,
            native_codex: false,
        })
        .await
    {
        Ok(DaemonResponse::SessionCreated(s)) => s,
        Ok(other) => {
            res.error = Some(format!("unexpected SessionCreate response: {other:?}"));
            res.duration_ms = started.elapsed().as_millis() as u64;
            return res;
        }
        Err(err) => {
            res.error = Some(format!("session creation failed: {err}"));
            res.duration_ms = started.elapsed().as_millis() as u64;
            return res;
        }
    };
    let sid = session.ra_session_id;
    res.session_id = Some(sid.to_string());

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
    routes.lock().await.insert(sid, ev_tx);

    if let Err(err) = client
        .request(DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
    {
        routes.lock().await.remove(&sid);
        res.error = Some(format!("session attach failed: {err}"));
        res.duration_ms = started.elapsed().as_millis() as u64;
        return res;
    }

    if !json_mode {
        eprintln!("[race:{slot}:{}] started in {}", agent.id, wt.0);
    }

    if let Err(err) = run_turn(&client, sid, prompt, deadline, &mut ev_rx).await {
        res.error = Some(err);
    } else {
        res.stop_reason = Some("EndTurn".into());
    }

    // Run optional `--verify` inside this contestant's worktree + optional self-repair turns.
    if res.error.is_none()
        && let Some(ref verify_cmd) = verify
    {
        let mut attempt = 0u8;
        loop {
            match run_remote_verify(&client, &wt.0, verify_cmd, deadline).await {
                Ok((code, output)) => {
                    let passed = code == Some(0);
                    res.verify_exit_code = code;
                    res.verify_passed = Some(passed);
                    res.verify_output = Some(output.clone());
                    if !json_mode {
                        let badge = if passed { "PASS" } else { "FAIL" };
                        eprintln!(
                            "[race:{slot}:{}] verify -> {badge} (exit {:?})",
                            agent.id, code
                        );
                    }
                    if passed || attempt >= repair_turns {
                        break;
                    }
                    attempt += 1;
                    res.repair_attempts = attempt;
                    let repair_prompt = format!(
                        "The verification command `{verify_cmd}` failed with exit code {:?}.\nOutput:\n{output}\n\nPlease fix the failure and ensure `{verify_cmd}` passes.",
                        code
                    );
                    if let Err(err) =
                        run_turn(&client, sid, repair_prompt, deadline, &mut ev_rx).await
                    {
                        res.error = Some(err);
                        break;
                    }
                }
                Err(err) => {
                    res.error = Some(format!("verify execution failed: {err}"));
                    break;
                }
            }
        }
    }

    // Collect diff summary before stopping session.
    if let Ok(DaemonResponse::WorkspaceGitDiffResult(diff)) = client
        .request(DaemonRequest::WorkspaceGitDiff {
            session_id: sid,
            path: None,
        })
        .await
    {
        populate_diff_fields(&mut res, diff);
    }

    let _ = client
        .request(DaemonRequest::SessionStop { session_id: sid })
        .await;
    routes.lock().await.remove(&sid);
    res.duration_ms = started.elapsed().as_millis() as u64;
    res
}

async fn run_turn(
    client: &DaemonClient,
    session_id: Uuid,
    prompt: String,
    deadline: Option<Instant>,
    ev_rx: &mut mpsc::UnboundedReceiver<SequencedEvent>,
) -> Result<String, String> {
    client
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: prompt,
        })
        .await
        .map_err(|e| format!("send prompt failed: {e}"))?;

    loop {
        let next = if let Some(dl) = deadline {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                let _ = client
                    .request(DaemonRequest::SessionCancel { session_id })
                    .await;
                return Err("contestant turn timed out".into());
            }
            match tokio::time::timeout(rem, ev_rx.recv()).await {
                Ok(ev) => ev,
                Err(_) => {
                    let _ = client
                        .request(DaemonRequest::SessionCancel { session_id })
                        .await;
                    return Err("contestant turn timed out".into());
                }
            }
        } else {
            ev_rx.recv().await
        };

        let Some(seq_ev) = next else {
            return Err("daemon event stream closed before turn completed".into());
        };
        match seq_ev.event {
            NormalizedSessionEvent::TurnCompleted { stop_reason } => return Ok(stop_reason),
            NormalizedSessionEvent::PermissionRequested { approval_id, .. } => {
                let _ = client
                    .request(DaemonRequest::SessionRespondPermission {
                        session_id,
                        approval_id,
                        decision: PermissionDecision::Cancelled,
                    })
                    .await;
            }
            NormalizedSessionEvent::AuthRequired { message } => {
                return Err(format!("auth required: {message}"));
            }
            NormalizedSessionEvent::AgentExited {
                exit_code,
                stderr_tail,
            } => {
                return Err(format!("agent exited ({exit_code:?}): {stderr_tail}"));
            }
            _ => {}
        }
    }
}

async fn run_remote_verify(
    client: &DaemonClient,
    worktree_path: &str,
    verify_cmd: &str,
    deadline: Option<Instant>,
) -> anyhow::Result<(Option<i32>, String)> {
    let rem_ms = deadline.map(|dl| {
        dl.saturating_duration_since(Instant::now())
            .as_millis()
            .max(1) as u64
    });
    let DaemonResponse::RemotePtySpawned { pty_id } = client
        .request(DaemonRequest::RemotePtySpawn {
            cwd: worktree_path.to_string(),
            command: "sh".into(),
            args: vec!["-lc".into(), verify_cmd.to_string()],
            env: Vec::new(),
            cols: 120,
            rows: 40,
            workspace: Some(worktree_path.to_string()),
            additional_directories: Vec::new(),
        })
        .await?
    else {
        bail!("unexpected RemotePtySpawn response");
    };

    let DaemonResponse::RemotePtyExit { exit_code, .. } = client
        .request(DaemonRequest::RemotePtyWait {
            pty_id,
            timeout_ms: rem_ms,
        })
        .await?
    else {
        bail!("unexpected RemotePtyWait response");
    };

    let output = match client
        .request(DaemonRequest::RemotePtyOutput { pty_id })
        .await
    {
        Ok(DaemonResponse::RemotePtyOutputResult { output, .. }) => output,
        _ => String::new(),
    };
    let _ = client
        .request(DaemonRequest::RemotePtyRelease { pty_id })
        .await;
    Ok((exit_code, output))
}

async fn apply_worktree_diff_to_workspace(
    client: &DaemonClient,
    worktree_path: &str,
    main_workspace: &str,
) -> anyhow::Result<()> {
    let wt_q = shell_join_posix(&[worktree_path.to_string()]);
    let main_q = shell_join_posix(&[main_workspace.to_string()]);
    // Stage everything inside the isolated worktree so newly created untracked files are included
    // in the binary patch applied cleanly into the main workspace working tree.
    let script = format!(
        "git -C {wt_q} add -A && \
         patch=$(git -C {wt_q} diff --cached --binary); \
         if [ -n \"$patch\" ]; then \
             git -C {wt_q} diff --cached --binary | git -C {main_q} apply --whitespace=nowarn; \
         fi"
    );
    let (code, output) = run_remote_verify(client, main_workspace, &script, None).await?;
    if code != Some(0) {
        bail!("git apply failed (exit {code:?}): {output}");
    }
    Ok(())
}

fn populate_diff_fields(res: &mut RaceContestantResult, diff: RemoteGitDiffSummary) {
    res.changed_files = diff.changed_files;
    res.added = diff.added;
    res.removed = diff.removed;
    let mut joined = String::new();
    for f in &diff.files {
        if !f.unified_diff.is_empty() {
            joined.push_str(&f.unified_diff);
            if !joined.ends_with('\n') {
                joined.push('\n');
            }
        }
    }
    res.unified_diff = joined;
    res.diff_summary = Some(diff);
}

/// Sort contestants: verify PASS -> verify N/A (no error) -> verify FAIL -> error; tie-break by speed.
pub fn rank_contestants(results: &mut [RaceContestantResult]) {
    results.sort_by_key(|c| {
        let tier: u8 = match (c.error.is_some(), c.verify_passed) {
            (false, Some(true)) => 0,
            (false, None) => 1,
            (false, Some(false)) => 2,
            (true, _) => 3,
        };
        (tier, c.duration_ms)
    });
}

async fn select_winner_index(
    canonical_ws: &str,
    contestants: &[RaceContestantResult],
    params: &RaceRunParams,
) -> anyhow::Result<Option<usize>> {
    if let Some(ref pick_agent) = params.pick {
        let idx = contestants
            .iter()
            .position(|c| c.agent_id.eq_ignore_ascii_case(pick_agent))
            .ok_or_else(|| {
                anyhow::anyhow!("--pick agent `{pick_agent}` not found in race results")
            })?;
        return Ok(Some(idx));
    }

    if params.auto_apply_winner {
        if let Some(first) = contestants.first()
            && first.error.is_none()
            && first.verify_passed != Some(false)
        {
            return Ok(Some(0));
        }
        return Ok(None);
    }

    if params.json_mode || params.batch || !std::io::stdin().is_terminal() {
        return Ok(None);
    }

    if params.use_tui && std::io::stdout().is_terminal() {
        let summary = ra_tui::race_view::RaceArenaSummary {
            host: params.host_alias.clone(),
            workspace: canonical_ws.to_string(),
            prompt: params.prompt.clone(),
            verify_command: params.verify.clone(),
        };
        let views: Vec<ra_tui::race_view::RaceContestantView> = contestants
            .iter()
            .map(|c| ra_tui::race_view::RaceContestantView {
                agent_id: c.agent_id.clone(),
                branch: c.branch.clone(),
                verify_passed: c.verify_passed,
                verify_exit_code: c.verify_exit_code,
                verify_output: c.verify_output.clone(),
                changed_files: c.changed_files,
                added: c.added,
                removed: c.removed,
                diff_summary: c.diff_summary.clone(),
                unified_diff: c.unified_diff.clone(),
                duration_ms: c.duration_ms,
                error: c.error.clone(),
            })
            .collect();
        return ra_tui::race_view::run_race_picker_tui(summary, views, params.inline_mode).await;
    }

    loop {
        print!(
            "Pick winner to apply to main workspace [1-{}, `d<N>` to view diff, Enter to skip]: ",
            contestants.len()
        );
        let _ = std::io::stdout().flush();
        let mut line = String::new();
        if std::io::stdin().read_line(&mut line).is_err() {
            return Ok(None);
        }
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        if let Some(rest) = trimmed.strip_prefix('d')
            && let Ok(n) = rest.trim().parse::<usize>()
            && (1..=contestants.len()).contains(&n)
        {
            let c = &contestants[n - 1];
            println!("\n--- Diff for #{} ({}) ---", n, c.agent_id);
            if c.unified_diff.trim().is_empty() {
                println!("(no diff)");
            } else {
                println!("{}", c.unified_diff);
            }
            continue;
        }
        if let Ok(n) = trimmed.parse::<usize>()
            && (1..=contestants.len()).contains(&n)
        {
            return Ok(Some(n - 1));
        }
        println!("Invalid selection `{trimmed}`.");
    }
}

fn print_scoreboard(contestants: &[RaceContestantResult]) {
    println!("\n=== Parallel Worktree Arena Scoreboard ===");
    println!(
        "  {:<3} {:<14} {:<8} {:<20} {:<9} Status",
        "#", "Agent", "Verify", "Diff", "Time"
    );
    for (idx, c) in contestants.iter().enumerate() {
        let verify_col = match c.verify_passed {
            Some(true) => "PASS",
            Some(false) => "FAIL",
            None => "N/A",
        };
        let diff_col = format!("+{} -{} ({}f)", c.added, c.removed, c.changed_files);
        let time_col = format!("{:.1}s", c.duration_ms as f64 / 1000.0);
        let status_col = match &c.error {
            Some(e) => format!("ERR: {e}"),
            None => c.branch.as_deref().unwrap_or("ok").to_string(),
        };
        println!(
            "  {:<3} {:<14} {:<8} {:<20} {:<9} {}",
            idx + 1,
            c.agent_id,
            verify_col,
            diff_col,
            time_col,
            status_col
        );
    }
    println!();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mk(agent: &str, verify: Option<bool>, err: Option<&str>, ms: u64) -> RaceContestantResult {
        RaceContestantResult {
            agent_id: agent.into(),
            session_id: None,
            worktree_path: None,
            branch: None,
            stop_reason: None,
            verify_exit_code: verify.map(|p| if p { 0 } else { 1 }),
            verify_passed: verify,
            verify_output: None,
            repair_attempts: 0,
            changed_files: 1,
            added: 5,
            removed: 1,
            diff_summary: None,
            unified_diff: String::new(),
            duration_ms: ms,
            error: err.map(str::to_string),
        }
    }

    #[test]
    fn ranks_passing_fastest_contestant_first() {
        let mut results = vec![
            mk("errored", None, Some("boom"), 100),
            mk("loser", Some(false), None, 200),
            mk("slow-pass", Some(true), None, 900),
            mk("fast-pass", Some(true), None, 400),
        ];
        rank_contestants(&mut results);
        let order: Vec<&str> = results.iter().map(|r| r.agent_id.as_str()).collect();
        assert_eq!(order, vec!["fast-pass", "slow-pass", "loser", "errored"]);
    }
}
