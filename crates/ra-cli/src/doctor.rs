use crate::client::DaemonClient;
use ra_config::{AppConfig, AppPaths, resolve_agent};
use ra_proto::{DaemonRequest, DaemonResponse};
use ra_ssh::{
    DaemonBootstrapper, OpenSshTransport, SshEndpoint, discover_hosts, resolve_ssh_target,
};
use serde::Serialize;

#[derive(Debug, Serialize)]
pub struct DoctorReport {
    pub ssh_binary: String,
    pub ssh_version: Option<String>,
    pub ssh_agent_socket: Option<String>,
    pub discovered_hosts: usize,
    pub remote_host: Option<String>,
    pub remote_daemon_version: Option<String>,
    pub remote_linger: Option<bool>,
    pub remote_kill_user_processes: Option<bool>,
    pub remote_node_version: Option<String>,
    pub remote_node_warning: Option<String>,
    pub agent_checks: Vec<AgentDoctorEntry>,
}

#[derive(Debug, Serialize)]
pub struct AgentDoctorEntry {
    pub id: String,
    pub command_found: bool,
    pub resolved_command: Option<String>,
    pub protocol_version: Option<u16>,
    pub authenticated: Option<bool>,
    pub auth_summary: Option<String>,
    pub error: Option<String>,
}

pub async fn run_doctor(
    cfg: &AppConfig,
    paths: &AppPaths,
    host: Option<&str>,
    batch: bool,
    json_mode: bool,
) -> anyhow::Result<()> {
    let ssh_version = tokio::process::Command::new(&cfg.ssh.binary)
        .arg("-V")
        .output()
        .await
        .ok()
        .map(|o| {
            let err = String::from_utf8_lossy(&o.stderr).trim().to_string();
            if err.is_empty() {
                String::from_utf8_lossy(&o.stdout).trim().to_string()
            } else {
                err
            }
        });

    let ssh_agent_socket = std::env::var("SSH_AUTH_SOCK").ok();
    let discovered = discover_hosts(cfg);

    let mut report = DoctorReport {
        ssh_binary: cfg.ssh.binary.clone(),
        ssh_version,
        ssh_agent_socket,
        discovered_hosts: discovered.len(),
        remote_host: host.map(str::to_string),
        remote_daemon_version: None,
        remote_linger: None,
        remote_kill_user_processes: None,
        remote_node_version: None,
        remote_node_warning: None,
        agent_checks: Vec::new(),
    };

    if let Some(host_alias) = host {
        let host_cfg = cfg.hosts.get(host_alias);
        let dest = host_cfg
            .map(|h| h.destination.as_str())
            .unwrap_or(host_alias);
        let resolved = resolve_ssh_target(
            &cfg.ssh.binary,
            dest,
            host_cfg.and_then(|h| h.port),
            host_cfg.and_then(|h| h.identity_file.as_deref()),
        )
        .await?;

        let transport = OpenSshTransport::new(cfg.ssh.clone());
        let boot = DaemonBootstrapper::new(&transport);
        let endpoint = SshEndpoint {
            destination: &resolved.destination,
            port: Some(resolved.port),
            identity_file: host_cfg.and_then(|h| h.identity_file.as_deref()),
            batch_mode: batch,
        };
        let (_outcome, bridge) = boot
            .connect_bridge(endpoint, cfg.daemon.prefer_systemd_user)
            .await?;
        let _guard = (bridge.child, bridge._guard);
        let client = DaemonClient::connect_stream(bridge.stdout, bridge.stdin).await?;
        if let DaemonResponse::Status(status) = client.request(DaemonRequest::Status).await? {
            report.remote_daemon_version = Some(status.daemon_version);
            report.remote_linger = status.env_status.linger_enabled;
            report.remote_kill_user_processes = status.env_status.kill_user_processes;
            report.remote_node_warning =
                node_version_warning(status.env_status.node_version.as_deref());
            report.remote_node_version = status.env_status.node_version;
        }
        for id in [
            "antigravity",
            "claude",
            "codex",
            "gemini",
            "opencode",
            "goose",
        ] {
            if let Some(agent) = resolve_agent(id, &cfg.agents)
                && let DaemonResponse::AgentPreflight(pf) = client
                    .request(DaemonRequest::AgentPreflight {
                        agent_id: agent.id.clone(),
                        command: agent.command.clone(),
                        args: agent.args.clone(),
                        env_allowlist: agent.env_allowlist.clone(),
                        protocol_preference: cfg.defaults.protocol_preference,
                    })
                    .await?
            {
                let (authenticated, auth_summary) = if let Ok(DaemonResponse::AuthStatus(auth)) =
                    client
                        .request(DaemonRequest::AuthStatus {
                            agent_id: agent.id.clone(),
                            command: agent.command,
                            args: agent.args,
                            env_allowlist: agent.env_allowlist,
                        })
                        .await
                {
                    (Some(auth.authenticated), Some(auth.summary))
                } else {
                    (None, None)
                };

                report.agent_checks.push(AgentDoctorEntry {
                    id: pf.agent_id,
                    command_found: pf.command_found,
                    resolved_command: pf.resolved_command,
                    protocol_version: pf.capabilities.map(|c| c.protocol_version),
                    authenticated,
                    auth_summary,
                    error: pf.error,
                });
            }
        }
    }

    if json_mode {
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(());
    }

    println!("Local config: {}", paths.config_file.display());
    println!(
        "OpenSSH: {}",
        report
            .ssh_version
            .as_deref()
            .unwrap_or("MISSING (install openssh-client)")
    );
    println!(
        "SSH agent: {}",
        report
            .ssh_agent_socket
            .as_deref()
            .unwrap_or("not set (SSH_AUTH_SOCK empty)")
    );
    println!("Discovered SSH hosts: {}", report.discovered_hosts);

    if let Some(h) = &report.remote_host {
        println!("\nRemote host `{h}`:");
        println!(
            "  remote-agentsd: {}",
            report.remote_daemon_version.as_deref().unwrap_or("unknown")
        );
        println!("  systemd linger: {:?}", report.remote_linger);
        println!(
            "  KillUserProcesses: {:?}",
            report.remote_kill_user_processes
        );
        if report.remote_kill_user_processes == Some(true) && report.remote_linger != Some(true) {
            println!(
                "  WARNING: KillUserProcesses=yes with Linger=no may kill background sessions on logout. Run `sudo loginctl enable-linger $USER` on host."
            );
        }
        println!(
            "  Node.js: {}",
            report.remote_node_version.as_deref().unwrap_or("not found")
        );
        if let Some(warn) = &report.remote_node_warning {
            println!("  WARNING: {warn}");
        }
        for ac in &report.agent_checks {
            let state = if ac.command_found {
                let ver = ac
                    .protocol_version
                    .map(|v| format!(" (ACP v{v})"))
                    .unwrap_or_default();
                let auth = ac
                    .auth_summary
                    .as_deref()
                    .map(|s| format!(" [{s}]"))
                    .unwrap_or_default();
                format!(
                    "{}{ver}{auth}",
                    ac.resolved_command.as_deref().unwrap_or("found")
                )
            } else {
                "missing".to_string()
            };
            println!("  agent {:12}: {state}", ac.id);
        }
    }

    Ok(())
}

fn node_version_warning(version: Option<&str>) -> Option<String> {
    let raw = version?;
    let trimmed = raw.trim().trim_start_matches('v');
    let major: u32 = trimmed.split('.').next()?.parse().ok()?;
    if major < 22 {
        Some(format!(
            "Node.js {raw} detected; npm-based adapters (@agentclientprotocol/codex-acp, @google/gemini-cli) require Node.js >= 22"
        ))
    } else {
        None
    }
}
