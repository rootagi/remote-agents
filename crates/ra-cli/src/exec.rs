use crate::orchestrator::connect_host_daemon;
use crate::ui::render_event;
use anyhow::Context;
use ra_config::{AppConfig, resolve_agent};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AuthMode, DaemonRequest, DaemonResponse,
    NormalizedSessionEvent, PermissionDecision, PermissionMode, SshBackendKind, WorktreeSpec,
};
use serde::Serialize;
use std::io::Read;
use std::path::PathBuf;
use std::time::{Duration, Instant};

/// Typed exit-code error returned by `remote-agents exec` for deterministic CI signaling:
/// - `2`: `--verify` command exited non-zero
/// - `124`: `--timeout` exceeded
#[derive(Debug)]
pub struct ExecExitError {
    pub code: u8,
    pub message: String,
    pub already_reported: bool,
}

impl std::fmt::Display for ExecExitError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for ExecExitError {}

pub struct ExecRunParams {
    pub agent_name: String,
    pub host_alias: String,
    pub workspace: Option<String>,
    pub prompt: Option<String>,
    pub verify: Option<String>,
    pub timeout_secs: Option<u64>,
    pub worktree: Option<String>,
    pub branch: Option<String>,
    pub additional_dirs: Vec<String>,
    pub permission_mode: PermissionMode,
    pub protocol_preference: AcpProtocolPreference,
    pub auth_mode: AuthMode,
    pub attach_files: Vec<PathBuf>,
    pub native_codex: bool,
    pub auto_undo_on_fail: bool,
    pub keep_session: bool,
    pub json_mode: bool,
    pub batch: bool,
    pub ssh_backend: SshBackendKind,
}

#[derive(Debug, Clone, Serialize)]
pub struct ExecSummary {
    #[serde(rename = "type")]
    pub kind: &'static str,
    pub host: String,
    pub agent: String,
    pub workspace: String,
    pub session_id: String,
    pub stop_reason: Option<String>,
    pub verify_command: Option<String>,
    pub verify_exit_code: Option<i32>,
    pub verify_output: Option<String>,
    pub undone_on_fail: bool,
    pub exit_code: u8,
    pub duration_ms: u64,
}

/// Run a non-interactive headless agent turn against a remote SSH host, optionally running
/// `--verify "<cmd>"` remotely afterward and emitting structured CI exit codes (`0`, `1`, `2`, `124`).
pub async fn run_headless_exec(cfg: &AppConfig, params: ExecRunParams) -> anyhow::Result<()> {
    let started = Instant::now();
    let prompt_text = resolve_exec_prompt(params.prompt.as_deref())?;
    let agent = resolve_agent(&params.agent_name, &cfg.agents)
        .ok_or_else(|| anyhow::anyhow!("unknown agent `{}`", params.agent_name))?;

    let (client, _bridge) =
        connect_host_daemon(cfg, &params.host_alias, params.batch, params.ssh_backend).await?;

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
        anyhow::bail!("unexpected WorkspaceInspect response");
    };
    if !ws.exists || !ws.is_dir {
        anyhow::bail!(
            "remote workspace `{}` does not exist or is not a directory",
            ws.canonical_path
        );
    }

    let effective_cwd = if let Some(wt_name) = params.worktree.clone() {
        let DaemonResponse::WorktreeReady { worktree_path, .. } = client
            .request(DaemonRequest::WorktreeCreate {
                repo_path: ws.canonical_path.clone(),
                spec: WorktreeSpec {
                    name: Some(wt_name),
                    branch: params.branch.clone(),
                    create_branch: true,
                },
            })
            .await?
        else {
            anyhow::bail!("unexpected WorktreeReady response");
        };
        worktree_path
    } else {
        ws.canonical_path.clone()
    };

    let DaemonResponse::SessionCreated(session) = client
        .request(DaemonRequest::SessionCreate {
            agent_id: agent.id.clone(),
            command: agent.command.clone(),
            args: agent.args.clone(),
            cwd: effective_cwd.clone(),
            additional_directories: params.additional_dirs.clone(),
            permission_mode: params.permission_mode,
            extra_env: Vec::new(),
            protocol_preference: params.protocol_preference,
            requested_session_id: None,
            auth_mode: params.auth_mode,
            native_codex: params.native_codex,
        })
        .await?
    else {
        anyhow::bail!("unexpected SessionCreated response");
    };
    let sid = session.ra_session_id;

    let _ = client
        .request(DaemonRequest::SessionAttach {
            session_id: sid,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await?;

    if params.attach_files.is_empty() {
        let _ = client
            .request(DaemonRequest::SessionSendPrompt {
                session_id: sid,
                text: prompt_text,
            })
            .await?;
    } else {
        let mut attachments = Vec::with_capacity(params.attach_files.len());
        for path in &params.attach_files {
            let (att_ref, _, _) = client.stage_attachment(sid, path).await?;
            attachments.push(att_ref);
        }
        let _ = client
            .request(DaemonRequest::SessionSendPromptWithAttachments {
                session_id: sid,
                text: prompt_text,
                attachments,
            })
            .await?;
    }

    let deadline = params
        .timeout_secs
        .map(|secs| Instant::now() + Duration::from_secs(secs));

    let mut stop_reason: Option<String> = None;
    let mut timed_out = false;
    let mut auth_error: Option<String> = None;
    let mut exited_error: Option<String> = None;

    loop {
        let next = if let Some(dl) = deadline {
            let rem = dl.saturating_duration_since(Instant::now());
            if rem.is_zero() {
                timed_out = true;
                break;
            }
            match tokio::time::timeout(rem, client.next_event()).await {
                Ok(ev) => ev,
                Err(_) => {
                    timed_out = true;
                    break;
                }
            }
        } else {
            client.next_event().await
        };

        let Some(seq_ev) = next else {
            exited_error = Some("daemon event stream closed unexpectedly".into());
            break;
        };
        if seq_ev.session_id != sid {
            continue;
        }
        render_event(&seq_ev, params.json_mode);
        match seq_ev.event {
            NormalizedSessionEvent::TurnCompleted { stop_reason: sr } => {
                stop_reason = Some(sr);
                break;
            }
            NormalizedSessionEvent::PermissionRequested { approval_id, .. } => {
                // Headless mode never blocks on interactive TTY prompts; deny safely if `ask` triggers.
                let _ = client
                    .request(DaemonRequest::SessionRespondPermission {
                        session_id: sid,
                        approval_id,
                        decision: PermissionDecision::Cancelled,
                    })
                    .await;
            }
            NormalizedSessionEvent::AuthRequired { message } => {
                auth_error = Some(message);
                break;
            }
            NormalizedSessionEvent::AgentExited {
                exit_code,
                stderr_tail,
            } => {
                exited_error = Some(format!(
                    "remote agent exited ({exit_code:?}): {stderr_tail}"
                ));
                break;
            }
            _ => {}
        }
    }

    if timed_out {
        let _ = client
            .request(DaemonRequest::SessionCancel { session_id: sid })
            .await;
        if !params.keep_session {
            let _ = client
                .request(DaemonRequest::SessionStop { session_id: sid })
                .await;
        }
        let summary = ExecSummary {
            kind: "exec_summary",
            host: params.host_alias,
            agent: agent.id,
            workspace: effective_cwd,
            session_id: sid.to_string(),
            stop_reason: None,
            verify_command: params.verify,
            verify_exit_code: None,
            verify_output: None,
            undone_on_fail: false,
            exit_code: 124,
            duration_ms: started.elapsed().as_millis() as u64,
        };
        emit_exec_summary(&summary, params.json_mode);
        return Err(ExecExitError {
            code: 124,
            message: "exec timed out".into(),
            already_reported: params.json_mode,
        }
        .into());
    }

    if let Some(err_msg) = auth_error.or(exited_error) {
        if !params.keep_session {
            let _ = client
                .request(DaemonRequest::SessionStop { session_id: sid })
                .await;
        }
        let summary = ExecSummary {
            kind: "exec_summary",
            host: params.host_alias,
            agent: agent.id,
            workspace: effective_cwd,
            session_id: sid.to_string(),
            stop_reason,
            verify_command: params.verify,
            verify_exit_code: None,
            verify_output: None,
            undone_on_fail: false,
            exit_code: 1,
            duration_ms: started.elapsed().as_millis() as u64,
        };
        emit_exec_summary(&summary, params.json_mode);
        return Err(ExecExitError {
            code: 1,
            message: err_msg,
            already_reported: params.json_mode,
        }
        .into());
    }

    // Optional remote `--verify "<cmd>"` executed directly inside `effective_cwd` via Mux v3 RemotePty.
    let mut verify_exit_code: Option<i32> = None;
    let mut verify_output: Option<String> = None;
    let mut undone_on_fail = false;
    let mut exit_code: u8 = 0;

    if let Some(ref verify_cmd) = params.verify {
        let rem_ms = deadline.map(|dl| {
            dl.saturating_duration_since(Instant::now())
                .as_millis()
                .max(1) as u64
        });
        let DaemonResponse::RemotePtySpawned { pty_id } = client
            .request(DaemonRequest::RemotePtySpawn {
                cwd: effective_cwd.clone(),
                command: "sh".into(),
                args: vec!["-lc".into(), verify_cmd.clone()],
                env: Vec::new(),
                cols: 120,
                rows: 40,
                workspace: Some(effective_cwd.clone()),
                additional_directories: Vec::new(),
            })
            .await?
        else {
            anyhow::bail!("unexpected RemotePtySpawn response");
        };

        let DaemonResponse::RemotePtyExit {
            exit_code: code, ..
        } = client
            .request(DaemonRequest::RemotePtyWait {
                pty_id,
                timeout_ms: rem_ms,
            })
            .await?
        else {
            anyhow::bail!("unexpected RemotePtyWait response");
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

        verify_exit_code = code;
        verify_output = Some(output.clone());
        if !params.json_mode {
            println!("\n[verify] `$ {verify_cmd}` -> exit {:?}", code);
            if !output.trim().is_empty() {
                print!("{output}");
                if !output.ends_with('\n') {
                    println!();
                }
            }
        }

        if code != Some(0) {
            exit_code = 2;
            if params.auto_undo_on_fail
                && let Ok(DaemonResponse::CheckpointRestored(restored)) = client
                    .request(DaemonRequest::CheckpointUndo { session_id: sid })
                    .await
            {
                undone_on_fail = true;
                if !params.json_mode {
                    eprintln!("[verify] --auto-undo-on-fail: {}", restored.summary);
                }
            }
        }
    }

    if !params.keep_session {
        let _ = client
            .request(DaemonRequest::SessionStop { session_id: sid })
            .await;
    }

    let summary = ExecSummary {
        kind: "exec_summary",
        host: params.host_alias,
        agent: agent.id,
        workspace: effective_cwd,
        session_id: sid.to_string(),
        stop_reason,
        verify_command: params.verify,
        verify_exit_code,
        verify_output,
        undone_on_fail,
        exit_code,
        duration_ms: started.elapsed().as_millis() as u64,
    };
    emit_exec_summary(&summary, params.json_mode);

    if exit_code != 0 {
        return Err(ExecExitError {
            code: exit_code,
            message: format!("verification command failed (exit {:?})", verify_exit_code),
            already_reported: params.json_mode,
        }
        .into());
    }
    Ok(())
}

fn emit_exec_summary(summary: &ExecSummary, json_mode: bool) {
    if json_mode {
        if let Ok(line) = serde_json::to_string(summary) {
            println!("{line}");
        }
    } else if summary.exit_code == 0 {
        println!(
            "\n[exec] completed on `{}` in {} ms",
            summary.host, summary.duration_ms
        );
    }
}

fn resolve_exec_prompt(prompt_arg: Option<&str>) -> anyhow::Result<String> {
    match prompt_arg {
        Some("-") | None => {
            let mut buf = String::new();
            std::io::stdin()
                .read_to_string(&mut buf)
                .context("failed reading prompt from stdin")?;
            let trimmed = buf.trim().to_string();
            if trimmed.is_empty() {
                anyhow::bail!("no prompt provided; pass --prompt <text> or pipe prompt on stdin");
            }
            Ok(trimmed)
        }
        Some(text) => {
            let trimmed = text.trim();
            if trimmed.is_empty() {
                anyhow::bail!("prompt must not be empty");
            }
            Ok(trimmed.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exec_summary_serializes_expected_ci_json_contract() {
        let s = ExecSummary {
            kind: "exec_summary",
            host: "gpu-box".into(),
            agent: "codex".into(),
            workspace: "/srv/app".into(),
            session_id: "01933d12-3456-7000-8000-000000000001".into(),
            stop_reason: Some("EndTurn".into()),
            verify_command: Some("cargo test".into()),
            verify_exit_code: Some(2),
            verify_output: Some("1 failed".into()),
            undone_on_fail: true,
            exit_code: 2,
            duration_ms: 420,
        };
        let v: serde_json::Value = serde_json::to_value(&s).unwrap();
        assert_eq!(v["type"], "exec_summary");
        assert_eq!(v["verify_exit_code"], 2);
        assert_eq!(v["undone_on_fail"], true);
        assert_eq!(v["exit_code"], 2);
    }

    #[test]
    fn resolves_non_empty_inline_prompt() {
        assert_eq!(
            resolve_exec_prompt(Some("  fix tests ")).unwrap(),
            "fix tests"
        );
        assert!(resolve_exec_prompt(Some("   ")).is_err());
    }
}
