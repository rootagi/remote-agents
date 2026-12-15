use crate::broker::{LocalHttpBroker, default_broker_target_for_agent};
use crate::cli::{
    AgentArgs, AgentSubcommand, AuthAction, Cli, Commands, DaemonAction, HostAction, SessionAction,
    SessionsAction, StartArgs, WorktreeAction,
};
use crate::client::DaemonClient;
use crate::doctor::run_doctor;
use crate::secrets::{OsKeyringVault, SecretVault, run_secret_command};
use crate::ui::{prompt_permission_decision, render_event};
use anyhow::Context;
use ra_config::{
    AppConfig, AppPaths, HostConfig, LocalContext, ResolvedRunTarget, SecretVaultError,
    builtin_agents, resolve_agent, resolve_run_target,
};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRole, AuthMode, BrokerProviderRequest,
    DaemonRequest, DaemonResponse, NormalizedSessionEvent, PermissionMode, SessionStatus,
    SshBackendKind, WorktreeSpec,
};
use ra_ssh::{
    DaemonBootstrapper, OpenSshTransport, SshBridgeProcess, SshEndpoint, discover_hosts,
    resolve_ssh_target, shell_join_posix,
};
use std::io::{IsTerminal, Write};
use std::path::PathBuf;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::sync::mpsc;
use uuid::Uuid;

pub async fn execute(cli: Cli) -> anyhow::Result<()> {
    let paths = AppPaths::resolve(cli.config.as_deref());
    let mut cfg = AppConfig::load(&paths.config_file)?;
    let mut ctx = LocalContext::load(&paths)?;
    let use_tui = (cli.tui
        || (cfg.defaults.tui && std::io::stdin().is_terminal() && std::io::stdout().is_terminal()))
        && !cli.no_tui
        && !cli.json;
    let ssh_backend = cli
        .ssh_backend
        .map(SshBackendKind::from)
        .unwrap_or(cfg.ssh.backend);

    match cli.command {
        Commands::Install { host } => {
            cfg.save(&paths.config_file)?;
            if !cli.json {
                println!("Initialized config at {}", paths.config_file.display());
            }
            if let Some(h) = host {
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &h, cli.batch, ssh_backend).await?;
                let status = client.request(DaemonRequest::Status).await?;
                print_response(&status, cli.json)?;
            }
        }
        Commands::Doctor { host } => {
            let target = host.or_else(|| ctx.host.clone());
            run_doctor(&cfg, &paths, target.as_deref(), cli.batch, cli.json).await?;
        }
        Commands::Agents { host } => {
            let agents = builtin_agents();
            let remote_client = if let Some(h) = host.as_deref() {
                Some(connect_host_daemon(&cfg, h, cli.batch, ssh_backend).await?)
            } else {
                None
            };

            if cli.json {
                if let Some((client, _bridge)) = &remote_client {
                    let mut statuses = Vec::new();
                    for a in agents {
                        let resolved = resolve_agent(&a.id, &cfg.agents).unwrap_or(a);
                        let resp = client
                            .request(DaemonRequest::AgentPreflight {
                                agent_id: resolved.id,
                                command: resolved.command,
                                args: resolved.args,
                                env_allowlist: resolved.env_allowlist,
                                protocol_preference: cfg.defaults.protocol_preference,
                            })
                            .await?;
                        statuses.push(resp);
                    }
                    println!("{}", serde_json::to_string_pretty(&statuses)?);
                } else {
                    println!("{}", serde_json::to_string_pretty(&agents)?);
                }
            } else {
                for a in agents {
                    let resolved = resolve_agent(&a.id, &cfg.agents).unwrap_or(a);
                    let remote_state = if let Some((client, _bridge)) = &remote_client {
                        match client
                            .request(DaemonRequest::AgentPreflight {
                                agent_id: resolved.id.clone(),
                                command: resolved.command.clone(),
                                args: resolved.args.clone(),
                                env_allowlist: resolved.env_allowlist.clone(),
                                protocol_preference: cfg.defaults.protocol_preference,
                            })
                            .await?
                        {
                            DaemonResponse::AgentPreflight(pf) => {
                                if pf.command_found {
                                    format!(
                                        "  [remote: {}]",
                                        pf.resolved_command.as_deref().unwrap_or("ok")
                                    )
                                } else {
                                    "  [remote: missing]".into()
                                }
                            }
                            _ => String::new(),
                        }
                    } else {
                        String::new()
                    };
                    println!(
                        "{:<12}  {:<17}  {} {}{remote_state}",
                        resolved.id,
                        resolved.integration.to_string(),
                        resolved.command,
                        resolved.args.join(" ")
                    );
                }
            }
        }
        Commands::Agent(AgentArgs { name, list, action }) => {
            if let Some(AgentSubcommand::Install {
                name,
                host,
                npm,
                url,
                sha256,
            }) = action
            {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let resolved = resolve_agent(&name, &cfg.agents)
                    .ok_or_else(|| ra_config::ConfigError::UnknownAgent(name.clone()))?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::AgentInstall {
                        agent_id: resolved.id,
                        command: resolved.command,
                        npm_package: npm.or(resolved.npm_package),
                        binary_url: url,
                        sha256,
                    })
                    .await?;
                print_response(&resp, cli.json)?;
                return Ok(());
            }

            if list || name.is_none() {
                let agents = builtin_agents();
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(&agents)?);
                } else {
                    for a in agents {
                        println!("{:<12}  {}", a.id, a.display_name);
                    }
                }
                return Ok(());
            }

            let agent_name = name.expect("checked is_some");
            let resolved = resolve_agent(&agent_name, &cfg.agents)
                .ok_or_else(|| ra_config::ConfigError::UnknownAgent(agent_name.clone()))?;
            ctx.agent = Some(resolved.id.clone());
            ctx.save(&paths)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&ctx)?);
            } else {
                println!(
                    "Selected agent: {} ({})",
                    resolved.id, resolved.display_name
                );
            }
        }
        Commands::Hosts => {
            let hosts = discover_hosts(&cfg);
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&hosts)?);
            } else if hosts.is_empty() {
                println!("No hosts found in ~/.ssh/config or config.toml.");
            } else {
                for h in hosts {
                    println!(
                        "{:<18}  dest={:<26}  source={:?}",
                        h.alias, h.destination, h.source
                    );
                }
            }
        }
        Commands::Host { action } => match action {
            HostAction::Add {
                alias,
                destination,
                port,
                identity,
                workspace,
            } => {
                cfg.hosts.insert(
                    alias.clone(),
                    HostConfig {
                        destination,
                        port,
                        identity_file: identity,
                        default_workspace: workspace,
                    },
                );
                cfg.save(&paths.config_file)?;
                println!("Saved host `{alias}` to {}", paths.config_file.display());
            }
            HostAction::Remove { alias } => {
                cfg.hosts.remove(&alias);
                cfg.save(&paths.config_file)?;
                println!("Removed host `{alias}`");
            }
        },
        Commands::Connect { host } => {
            let (client, _bridge) =
                connect_host_daemon(&cfg, &host, cli.batch, ssh_backend).await?;
            let resp = client.request(DaemonRequest::Status).await?;
            ctx.host = Some(host.clone());
            ctx.save(&paths)?;
            if cli.json {
                println!("{}", serde_json::to_string_pretty(&resp)?);
            } else if let DaemonResponse::Status(info) = resp {
                println!(
                    "Connected to `{host}` (remote-agentsd {}, host_id={}, active_sessions={})",
                    info.daemon_version, info.host_id, info.active_sessions
                );
            }
        }
        Commands::Workspace { path, host } => {
            let target_host =
                host.or_else(|| ctx.host.clone())
                    .ok_or(ra_config::ConfigError::MissingAxis {
                        axis: "SSH host",
                        cmd: "connect <host>",
                    })?;
            let (client, _bridge) =
                connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
            let resp = client
                .request(DaemonRequest::WorkspaceInspect { path: path.clone() })
                .await?;
            if let DaemonResponse::Workspace(ws) = &resp {
                if !ws.exists || !ws.is_dir {
                    anyhow::bail!(
                        "remote workspace `{}` does not exist or is not a directory",
                        ws.canonical_path
                    );
                }
                ctx.workspace = Some(ws.canonical_path.clone());
                ctx.save(&paths)?;
                if cli.json {
                    println!("{}", serde_json::to_string_pretty(ws)?);
                } else {
                    let branch = ws.git_branch.as_deref().unwrap_or("no-git");
                    println!("Selected workspace: {} ({branch})", ws.canonical_path);
                }
            }
        }
        Commands::Start(args) => {
            Box::pin(run_start_flow(
                &mut cfg,
                &mut ctx,
                &paths,
                cli.config.clone(),
                args,
                cli.batch,
                cli.json,
                use_tui,
                cli.inline,
                ssh_backend,
            ))
            .await?;
        }
        Commands::Run(args) => {
            let start = StartArgs {
                agent: Some(args.agent),
                host: Some(args.host),
                workspace: args.workspace,
                additional_dirs: args.additional_dirs,
                permission: args.permission,
                protocol: args.protocol,
                auth_mode: args.auth_mode,
                worktree: args.worktree,
                branch: args.branch,
                attach_files: args.attach_files,
                native_codex: args.native_codex,
                yes: args.yes,
                teleport: args.teleport,
                no_save_history: args.no_save_history,
                save_history_dir: args.save_history_dir,
                prompt: args.prompt,
            };
            Box::pin(run_start_flow(
                &mut cfg,
                &mut ctx,
                &paths,
                cli.config.clone(),
                start,
                cli.batch,
                cli.json,
                use_tui,
                cli.inline,
                ssh_backend,
            ))
            .await?;
        }
        Commands::Status { host } => {
            let target_host = host.or_else(|| ctx.host.clone());
            if let Some(h) = target_host {
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &h, cli.batch, ssh_backend).await?;
                let st = client.request(DaemonRequest::Status).await?;
                print_response(&st, cli.json)?;
            } else {
                println!("{}", serde_json::to_string_pretty(&ctx)?);
            }
        }
        Commands::Sessions {
            host,
            all,
            local,
            action,
        } => {
            if let Some(SessionsAction::Prune {
                host: prune_host,
                local: prune_local,
                older_than_days,
                keep,
                max_events,
                skip_snapshots,
            }) = action
            {
                if local || prune_local {
                    handle_local_sessions_prune(&cfg, &paths, older_than_days, keep, cli.json)?;
                } else {
                    let target_host = prune_host
                        .or(host)
                        .or_else(|| ctx.host.clone())
                        .context("no active host; pass --host")?;
                    let (client, _bridge) =
                        connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                    let resp = client
                        .request(DaemonRequest::SessionPrune {
                            max_age_days: older_than_days,
                            keep_latest: keep,
                            max_events_per_session: max_events,
                            include_snapshots: !skip_snapshots,
                        })
                        .await?;
                    if cli.json {
                        print_response(&resp, true)?;
                    } else if let DaemonResponse::PruneReport(r) = resp {
                        println!(
                            "Pruned `{target_host}`: {} sessions, {} events, {} snapshots ({} bytes reclaimed)",
                            r.sessions_deleted,
                            r.events_deleted,
                            r.snapshots_deleted,
                            r.reclaimed_bytes
                        );
                    }
                }
            } else if local {
                handle_local_sessions_list(&cfg, &paths, host.as_deref(), cli.json)?;
            } else {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::SessionList {
                        include_closed: all,
                    })
                    .await?;
                if cli.json {
                    print_response(&resp, true)?;
                } else if let DaemonResponse::SessionList(list) = resp {
                    if list.is_empty() {
                        println!("No sessions on `{target_host}`.");
                    } else {
                        for s in list {
                            let sid =
                                Uuid::parse_str(&s.ra_session_id.to_string()).unwrap_or_default();
                            println!(
                                "{}  {:<12}  {:<15}  {}",
                                sid,
                                s.agent_id,
                                format!("{:?}", s.status),
                                s.workspace_cwd
                            );
                        }
                    }
                }
            }
        }
        Commands::Attach {
            session_id,
            host,
            prompt,
            takeover,
            readonly,
            auth_mode,
            attach_files,
        }
        | Commands::Resume {
            session_id,
            host,
            prompt,
            takeover,
            readonly,
            auth_mode,
            attach_files,
        } => {
            let target_host = host
                .or_else(|| ctx.host.clone())
                .context("no active host; pass --host")?;
            let sid = Uuid::parse_str(&session_id).context("invalid session UUID")?;
            let (client, bridge) =
                connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
            let client = Arc::new(client);

            let effective_auth = auth_mode
                .map(AuthMode::from)
                .unwrap_or(cfg.defaults.auth_mode);
            let attach_mode = if takeover {
                AttachMode::Takeover
            } else if readonly {
                AttachMode::ReadOnly
            } else {
                AttachMode::Controller
            };

            let resp = client
                .request(DaemonRequest::SessionAttach {
                    session_id: sid,
                    after_seq: 0,
                    mode: attach_mode,
                })
                .await?;

            let mut session_agent = cfg.defaults.agent.clone();
            let mut session_ws = String::new();
            if let DaemonResponse::SessionAttached { session, .. } = &resp {
                session_agent = session.agent_id.clone();
                session_ws = session.workspace_cwd.clone();
                if session.status == SessionStatus::Interrupted
                    && let Some(resolved_agent) = resolve_agent(&session.agent_id, &cfg.agents)
                {
                    if !cli.json && !use_tui {
                        println!("[daemon] resuming interrupted session {sid} via ACP...");
                    }
                    let _ = client
                        .request(DaemonRequest::SessionResume {
                            session_id: sid,
                            command: resolved_agent.command,
                            args: resolved_agent.args,
                            additional_directories: Vec::new(),
                            permission_mode: session.permission_mode,
                            extra_env: Vec::new(),
                            protocol_preference: cfg.defaults.protocol_preference,
                            auth_mode: effective_auth,
                            native_codex: false,
                        })
                        .await;
                }
            }

            if effective_auth == AuthMode::LocalBroker {
                let vault = Arc::new(OsKeyringVault::new());
                let _broker_task =
                    start_broker_for_session(&client, vault, sid, &session_agent).await?;
            }

            let opts = AttachSessionOptions {
                host_alias: target_host,
                session_id: sid,
                agent_id: session_agent,
                workspace: session_ws,
                worktree_name: None,
                auth_mode: effective_auth,
                attach_mode,
                one_shot_prompt: prompt,
                attach_files,
                batch: cli.batch,
                json_mode: cli.json,
                use_tui,
                inline_mode: cli.inline,
                ssh_backend,
            };
            Box::pin(attach_and_interact(&cfg, client, bridge, opts)).await?;
        }
        Commands::Session { action } => match action {
            SessionAction::Stop { session_id, host } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let sid = Uuid::parse_str(&session_id).context("invalid session UUID")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                client
                    .request(DaemonRequest::SessionStop { session_id: sid })
                    .await?;
                println!("Stopped session {sid}");
            }
            SessionAction::Takeover { session_id, host } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let sid = Uuid::parse_str(&session_id).context("invalid session UUID")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                client
                    .request(DaemonRequest::SessionTakeover { session_id: sid })
                    .await?;
                if cli.json {
                    println!(
                        "{}",
                        serde_json::json!({"session_id": sid, "takeover": true})
                    );
                } else {
                    println!("Claimed controller lease for session {sid}");
                }
            }
            SessionAction::Checkpoints { session_id, host } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let sid = Uuid::parse_str(&session_id).context("invalid session UUID")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::CheckpointList { session_id: sid })
                    .await?;
                if cli.json {
                    print_response(&resp, true)?;
                } else if let DaemonResponse::CheckpointList(cps) = resp {
                    if cps.is_empty() {
                        println!("No checkpoints captured for session {sid}.");
                    } else {
                        for cp in cps {
                            let short = &cp.commit_sha[..cp.commit_sha.len().min(7)];
                            println!(
                                "Turn {:<3}  [{}]  +{} -{} ({} files)  {}",
                                cp.turn_number,
                                short,
                                cp.added,
                                cp.removed,
                                cp.files_changed,
                                cp.prompt_preview
                            );
                        }
                    }
                }
            }
            SessionAction::Undo { session_id, host } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let sid = Uuid::parse_str(&session_id).context("invalid session UUID")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::CheckpointUndo { session_id: sid })
                    .await?;
                if cli.json {
                    print_response(&resp, true)?;
                } else if let DaemonResponse::CheckpointRestored(res) = resp {
                    println!("{}", res.summary);
                }
            }
            SessionAction::Rewind {
                session_id,
                turn,
                host,
            } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let sid = Uuid::parse_str(&session_id).context("invalid session UUID")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::CheckpointRewind {
                        session_id: sid,
                        turn_number: turn,
                    })
                    .await?;
                if cli.json {
                    print_response(&resp, true)?;
                } else if let DaemonResponse::CheckpointRestored(res) = resp {
                    println!("{}", res.summary);
                }
            }
            SessionAction::Fork {
                session_id,
                turn,
                name,
                branch,
                host,
            } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let sid = Uuid::parse_str(&session_id).context("invalid session UUID")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::CheckpointFork {
                        session_id: sid,
                        turn_number: turn,
                        name,
                        branch,
                    })
                    .await?;
                if cli.json {
                    print_response(&resp, true)?;
                } else if let DaemonResponse::CheckpointForked(f) = resp {
                    println!(
                        "Forked Turn {} -> {} (branch: {})",
                        f.turn_number, f.worktree_path, f.branch
                    );
                }
            }
            SessionAction::Export { session_id, output } => {
                handle_local_session_export(&cfg, &paths, &session_id, output, cli.json)?;
            }
            SessionAction::Prune {
                host,
                local,
                older_than_days,
                keep,
                max_events,
                skip_snapshots,
            } => {
                if local {
                    handle_local_sessions_prune(&cfg, &paths, older_than_days, keep, cli.json)?;
                } else {
                    let target_host = host
                        .or_else(|| ctx.host.clone())
                        .context("no active host; pass --host")?;
                    let (client, _bridge) =
                        connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                    let resp = client
                        .request(DaemonRequest::SessionPrune {
                            max_age_days: older_than_days,
                            keep_latest: keep,
                            max_events_per_session: max_events,
                            include_snapshots: !skip_snapshots,
                        })
                        .await?;
                    if cli.json {
                        print_response(&resp, true)?;
                    } else if let DaemonResponse::PruneReport(r) = resp {
                        println!(
                            "Pruned `{target_host}`: {} sessions, {} events, {} snapshots ({} bytes reclaimed)",
                            r.sessions_deleted,
                            r.events_deleted,
                            r.snapshots_deleted,
                            r.reclaimed_bytes
                        );
                    }
                }
            }
        },
        Commands::Disconnect => {
            ctx.host = None;
            ctx.workspace = None;
            ctx.save(&paths)?;
            println!("Cleared local host/workspace context (remote sessions remain running).");
        }
        Commands::Auth { action } => match action {
            AuthAction::Status { agent, host } => {
                let (target_host, resolved_agent) = resolve_auth_target(&cfg, &ctx, agent, host)?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::AuthStatus {
                        agent_id: resolved_agent.id,
                        command: resolved_agent.command,
                        args: resolved_agent.args,
                        env_allowlist: resolved_agent.env_allowlist,
                    })
                    .await?;
                print_response(&resp, cli.json)?;
            }
            AuthAction::Login {
                agent,
                host,
                agent_pos,
                host_pos,
            } => {
                let (target_host, resolved_agent) =
                    resolve_auth_target(&cfg, &ctx, agent.or(agent_pos), host.or(host_pos))?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                run_remote_auth_login(
                    &cfg,
                    &client,
                    &target_host,
                    &resolved_agent,
                    cli.batch,
                    cli.json,
                )
                .await?;
            }
            AuthAction::Logout { agent, host } => {
                let (target_host, resolved_agent) = resolve_auth_target(&cfg, &ctx, agent, host)?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::AuthLogout {
                        agent_id: resolved_agent.id,
                    })
                    .await?;
                print_response(&resp, cli.json)?;
            }
        },
        Commands::Secret { action } => {
            let vault = OsKeyringVault::new();
            run_secret_command(&vault, action, cli.json)?;
        }
        Commands::Worktree { action } => match action {
            WorktreeAction::Create {
                repo_path,
                name,
                branch,
                create_branch,
                host,
            } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::WorktreeCreate {
                        repo_path,
                        spec: WorktreeSpec {
                            name,
                            branch,
                            create_branch,
                        },
                    })
                    .await?;
                print_response(&resp, cli.json)?;
            }
            WorktreeAction::List { repo_path, host } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::WorktreeList { repo_path })
                    .await?;
                print_response(&resp, cli.json)?;
            }
            WorktreeAction::Remove {
                worktree_path,
                force,
                host,
            } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client
                    .request(DaemonRequest::WorktreeRemove {
                        worktree_path,
                        force,
                    })
                    .await?;
                print_response(&resp, cli.json)?;
            }
        },
        Commands::Forward {
            remote_port,
            local_port,
            host,
            session,
        } => {
            let target_host = host
                .or_else(|| ctx.host.clone())
                .context("no active host; pass --host")?;
            let sid = session
                .as_deref()
                .map(Uuid::parse_str)
                .transpose()
                .context("invalid --session UUID")?;
            let (client, _bridge) =
                connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
            let client = Arc::new(client);
            let tunnel = client.open_tcp_tunnel(sid, remote_port, local_port).await?;
            if cli.json {
                println!(
                    "{}",
                    serde_json::json!({
                        "host": target_host,
                        "local_url": format!("http://127.0.0.1:{}", tunnel.local_port),
                        "local_port": tunnel.local_port,
                        "remote_port": tunnel.remote_port,
                    })
                );
            } else {
                println!(
                    "Forwarding http://127.0.0.1:{} -> {target_host}:127.0.0.1:{} over Mux v3 (Ctrl+C to stop)",
                    tunnel.local_port, tunnel.remote_port
                );
            }
            tokio::signal::ctrl_c().await?;
            drop(tunnel);
        }
        Commands::Daemon { action } => match action {
            DaemonAction::Status { host } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let resp = client.request(DaemonRequest::Status).await?;
                print_response(&resp, cli.json)?;
            }
            DaemonAction::Restart { host, force } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let (client, bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                if let DaemonResponse::Status(st) = client.request(DaemonRequest::Status).await?
                    && st.active_sessions > 0
                    && !force
                {
                    anyhow::bail!(
                        "{} active session(s) running on `{target_host}`; pass --force to restart anyway",
                        st.active_sessions
                    );
                }
                let _ = client.request(DaemonRequest::Shutdown).await?;
                drop(client);
                drop(bridge);
                tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                let (new_client, _new_bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let status = new_client.request(DaemonRequest::Status).await?;
                if !cli.json {
                    println!("Restarted remote-agentsd on `{target_host}`.");
                }
                print_response(&status, cli.json)?;
            }
            DaemonAction::Stop { host } => {
                let target_host = host
                    .or_else(|| ctx.host.clone())
                    .context("no active host; pass --host")?;
                let (client, _bridge) =
                    connect_host_daemon(&cfg, &target_host, cli.batch, ssh_backend).await?;
                let _ = client.request(DaemonRequest::Shutdown).await?;
                println!("Stopped remote-agentsd on `{target_host}`.");
            }
        },
        Commands::Acp {
            host,
            agent,
            workspace,
            permission,
            protocol,
            auth_mode,
            native_codex,
        } => {
            let target_host = host
                .or_else(|| ctx.host.clone())
                .context("no active host; pass --host")?;
            let target_agent = agent
                .or_else(|| ctx.agent.clone())
                .unwrap_or_else(|| cfg.defaults.agent.clone());
            Box::pin(crate::acp_bridge::run_acp_stdio_bridge(
                &cfg,
                crate::acp_bridge::AcpBridgeParams {
                    host_alias: target_host,
                    agent_name: target_agent,
                    workspace,
                    permission_mode: permission
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.permission_mode),
                    protocol_preference: protocol
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.protocol_preference),
                    auth_mode: auth_mode.map(Into::into).unwrap_or(cfg.defaults.auth_mode),
                    native_codex,
                    batch: cli.batch,
                    ssh_backend,
                },
            ))
            .await?;
        }
        Commands::Exec(args) => {
            Box::pin(crate::exec::run_headless_exec(
                &cfg,
                crate::exec::ExecRunParams {
                    agent_name: args.agent,
                    host_alias: args.host,
                    workspace: args.workspace,
                    prompt: args.prompt,
                    verify: args.verify,
                    timeout_secs: args.timeout,
                    worktree: args.worktree,
                    branch: args.branch,
                    additional_dirs: args.additional_dirs,
                    permission_mode: args
                        .permission
                        .map(Into::into)
                        .unwrap_or(PermissionMode::AcceptEdits),
                    protocol_preference: args
                        .protocol
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.protocol_preference),
                    auth_mode: args
                        .auth_mode
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.auth_mode),
                    attach_files: args.attach_files,
                    native_codex: args.native_codex,
                    auto_undo_on_fail: args.auto_undo_on_fail,
                    keep_session: args.keep_session,
                    json_mode: cli.json,
                    batch: cli.batch,
                    ssh_backend,
                },
            ))
            .await?;
        }
        Commands::Mesh(args) => {
            let agent = resolve_agent(&args.agent, &cfg.agents)
                .ok_or_else(|| anyhow::anyhow!("unknown agent `{}`", args.agent))?;
            let mounts: Vec<crate::mesh::MeshMountSpec> = args
                .mounts
                .iter()
                .map(|m| crate::mesh::MeshMountSpec::parse(m))
                .collect::<anyhow::Result<Vec<_>>>()?;
            Box::pin(crate::mesh::run_mesh_session(
                &cfg,
                crate::mesh::MeshRunParams {
                    agent,
                    mounts,
                    permission_mode: args
                        .permission
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.permission_mode),
                    protocol_preference: args
                        .protocol
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.protocol_preference),
                    one_shot_prompt: args.prompt,
                    batch: cli.batch,
                    json_mode: cli.json,
                    use_tui,
                    inline_mode: cli.inline,
                    ssh_backend,
                    config_path: cli.config.clone(),
                    save_history: cfg.defaults.teleport_save_history && !args.no_save_history,
                    history_dir: crate::teleport_history::resolve_teleport_history_dir(
                        &cfg,
                        &paths,
                        args.save_history_dir.as_deref(),
                    ),
                },
            ))
            .await?;
        }
        Commands::Race(args) => {
            Box::pin(crate::race::run_worktree_race(
                &cfg,
                crate::race::RaceRunParams {
                    host_alias: args.host,
                    workspace: args.workspace,
                    agents: args.agents,
                    prompt: args.prompt,
                    verify: args.verify,
                    repair_turns: args.repair_turns,
                    timeout_secs: args.timeout,
                    permission_mode: args
                        .permission
                        .map(Into::into)
                        .unwrap_or(PermissionMode::AcceptEdits),
                    protocol_preference: args
                        .protocol
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.protocol_preference),
                    auth_mode: args
                        .auth_mode
                        .map(Into::into)
                        .unwrap_or(cfg.defaults.auth_mode),
                    pick: args.pick,
                    auto_apply_winner: args.auto_apply_winner,
                    keep_worktrees: args.keep_worktrees,
                    json_mode: cli.json,
                    use_tui,
                    inline_mode: cli.inline,
                    batch: cli.batch,
                    ssh_backend,
                },
            ))
            .await?;
        }
        Commands::Gateway(args) => {
            let target_host = args
                .host
                .or_else(|| ctx.host.clone())
                .context("no active host; pass --host")?;
            let session_id = match args.session {
                Some(ref s) => Some(Uuid::parse_str(s).context("invalid --session UUID")?),
                None => None,
            };
            Box::pin(crate::gateway::run_pocket_gateway(
                &cfg,
                crate::gateway::GatewayParams {
                    host_alias: target_host,
                    bind: args.bind,
                    token: args.token,
                    session_id,
                    ntfy_url: args.ntfy_url,
                    telegram_bot_token: args.telegram_bot_token,
                    telegram_chat_id: args.telegram_chat_id,
                    batch: cli.batch,
                    ssh_backend,
                },
            ))
            .await?;
        }
        Commands::InternalMcpBridge {
            ipc,
            host,
            workspace,
        } => {
            if let Some(endpoint) = ipc {
                Box::pin(crate::teleport::run_internal_mcp_ipc_proxy(&endpoint)).await?;
            } else {
                let host = host.context("`internal-mcp-bridge` requires `--ipc` or `--host`")?;
                let workspace =
                    workspace.context("`internal-mcp-bridge` requires `--ipc` or `--workspace`")?;
                Box::pin(crate::teleport::run_internal_mcp_bridge(
                    &cfg,
                    &host,
                    &workspace,
                    cli.batch,
                    ssh_backend,
                ))
                .await?;
            }
        }
        Commands::InternalMeshMcpBridge { mounts } => {
            let parsed: Vec<crate::mesh::MeshMountSpec> = mounts
                .iter()
                .map(|m| crate::mesh::MeshMountSpec::parse(m))
                .collect::<anyhow::Result<Vec<_>>>()?;
            Box::pin(crate::mesh::run_internal_mesh_mcp_bridge(
                &cfg,
                &parsed,
                cli.batch,
                ssh_backend,
            ))
            .await?;
        }
    }

    Ok(())
}

fn resolve_auth_target(
    cfg: &AppConfig,
    ctx: &LocalContext,
    agent: Option<String>,
    host: Option<String>,
) -> anyhow::Result<(String, ra_config::AgentCatalogEntry)> {
    let target_host = host
        .or_else(|| ctx.host.clone())
        .context("no active host; pass --host")?;
    let agent_name = agent
        .or_else(|| ctx.agent.clone())
        .unwrap_or_else(|| cfg.defaults.agent.clone());
    let resolved_agent = resolve_agent(&agent_name, &cfg.agents)
        .ok_or_else(|| ra_config::ConfigError::UnknownAgent(agent_name.clone()))?;
    Ok((target_host, resolved_agent))
}

#[allow(clippy::too_many_arguments)]
async fn run_start_flow(
    cfg: &mut AppConfig,
    ctx: &mut LocalContext,
    paths: &AppPaths,
    config_path: Option<PathBuf>,
    args: StartArgs,
    batch: bool,
    json_mode: bool,
    use_tui: bool,
    inline_mode: bool,
    ssh_backend: SshBackendKind,
) -> anyhow::Result<()> {
    let explicit_agent = args.agent.clone();
    let target: ResolvedRunTarget = resolve_run_target(
        cfg,
        ctx,
        args.agent.as_deref(),
        args.host.as_deref(),
        args.workspace.as_deref(),
        args.permission.map(PermissionMode::from),
    )?;
    let protocol_pref: AcpProtocolPreference = args
        .protocol
        .map(AcpProtocolPreference::from)
        .unwrap_or(cfg.defaults.protocol_preference);

    let use_teleport =
        args.teleport || cfg.defaults.execution_mode == ra_config::ExecutionMode::Teleport;
    if use_teleport {
        if args.native_codex {
            anyhow::bail!(
                "`--native-codex` is not supported with `--teleport`; omit `--native-codex` or use `--auth-mode=local-identity` to run native Codex directly on the remote host."
            );
        }
        if matches!(args.protocol, Some(crate::cli::ProtocolArg::V2)) {
            anyhow::bail!(
                "`--protocol v2` is not supported with `--teleport` because ACP v1 is required for client fs/terminal callbacks; omit `--protocol` or pass `--protocol v1`."
            );
        }
        return crate::teleport::run_teleport_session(
            cfg,
            crate::teleport::TeleportRunParams {
                agent: target.agent,
                host_alias: target.host_alias,
                workspace: target.workspace,
                additional_dirs: args.additional_dirs,
                permission_mode: target.permission_mode,
                protocol_preference: protocol_pref,
                worktree: args.worktree,
                branch: args.branch,
                one_shot_prompt: args.prompt,
                attach_files: args.attach_files,
                batch,
                json_mode,
                use_tui,
                inline_mode,
                ssh_backend,
                config_path,
                save_history: cfg.defaults.teleport_save_history && !args.no_save_history,
                history_dir: crate::teleport_history::resolve_teleport_history_dir(
                    cfg,
                    paths,
                    args.save_history_dir.as_deref(),
                ),
            },
        )
        .await;
    }

    let mut auth_mode: AuthMode = args
        .auth_mode
        .map(AuthMode::from)
        .unwrap_or(cfg.defaults.auth_mode);

    let (client, bridge) = connect_host_daemon(cfg, &target.host_alias, batch, ssh_backend).await?;
    let client = Arc::new(client);

    let DaemonResponse::Workspace(ws) = client
        .request(DaemonRequest::WorkspaceInspect {
            path: target.workspace.clone(),
        })
        .await?
    else {
        anyhow::bail!("unexpected workspace response");
    };
    if !ws.exists || !ws.is_dir {
        anyhow::bail!("workspace `{}` does not exist on host", ws.canonical_path);
    }

    let chosen_agent = if explicit_agent.is_none()
        && ctx.agent.is_none()
        && let Some(pref_name) = ws.preferred_agent.as_deref()
        && let Some(pref_entry) = resolve_agent(pref_name, &cfg.agents)
    {
        if !json_mode && !use_tui {
            println!(
                "[project] using workspace preferred_agent={}",
                pref_entry.id
            );
        }
        pref_entry
    } else {
        target.agent.clone()
    };

    let (effective_cwd, worktree_name) = if let Some(wt_name) = args.worktree.clone() {
        let DaemonResponse::WorktreeReady {
            worktree_path,
            branch,
            ..
        } = client
            .request(DaemonRequest::WorktreeCreate {
                repo_path: ws.canonical_path.clone(),
                spec: WorktreeSpec {
                    name: Some(wt_name.clone()),
                    branch: args.branch.clone(),
                    create_branch: true,
                },
            })
            .await?
        else {
            anyhow::bail!("unexpected WorktreeReady response");
        };
        if !json_mode && !use_tui {
            println!("[worktree] isolated worktree ready: {worktree_path} (branch: {branch})");
        }
        (worktree_path, Some(wt_name))
    } else {
        (ws.canonical_path.clone(), None)
    };

    let pre_session_id = Uuid::now_v7();
    let mut _broker_task = None;

    // 1. Optional preflight & 1-key remote install offer when interactive
    if !batch
        && !json_mode
        && (args.yes || std::io::stdin().is_terminal())
        && let Ok(DaemonResponse::AgentPreflight(pf)) = client
            .request(DaemonRequest::AgentPreflight {
                agent_id: chosen_agent.id.clone(),
                command: chosen_agent.command.clone(),
                args: chosen_agent.args.clone(),
                env_allowlist: chosen_agent.env_allowlist.clone(),
                protocol_preference: protocol_pref,
            })
            .await
        && !pf.command_found
    {
        if let Some(pkg) = chosen_agent.npm_package.as_deref() {
            let confirmed = if args.yes {
                true
            } else {
                eprint!(
                    "[agent] `{}` is not installed on `{}`. Install `{pkg}` remotely now (or re-run with `--teleport` for zero remote install)? [Y/n] ",
                    chosen_agent.id, target.host_alias
                );
                let _ = std::io::stderr().flush();
                let mut answer = String::new();
                std::io::stdin().read_line(&mut answer)?;
                let norm = answer.trim().to_ascii_lowercase();
                norm.is_empty() || norm == "y" || norm == "yes"
            };
            if confirmed {
                let _ = client
                    .request(DaemonRequest::AgentInstall {
                        agent_id: chosen_agent.id.clone(),
                        command: chosen_agent.command.clone(),
                        npm_package: Some(pkg.to_string()),
                        binary_url: None,
                        sha256: None,
                    })
                    .await?;
            }
        } else {
            eprintln!(
                "[agent] `{}` is not installed on `{}` (tip: re-run with `--teleport` to use your local agent binary).",
                chosen_agent.id, target.host_alias
            );
        }
    }

    // 2. Auth resolution: LocalBroker, explicit LocalIdentity, or seamless LocalIdentity offer
    if auth_mode == AuthMode::LocalBroker {
        let vault = Arc::new(OsKeyringVault::new());
        _broker_task =
            Some(start_broker_for_session(&client, vault, pre_session_id, &chosen_agent.id).await?);
    } else if auth_mode == AuthMode::LocalIdentity {
        project_local_identity_for_session(
            cfg,
            paths,
            &client,
            pre_session_id,
            &target.host_alias,
            &chosen_agent.id,
            batch,
            args.yes,
            json_mode,
        )
        .await?;
    } else if auth_mode == AuthMode::RemoteStorage
        && !chosen_agent.login_optional
        && !batch
        && !json_mode
        && (args.yes || std::io::stdin().is_terminal())
        && let Ok(DaemonResponse::AuthStatus(probe)) = client
            .request(DaemonRequest::AuthStatus {
                agent_id: chosen_agent.id.clone(),
                command: chosen_agent.command.clone(),
                args: chosen_agent.args.clone(),
                env_allowlist: chosen_agent.env_allowlist.clone(),
            })
            .await
        && !probe.authenticated
        && !probe.login_optional
        && let Some(bundle) = ra_config::discover_local_identity(&chosen_agent.id)
    {
        let already_trusted = cfg.trusted_identity_hosts.contains(&target.host_alias);
        let should_project = if already_trusted || args.yes {
            true
        } else {
            eprintln!(
                "[auth] Remote `{}` on `{}` is not logged in, but local credentials exist ({}).",
                chosen_agent.id, target.host_alias, bundle.source_summary
            );
            eprint!(
                "[auth] Share your local `{}` login with `{}` in RAM-only mode? (Use `--auth-mode=local-broker` or `--teleport` for untrusted hosts) [Y/n] ",
                chosen_agent.id, target.host_alias
            );
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            let norm = answer.trim().to_ascii_lowercase();
            norm.is_empty() || norm == "y" || norm == "yes"
        };
        if should_project {
            if !already_trusted {
                cfg.trusted_identity_hosts.insert(target.host_alias.clone());
                let _ = cfg.save(&paths.config_file);
            }
            let DaemonResponse::IdentityProjected {
                backed_by_tmpfs, ..
            } = client
                .request(DaemonRequest::IdentityProject {
                    session_id: pre_session_id,
                    agent_id: chosen_agent.id.clone(),
                    files: bundle.files,
                    env: bundle.env,
                    allow_disk_fallback: false,
                })
                .await?
            else {
                anyhow::bail!("unexpected IdentityProject response");
            };
            if !use_tui {
                println!(
                    "[auth] projected local `{}` login to `{}` (ram_tmpfs={backed_by_tmpfs})",
                    chosen_agent.id, target.host_alias
                );
            }
            auth_mode = AuthMode::LocalIdentity;
        }
    }

    if !json_mode && !use_tui {
        println!(
            "[target] agent={} host={} workspace={} auth={auth_mode}",
            chosen_agent.id, target.host_alias, effective_cwd
        );
    }

    ctx.agent = Some(chosen_agent.id.clone());
    ctx.host = Some(target.host_alias.clone());
    ctx.workspace = Some(effective_cwd.clone());
    let _ = ctx.save(paths);

    let create_req = |extra: Vec<String>| DaemonRequest::SessionCreate {
        agent_id: chosen_agent.id.clone(),
        command: chosen_agent.command.clone(),
        args: chosen_agent.args.clone(),
        cwd: effective_cwd.clone(),
        additional_directories: extra,
        permission_mode: target.permission_mode,
        extra_env: Vec::new(),
        protocol_preference: protocol_pref,
        requested_session_id: Some(pre_session_id),
        auth_mode,
        native_codex: args.native_codex,
    };

    let created = match client
        .request(create_req(args.additional_dirs.clone()))
        .await
    {
        Ok(resp) => resp,
        Err(err) if is_acp_auth_error(&err) => {
            if !batch
                && !json_mode
                && auth_mode == AuthMode::RemoteStorage
                && std::io::stdin().is_terminal()
                && prompt_and_run_remote_login(
                    cfg,
                    &client,
                    &target.host_alias,
                    &chosen_agent,
                    batch,
                    json_mode,
                    &err,
                )
                .await?
            {
                client.request(create_req(args.additional_dirs)).await?
            } else {
                return Err(enrich_auth_error(
                    err,
                    &chosen_agent.id,
                    &target.host_alias,
                    auth_mode,
                ));
            }
        }
        Err(err) => return Err(err),
    };

    let DaemonResponse::SessionCreated(summary) = created else {
        anyhow::bail!("unexpected SessionCreated response");
    };

    if !json_mode && !use_tui {
        println!(
            "[session] started {} on {}",
            chosen_agent.id, target.host_alias
        );
    }

    let opts = AttachSessionOptions {
        host_alias: target.host_alias,
        session_id: summary.ra_session_id,
        agent_id: chosen_agent.id,
        workspace: effective_cwd,
        worktree_name,
        auth_mode,
        attach_mode: AttachMode::Controller,
        one_shot_prompt: args.prompt,
        attach_files: args.attach_files,
        batch,
        json_mode,
        use_tui,
        inline_mode,
        ssh_backend,
    };
    attach_and_interact(cfg, client, bridge, opts).await
}

async fn start_broker_for_session(
    client: &Arc<DaemonClient>,
    vault: Arc<dyn SecretVault>,
    session_id: Uuid,
    agent_id: &str,
) -> anyhow::Result<tokio::task::JoinHandle<()>> {
    let target = default_broker_target_for_agent(agent_id);
    if !vault.has_secret(&target.provider_id)? {
        return Err(SecretVaultError::Keyring {
            provider: target.provider_id.clone(),
            message: format!(
                "missing API key in keyring; run `remote-agents secret set {}` first",
                target.provider_id
            ),
        }
        .into());
    }

    let ephemeral_token = format!("tok_{}", Uuid::new_v4().simple());
    let rx = client.install_broker_handler().await;
    let broker = Arc::new(LocalHttpBroker::new(vault, vec![target.clone()]));
    let mux_tx = client.mux_sender();
    let handle = tokio::spawn(async move {
        broker.run(rx, mux_tx).await;
    });

    client
        .request(DaemonRequest::BrokerRegister {
            session_id,
            providers: vec![BrokerProviderRequest {
                provider_id: target.provider_id,
                api_type: target.api_type,
                ephemeral_token,
                upstream_base_url: None,
            }],
        })
        .await?;

    Ok(handle)
}

pub(crate) async fn connect_host_daemon(
    cfg: &AppConfig,
    host_alias: &str,
    batch: bool,
    ssh_backend: SshBackendKind,
) -> anyhow::Result<(DaemonClient, SshBridgeProcess)> {
    let host_cfg = cfg.hosts.get(host_alias);
    let destination = host_cfg
        .map(|h| h.destination.as_str())
        .unwrap_or(host_alias);
    let port = host_cfg.and_then(|h| h.port);
    let identity = host_cfg.and_then(|h| h.identity_file.as_deref());

    let resolved = resolve_ssh_target(&cfg.ssh.binary, destination, port, identity).await?;
    let endpoint = SshEndpoint {
        destination: &resolved.destination,
        port: Some(resolved.port),
        identity_file: identity,
        batch_mode: batch,
    };

    let (outcome, bridge) = match ssh_backend {
        SshBackendKind::OpenSsh => {
            let transport = OpenSshTransport::new(cfg.ssh.clone());
            let boot = DaemonBootstrapper::new(&transport);
            boot.connect_bridge(endpoint, cfg.daemon.prefer_systemd_user)
                .await?
        }
        SshBackendKind::Russh => {
            #[cfg(feature = "russh-transport")]
            {
                let transport = ra_ssh::RusshTransport::new(cfg.ssh.clone());
                let boot = DaemonBootstrapper::new(&transport);
                boot.connect_bridge(endpoint, cfg.daemon.prefer_systemd_user)
                    .await?
            }
            #[cfg(not(feature = "russh-transport"))]
            {
                let _ = endpoint;
                anyhow::bail!(
                    "russh backend requested, but `remote-agents` was compiled without `--features russh-transport`"
                );
            }
        }
    };

    if let Some(active) = outcome.stale_running_sessions {
        eprintln!(
            "[daemon] Uploaded newer remote-agentsd to `{host_alias}`, but {active} active session(s) are still running on the older daemon. Run `remote-agents daemon restart --host {host_alias} --force` when ready."
        );
    } else if outcome.uploaded_daemon && outcome.restarted_daemon {
        tracing::info!(%host_alias, "upgraded and restarted remote-agentsd");
    }

    let client = DaemonClient::connect_stream(bridge.stdout, bridge.stdin).await?;
    let placeholder_bridge = SshBridgeProcess {
        child: bridge.child,
        stdin: Box::pin(tokio::io::sink()),
        stdout: Box::pin(tokio::io::empty()),
        _guard: bridge._guard,
    };
    Ok((client, placeholder_bridge))
}

struct AttachSessionOptions {
    host_alias: String,
    session_id: Uuid,
    agent_id: String,
    workspace: String,
    worktree_name: Option<String>,
    auth_mode: AuthMode,
    attach_mode: AttachMode,
    one_shot_prompt: Option<String>,
    attach_files: Vec<PathBuf>,
    batch: bool,
    json_mode: bool,
    use_tui: bool,
    inline_mode: bool,
    ssh_backend: SshBackendKind,
}

async fn attach_and_interact(
    cfg: &AppConfig,
    client: Arc<DaemonClient>,
    bridge: SshBridgeProcess,
    opts: AttachSessionOptions,
) -> anyhow::Result<()> {
    if opts.use_tui {
        return attach_and_interact_tui(cfg, client, bridge, opts).await;
    }

    let mut client = client;
    let mut _bridge = bridge;
    let mut last_seen_seq = 0_u64;
    let mut prompt_sent = false;
    let mut attach_mode = opts.attach_mode;
    let mut line_rx = if opts.one_shot_prompt.is_none() {
        Some(spawn_stdin_reader())
    } else {
        None
    };

    'reconnect: loop {
        let DaemonResponse::SessionAttached {
            session,
            events,
            assigned_role,
            controller_client_id,
        } = client
            .request(DaemonRequest::SessionAttach {
                session_id: opts.session_id,
                after_seq: last_seen_seq,
                mode: attach_mode,
            })
            .await?
        else {
            anyhow::bail!("unexpected SessionAttached response");
        };

        let mut current_role = assigned_role;
        if !opts.json_mode && current_role == AttachmentRole::Observer {
            println!(
                "[lock] attached as [ReadOnly] observer (controller: {}; use `--takeover` or `/takeover` to claim write control)",
                controller_client_id.as_deref().unwrap_or("none")
            );
        }

        for ev in &events {
            if ev.seq > last_seen_seq {
                last_seen_seq = ev.seq;
                render_event(ev, opts.json_mode);
            }
        }

        if let Some(prompt_text) = &opts.one_shot_prompt {
            if !prompt_sent {
                send_prompt_maybe_with_attachments(
                    &client,
                    opts.session_id,
                    prompt_text.clone(),
                    &opts.attach_files,
                )
                .await?;
                prompt_sent = true;
            }

            while let Some(ev) = client.next_event().await {
                if ev.seq != 0 && ev.seq <= last_seen_seq {
                    continue;
                }
                if ev.seq > last_seen_seq {
                    last_seen_seq = ev.seq;
                }
                render_event(&ev, opts.json_mode);
                match ev.event {
                    NormalizedSessionEvent::PermissionRequested {
                        approval_id,
                        options,
                        ..
                    } => {
                        let decision = prompt_permission_decision(&options);
                        client
                            .request(DaemonRequest::SessionRespondPermission {
                                session_id: opts.session_id,
                                approval_id,
                                decision,
                            })
                            .await?;
                    }
                    NormalizedSessionEvent::TurnCompleted { .. }
                    | NormalizedSessionEvent::AgentExited { .. }
                    | NormalizedSessionEvent::AuthRequired { .. } => {
                        let _ = client
                            .request(DaemonRequest::SessionDetach {
                                session_id: opts.session_id,
                            })
                            .await;
                        return Ok(());
                    }
                    _ => {}
                }
            }
        } else {
            if !opts.json_mode
                && session.status == SessionStatus::Interrupted
                && last_seen_seq == events.last().map_or(0, |e| e.seq)
            {
                println!("[notice] prior daemon run was interrupted; transcript replayed above.");
            }
            if !opts.json_mode {
                print!(
                    "{}",
                    if current_role == AttachmentRole::Observer {
                        "[readonly]> "
                    } else {
                        "you> "
                    }
                );
                let _ = std::io::stdout().flush();
            }

            let rx = line_rx.as_mut().expect("interactive stdin channel");
            loop {
                tokio::select! {
                    _ = tokio::signal::ctrl_c() => {
                        let _ = client.request(DaemonRequest::SessionCancel { session_id: opts.session_id }).await;
                        if !opts.json_mode {
                            println!("\n[cancelled active turn; type `/detach` or Ctrl+D to exit]");
                            print!("you> ");
                            let _ = std::io::stdout().flush();
                        }
                    }
                    maybe_ev = client.next_event() => {
                        let Some(ev) = maybe_ev else {
                            break;
                        };
                        if ev.seq != 0 && ev.seq <= last_seen_seq {
                            continue;
                        }
                        if ev.seq > last_seen_seq {
                            last_seen_seq = ev.seq;
                        }
                        render_event(&ev, opts.json_mode);
                        match ev.event {
                            NormalizedSessionEvent::PermissionRequested { approval_id, options, .. } => {
                                if current_role == AttachmentRole::Controller {
                                    let decision = prompt_permission_decision(&options);
                                    client.request(DaemonRequest::SessionRespondPermission {
                                        session_id: opts.session_id,
                                        approval_id,
                                        decision,
                                    }).await?;
                                }
                            }
                            NormalizedSessionEvent::DetachedByTakeover { .. } => {
                                current_role = AttachmentRole::Observer;
                                if !opts.json_mode {
                                    print!("[readonly]> ");
                                    let _ = std::io::stdout().flush();
                                }
                            }
                            NormalizedSessionEvent::TurnCompleted { .. } => {
                                if !opts.json_mode {
                                    print!("you> ");
                                    let _ = std::io::stdout().flush();
                                }
                            }
                            NormalizedSessionEvent::AgentExited { .. } => return Ok(()),
                            _ => {}
                        }
                    }
                    maybe_line = rx.recv() => {
                        let Some(input) = maybe_line else {
                            let _ = client.request(DaemonRequest::SessionDetach { session_id: opts.session_id }).await;
                            return Ok(());
                        };
                        if input.is_empty() {
                            if !opts.json_mode {
                                print!("you> ");
                                let _ = std::io::stdout().flush();
                            }
                            continue;
                        }
                        if input == "/detach" || input == "/exit" || input == "/quit" {
                            let _ = client.request(DaemonRequest::SessionDetach { session_id: opts.session_id }).await;
                            if !opts.json_mode {
                                let sid =
                                    Uuid::parse_str(&opts.session_id.to_string()).unwrap_or_default();
                                println!("Detached. Reattach with: remote-agents resume {sid}");
                            }
                            return Ok(());
                        }
                        if input == "/takeover" {
                            client.request(DaemonRequest::SessionTakeover { session_id: opts.session_id }).await?;
                            current_role = AttachmentRole::Controller;
                            if !opts.json_mode {
                                println!("[lock] claimed controller write lease.");
                                print!("you> ");
                                let _ = std::io::stdout().flush();
                            }
                            continue;
                        }
                        if current_role == AttachmentRole::Observer {
                            if !opts.json_mode {
                                println!("[readonly] write blocked; run `/takeover` to claim control.");
                                print!("[readonly]> ");
                                let _ = std::io::stdout().flush();
                            }
                            continue;
                        }
                        send_prompt_maybe_with_attachments(
                            &client,
                            opts.session_id,
                            input,
                            &opts.attach_files,
                        ).await?;
                    }
                }
            }
        }

        if !opts.json_mode {
            eprintln!(
                "\n[ssh] connection lost (remote session remains running on `{}`). Press Ctrl+C to abort.",
                opts.host_alias
            );
        }

        for attempt in 0_u32.. {
            let delay_ms = reconnect_backoff_ms(attempt, jitter_seed(attempt));
            if !opts.json_mode {
                eprintln!("[ssh] reconnecting in {:.1}s...", delay_ms as f64 / 1000.0);
            }
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {
                    if !opts.json_mode {
                        let sid =
                            Uuid::parse_str(&opts.session_id.to_string()).unwrap_or_default();
                        eprintln!("[ssh] reconnect aborted. Resume later with: remote-agents resume {sid} --host {}", opts.host_alias);
                    }
                    return Ok(());
                }
                _ = tokio::time::sleep(std::time::Duration::from_millis(delay_ms)) => {}
            }

            match connect_host_daemon(cfg, &opts.host_alias, opts.batch, opts.ssh_backend).await {
                Ok((new_client, new_bridge)) => {
                    client = Arc::new(new_client);
                    _bridge = new_bridge;
                    attach_mode = AttachMode::Controller;
                    if !opts.json_mode {
                        eprintln!(
                            "[ssh] reconnected to `{}` (resuming from seq {last_seen_seq})",
                            opts.host_alias
                        );
                    }
                    continue 'reconnect;
                }
                Err(err) => {
                    if !opts.json_mode {
                        eprintln!("[ssh] reconnect attempt {} failed: {err}", attempt + 1);
                    }
                }
            }
        }
    }
}

async fn attach_and_interact_tui(
    cfg: &AppConfig,
    client: Arc<DaemonClient>,
    bridge: SshBridgeProcess,
    opts: AttachSessionOptions,
) -> anyhow::Result<()> {
    let mut telemetry = ra_tui::remote_header::RemoteTelemetry::new(
        opts.session_id,
        opts.agent_id.clone(),
        opts.host_alias.clone(),
        opts.workspace.clone(),
    );
    telemetry.worktree_name = opts.worktree_name.clone();
    telemetry.auth_mode = opts.auth_mode;

    if let Ok(DaemonResponse::Workspace(ws)) = client
        .request(DaemonRequest::WorkspaceInspect {
            path: opts.workspace.clone(),
        })
        .await
    {
        telemetry.git_branch = ws.git_branch;
        telemetry.git_dirty = ws.git_dirty;
    }

    let attached = client
        .request(DaemonRequest::SessionAttach {
            session_id: opts.session_id,
            after_seq: 0,
            mode: opts.attach_mode,
        })
        .await?;

    let DaemonResponse::SessionAttached {
        session,
        events,
        assigned_role,
        ..
    } = attached
    else {
        anyhow::bail!("unexpected response to SessionAttach: {attached:?}");
    };

    telemetry.role = assigned_role;
    telemetry.session_status = session.status;

    let transport = crate::tui::remote_transport::CliRemoteTransport::new(
        cfg.clone(),
        opts.host_alias.clone(),
        opts.batch,
        opts.ssh_backend,
        client,
        bridge,
    );

    let config = ra_tui::bridge::RemoteTuiConfig {
        telemetry,
        initial_events: events,
        initial_prompt: opts.one_shot_prompt,
        initial_attachments: opts
            .attach_files
            .into_iter()
            .map(|p| p.display().to_string())
            .collect(),
        animations_enabled: true,
        inline_mode: opts.inline_mode,
        auto_forward_ports: cfg.defaults.auto_forward_ports,
    };

    ra_tui::bridge::run_remote_tui(config, transport).await
}

async fn send_prompt_maybe_with_attachments(
    client: &DaemonClient,
    session_id: Uuid,
    text: String,
    attach_files: &[PathBuf],
) -> anyhow::Result<()> {
    if attach_files.is_empty() {
        client
            .request(DaemonRequest::SessionSendPrompt { session_id, text })
            .await?;
        return Ok(());
    }
    let mut staged = Vec::with_capacity(attach_files.len());
    for p in attach_files {
        let (att_ref, _sha, _bytes) = client.stage_attachment(session_id, p).await?;
        staged.push(att_ref);
    }
    client
        .request(DaemonRequest::SessionSendPromptWithAttachments {
            session_id,
            text,
            attachments: staged,
        })
        .await?;
    Ok(())
}

fn spawn_stdin_reader() -> mpsc::UnboundedReceiver<String> {
    let (line_tx, line_rx) = mpsc::unbounded_channel::<String>();
    std::thread::spawn(move || {
        let mut reader = BufReader::new(tokio::io::stdin());
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build();
        if let Ok(rt) = rt {
            rt.block_on(async move {
                let mut line = String::new();
                while let Ok(n) = reader.read_line(&mut line).await {
                    if n == 0 {
                        break;
                    }
                    let trimmed = line.trim().to_string();
                    line.clear();
                    if line_tx.send(trimmed).is_err() {
                        break;
                    }
                }
            });
        }
    });
    line_rx
}

fn jitter_seed(attempt: u32) -> u64 {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0);
    nanos ^ (u64::from(attempt).wrapping_mul(0x9e37_79b9_7f4a_7c15))
}

/// Compute exponential reconnect delay (`1s, 2s, 4s, 8s, 16s, max 30s`) with ±20% jitter.
#[must_use]
pub fn reconnect_backoff_ms(attempt: u32, jitter_seed: u64) -> u64 {
    let base_secs = (1_u64 << attempt.min(5)).min(30);
    let base_ms = base_secs * 1000;
    let pct_offset = (jitter_seed % 41) as i64 - 20; // [-20%, +20%]
    let delta = (base_ms as i64 * pct_offset) / 100;
    (base_ms as i64 + delta).max(200) as u64
}

fn handle_local_sessions_list(
    cfg: &AppConfig,
    paths: &AppPaths,
    host_filter: Option<&str>,
    json_mode: bool,
) -> anyhow::Result<()> {
    let dir = crate::teleport_history::resolve_teleport_history_dir(cfg, paths, None);
    let list = crate::teleport_history::list_local_teleport_sessions(&dir, host_filter)?;
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&list)?);
        return Ok(());
    }
    if list.is_empty() {
        println!(
            "No local `--teleport` or `mesh` transcripts found in {}.",
            dir.display()
        );
        return Ok(());
    }
    for s in list {
        let sid = Uuid::parse_str(&s.session_id.to_string()).unwrap_or_default();
        let sid_str = sid.to_string();
        let short = &sid_str[..8];
        let ts = crate::teleport_history::format_utc_iso(s.created_at_ms);
        let status = s.exit_reason.as_deref().unwrap_or("unfinalized");
        let preview = s
            .prompt_preview
            .as_deref()
            .map(|p| format!("  \"{p}\""))
            .unwrap_or_default();
        println!(
            "{sid} ({short})  {:<8}  {:<12}  {:<18}  {:>2}t  {:<18}  {}{}",
            s.mode, s.agent_id, s.host_alias, s.turn_count, ts, status, preview
        );
    }
    Ok(())
}

fn handle_local_sessions_prune(
    cfg: &AppConfig,
    paths: &AppPaths,
    older_than_days: Option<u32>,
    keep_latest: Option<usize>,
    json_mode: bool,
) -> anyhow::Result<()> {
    let dir = crate::teleport_history::resolve_teleport_history_dir(cfg, paths, None);
    let report =
        crate::teleport_history::prune_local_teleport_sessions(&dir, older_than_days, keep_latest)?;
    if json_mode {
        println!("{}", serde_json::to_string_pretty(&report)?);
    } else {
        println!(
            "Pruned local transcripts in {}: {} sessions ({} files, {} bytes reclaimed)",
            dir.display(),
            report.sessions_deleted,
            report.files_deleted,
            report.reclaimed_bytes
        );
    }
    Ok(())
}

fn handle_local_session_export(
    cfg: &AppConfig,
    paths: &AppPaths,
    session_id: &str,
    output: Option<PathBuf>,
    json_mode: bool,
) -> anyhow::Result<()> {
    let dir = crate::teleport_history::resolve_teleport_history_dir(cfg, paths, None);
    let jsonl_path = crate::teleport_history::find_local_teleport_session(&dir, session_id)?;
    let markdown = crate::teleport_history::render_jsonl_file_to_markdown(&jsonl_path)?;

    let write_stdout = output
        .as_deref()
        .is_some_and(|p| p == std::path::Path::new("-"));
    if write_stdout {
        if json_mode {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "session_id": session_id,
                    "jsonl_path": jsonl_path,
                    "markdown": markdown,
                }))?
            );
        } else {
            print!("{markdown}");
        }
        return Ok(());
    }

    let out_path = output.unwrap_or_else(|| {
        let short: String = session_id
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-')
            .take(8)
            .collect();
        let slug = if short.is_empty() {
            "session".to_string()
        } else {
            short
        };
        PathBuf::from(format!("./remote-agents-local-{slug}.md"))
    });
    if let Some(parent) = out_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    std::fs::write(&out_path, markdown.as_bytes())?;
    if json_mode {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "session_id": session_id,
                "jsonl_path": jsonl_path,
                "output_path": out_path,
                "bytes": markdown.len(),
            }))?
        );
    } else {
        println!(
            "Exported local transcript -> {} ({} bytes)",
            out_path.display(),
            markdown.len()
        );
    }
    Ok(())
}

fn print_response(resp: &DaemonResponse, json_mode: bool) -> anyhow::Result<()> {
    if json_mode {
        println!("{}", serde_json::to_string_pretty(resp)?);
    } else {
        println!("{resp:#?}");
    }
    Ok(())
}

async fn run_remote_auth_login(
    cfg: &AppConfig,
    client: &DaemonClient,
    target_host: &str,
    resolved_agent: &ra_config::AgentCatalogEntry,
    batch: bool,
    json_mode: bool,
) -> anyhow::Result<bool> {
    let DaemonResponse::AuthStatus(probe) = client
        .request(DaemonRequest::AuthStatus {
            agent_id: resolved_agent.id.clone(),
            command: resolved_agent.command.clone(),
            args: resolved_agent.args.clone(),
            env_allowlist: resolved_agent.env_allowlist.clone(),
        })
        .await?
    else {
        anyhow::bail!("unexpected AuthStatus response");
    };
    if let Some(cmd_vec) = probe.login_command {
        let host_cfg = cfg.hosts.get(target_host);
        let destination = host_cfg
            .map(|h| h.destination.as_str())
            .unwrap_or(target_host);
        let port = host_cfg.and_then(|h| h.port);
        let identity = host_cfg.and_then(|h| h.identity_file.as_deref());
        let resolved = resolve_ssh_target(&cfg.ssh.binary, destination, port, identity).await?;
        let transport = OpenSshTransport::new(cfg.ssh.clone());
        let endpoint = SshEndpoint {
            destination: &resolved.destination,
            port: Some(resolved.port),
            identity_file: identity,
            batch_mode: batch,
        };
        let (effective_cmd, local_forwards) = plan_remote_login_command(
            &resolved_agent.id,
            &cmd_vec,
            has_local_desktop_browser(),
            is_local_port_free(1455),
        );
        let remote_cmd = build_remote_login_shell_command(&resolved_agent.id, &effective_cmd);
        if !json_mode {
            if !local_forwards.is_empty() {
                println!(
                    "[auth] launching browser OAuth login on `{target_host}` with SSH tunnel {} ({})",
                    local_forwards.join(", "),
                    effective_cmd.join(" ")
                );
            } else {
                println!(
                    "[auth] launching interactive login on `{target_host}`: {}",
                    effective_cmd.join(" ")
                );
            }
        }
        let code = transport
            .run_interactive_tty_with_forwards(endpoint, &local_forwards, &remote_cmd)
            .await?;
        if code != Some(0) {
            anyhow::bail!("remote login command exited with status {code:?}");
        }
        Ok(true)
    } else {
        println!("{}", probe.login_hint);
        Ok(false)
    }
}

fn has_local_desktop_browser() -> bool {
    if std::env::var_os("SSH_CONNECTION").is_some_and(|v| !v.is_empty()) {
        return false;
    }
    #[cfg(any(target_os = "macos", target_os = "windows"))]
    {
        true
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        std::env::var_os("DISPLAY").is_some_and(|v| !v.is_empty())
            || std::env::var_os("WAYLAND_DISPLAY").is_some_and(|v| !v.is_empty())
    }
}

#[allow(clippy::too_many_arguments)]
async fn project_local_identity_for_session(
    cfg: &mut AppConfig,
    paths: &AppPaths,
    client: &DaemonClient,
    session_id: Uuid,
    host_alias: &str,
    agent_id: &str,
    batch: bool,
    auto_yes: bool,
    json_mode: bool,
) -> anyhow::Result<()> {
    let bundle = ra_config::discover_local_identity(agent_id).ok_or_else(|| {
        anyhow::anyhow!(
            "no local credentials found on this machine for `{agent_id}`; sign into `{agent_id}` locally or use `--auth-mode remote-storage`"
        )
    })?;

    if !cfg.trusted_identity_hosts.contains(host_alias) {
        if batch && !auto_yes {
            anyhow::bail!(
                "host `{host_alias}` is not in `trusted_identity_hosts`; approve interactively once or pass `-y` to allow RAM-only LocalIdentity projection"
            );
        }
        if !auto_yes && !json_mode && std::io::stdin().is_terminal() {
            eprint!(
                "[auth] Share your local `{agent_id}` login with `{host_alias}` in RAM-only mode? (Use `--auth-mode=local-broker` or `--teleport` for untrusted hosts) [Y/n] "
            );
            let _ = std::io::stderr().flush();
            let mut answer = String::new();
            std::io::stdin().read_line(&mut answer)?;
            let norm = answer.trim().to_ascii_lowercase();
            if !(norm.is_empty() || norm == "y" || norm == "yes") {
                anyhow::bail!("LocalIdentity projection declined by user");
            }
        }
        cfg.trusted_identity_hosts.insert(host_alias.to_string());
        let _ = cfg.save(&paths.config_file);
    }

    let DaemonResponse::IdentityProjected { .. } = client
        .request(DaemonRequest::IdentityProject {
            session_id,
            agent_id: agent_id.to_string(),
            files: bundle.files,
            env: bundle.env,
            allow_disk_fallback: false,
        })
        .await?
    else {
        anyhow::bail!("unexpected IdentityProject response");
    };
    Ok(())
}

fn is_local_port_free(port: u16) -> bool {
    std::net::TcpListener::bind(("127.0.0.1", port)).is_ok()
}

/// Choose the remote login argv and SSH `-L` forwards for `agent_id`.
///
/// For Codex, when a local desktop session is available and local port 1455 is free,
/// use normal `codex login` with `-L 127.0.0.1:1455:127.0.0.1:1455` so the user can
/// authenticate in their local browser; otherwise fall back to `codex login --device-auth`.
fn plan_remote_login_command(
    agent_id: &str,
    cmd_vec: &[String],
    desktop_available: bool,
    port_1455_free: bool,
) -> (Vec<String>, Vec<String>) {
    let mut cmd = cmd_vec.to_vec();
    if agent_id != "codex" {
        return (cmd, Vec::new());
    }
    if desktop_available && port_1455_free {
        cmd.retain(|arg| arg != "--device-auth");
        return (cmd, vec!["127.0.0.1:1455:127.0.0.1:1455".to_string()]);
    }
    if !cmd.iter().any(|arg| arg == "--device-auth") {
        cmd.push("--device-auth".to_string());
    }
    (cmd, Vec::new())
}

fn build_remote_login_shell_command(agent_id: &str, cmd_vec: &[String]) -> String {
    let Some(bin) = cmd_vec.first() else {
        return "sh -lc 'exit 127'".to_string();
    };
    if bin.contains('/') {
        let inner = shell_join_posix(cmd_vec);
        let arg = shell_join_posix(&[format!("exec {inner}")]);
        return format!("sh -lc {arg}");
    }
    let mut argv = Vec::with_capacity(cmd_vec.len() + 2);
    argv.push("_".to_string());
    argv.push(bin.clone());
    argv.push(agent_id.to_string());
    argv.extend(cmd_vec[1..].iter().cloned());
    let quoted_argv = shell_join_posix(&argv);
    let script = r#"bin_name="$1"; agent_id="$2"; shift 2; resolved=$(command -v "$bin_name" 2>/dev/null || true); if [ -z "$resolved" ]; then for c in "$HOME/.local/share/remote-agents/agents/$agent_id/node_modules/.bin/$bin_name" "$HOME/.local/bin/$bin_name" "$HOME/.npm/_npx"/*/node_modules/.bin/"$bin_name"; do if [ -x "$c" ]; then resolved="$c"; break; fi; done; fi; if [ -n "$resolved" ]; then exec "$resolved" "$@"; elif command -v npx >/dev/null 2>&1 && [ "$agent_id" = "codex" ]; then exec npx -y @openai/codex "$@"; elif command -v npx >/dev/null 2>&1 && [ "$agent_id" = "claude" ]; then exec npx -y @anthropic-ai/claude-code "$@"; elif command -v npx >/dev/null 2>&1 && [ "$agent_id" = "gemini" ]; then exec npx -y @google/gemini-cli "$@"; else exec "$bin_name" "$@"; fi"#;
    format!("sh -lc '{script}' {quoted_argv}")
}

fn is_acp_auth_error(err: &anyhow::Error) -> bool {
    let msg = format!("{err:#}").to_ascii_lowercase();
    msg.contains("authentication required")
        || msg.contains("refresh token was revoked")
        || msg.contains("please log out and sign in again")
        || msg.contains("you have been logged out")
        || msg.contains("not authenticated")
}

fn enrich_auth_error(
    err: anyhow::Error,
    agent_id: &str,
    host_alias: &str,
    auth_mode: AuthMode,
) -> anyhow::Error {
    let base = format!("{err:#}");
    let hint = match auth_mode {
        AuthMode::RemoteStorage => format!(
            "Remote `{agent_id}` on `{host_alias}` is not signed in (local CLI logins do not authenticate remote hosts).\nRun: remote-agents auth login {agent_id} {host_alias}\nOr pass --auth-mode local-broker with a key saved in `remote-agents secret set <provider>`."
        ),
        AuthMode::LocalBroker => format!(
            "Remote `{agent_id}` on `{host_alias}` rejected credentials under Model B (`local-broker`).\nVerify your local keyring entry (`remote-agents secret status`) or run `remote-agents auth login {agent_id} {host_alias}`."
        ),
        AuthMode::LocalIdentity => format!(
            "Remote `{agent_id}` on `{host_alias}` rejected projected local credentials (`local-identity`).\nSign into `{agent_id}` locally on your main machine, or run `remote-agents auth login {agent_id} {host_alias}`."
        ),
    };
    anyhow::anyhow!("{base}\n\n{hint}")
}

async fn prompt_and_run_remote_login(
    cfg: &AppConfig,
    client: &DaemonClient,
    host_alias: &str,
    agent: &ra_config::AgentCatalogEntry,
    batch: bool,
    json_mode: bool,
    err: &anyhow::Error,
) -> anyhow::Result<bool> {
    eprintln!(
        "[auth] Remote `{}` on `{host_alias}` needs sign-in ({err:#}).",
        agent.id
    );
    eprintln!(
        "[auth] Note: signing into `{}` locally does not authenticate `{host_alias}`.",
        agent.id
    );
    eprint!("[auth] Launch interactive remote login on `{host_alias}` now? [Y/n] ");
    let _ = std::io::stderr().flush();
    let mut answer = String::new();
    std::io::stdin().read_line(&mut answer)?;
    let normalized = answer.trim().to_ascii_lowercase();
    if normalized.is_empty() || normalized == "y" || normalized == "yes" {
        return run_remote_auth_login(cfg, client, host_alias, agent, batch, json_mode).await;
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_remote_login_shell_command_with_npx_and_local_fallbacks() {
        let cmd = vec![
            "codex".to_string(),
            "login".to_string(),
            "--device-auth".to_string(),
        ];
        let sh = build_remote_login_shell_command("codex", &cmd);
        assert!(sh.contains(".npm/_npx"));
        assert!(sh.contains("@openai/codex"));
        assert!(sh.contains("'_' 'codex' 'codex' 'login' '--device-auth'"));

        let abs = vec![
            "/home/quest/.npm/_npx/123/node_modules/.bin/codex".to_string(),
            "login".to_string(),
            "--device-auth".to_string(),
        ];
        let sh_abs = build_remote_login_shell_command("codex", &abs);
        assert!(sh_abs.starts_with("sh -lc "));
        assert!(sh_abs.contains("/home/quest/.npm/_npx/123/node_modules/.bin/codex"));
    }

    #[test]
    fn detects_and_explains_remote_acp_auth_failures() {
        assert!(is_acp_auth_error(&anyhow::anyhow!(
            "AgentUnavailable: ACP protocol error: Authentication required"
        )));
        assert!(is_acp_auth_error(&anyhow::anyhow!(
            "Your access token could not be refreshed because your refresh token was revoked. Please log out and sign in again."
        )));
        assert!(!is_acp_auth_error(&anyhow::anyhow!("connection timed out")));

        let enriched = enrich_auth_error(
            anyhow::anyhow!("Authentication required"),
            "codex",
            "local-quest",
            AuthMode::RemoteStorage,
        )
        .to_string();
        assert!(enriched.contains("remote-agents auth login codex local-quest"));
        assert!(enriched.contains("--auth-mode local-broker"));
    }

    #[test]
    fn plans_codex_browser_oauth_tunnel_or_headless_device_auth_fallback() {
        let base = vec![
            "codex".to_string(),
            "login".to_string(),
            "--device-auth".to_string(),
        ];

        // Desktop + free port 1455 -> strips --device-auth and forwards 127.0.0.1:1455
        let (cmd, fwds) = plan_remote_login_command("codex", &base, true, true);
        assert_eq!(cmd, vec!["codex", "login"]);
        assert_eq!(fwds, vec!["127.0.0.1:1455:127.0.0.1:1455"]);

        // Headless -> keeps/adds --device-auth and omits port forward
        let no_flag = vec!["codex".to_string(), "login".to_string()];
        let (cmd_headless, fwds_headless) =
            plan_remote_login_command("codex", &no_flag, false, true);
        assert_eq!(cmd_headless, vec!["codex", "login", "--device-auth"]);
        assert!(fwds_headless.is_empty());

        // Port 1455 busy -> falls back to --device-auth
        let (cmd_busy, fwds_busy) = plan_remote_login_command("codex", &no_flag, true, false);
        assert_eq!(cmd_busy, vec!["codex", "login", "--device-auth"]);
        assert!(fwds_busy.is_empty());
    }

    #[test]
    fn backoff_scales_and_caps_with_twenty_percent_jitter() {
        for attempt in 0..10 {
            let cap = (1_u64 << attempt.min(5)).min(30) * 1000;
            let low = cap * 80 / 100;
            let high = cap * 120 / 100;
            for seed in [0, 20, 40, 12345] {
                let val = reconnect_backoff_ms(attempt, seed);
                assert!(val >= low && val <= high, "attempt={attempt} val={val}");
            }
        }
    }
}
