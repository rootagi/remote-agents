//! `RemoteTuiTransport` implementation backed by `ra-cli`'s SSH tunnel, `DaemonClient`,
//! and local OS keyring (`OsKeyringVault`).

use std::sync::Arc;

use anyhow::Result;
use ra_config::{AppConfig, OsKeyringVault, SecretVault};
use ra_proto::{
    AttachMode, AttachmentRole, BrokerLlmApi, DaemonRequest, DaemonResponse, SequencedEvent,
    SshBackendKind,
};
use ra_ssh::SshBridgeProcess;
use ra_tui::bridge::app_loop::{BoxFuture, RemoteTuiTransport};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use secrecy::SecretString;
use uuid::Uuid;

use crate::client::{DaemonClient, TcpTunnelHandle};
use crate::orchestrator::connect_host_daemon;

pub struct CliRemoteTransport {
    cfg: AppConfig,
    host_alias: String,
    batch: bool,
    ssh_backend: SshBackendKind,
    client: Arc<DaemonClient>,
    _bridge: SshBridgeProcess,
    vault: OsKeyringVault,
    active_tunnels: Vec<TcpTunnelHandle>,
}

impl CliRemoteTransport {
    pub fn new(
        cfg: AppConfig,
        host_alias: String,
        batch: bool,
        ssh_backend: SshBackendKind,
        client: Arc<DaemonClient>,
        bridge: SshBridgeProcess,
    ) -> Self {
        Self {
            cfg,
            host_alias,
            batch,
            ssh_backend,
            client,
            _bridge: bridge,
            vault: OsKeyringVault::new(),
            active_tunnels: Vec::new(),
        }
    }

    fn provider_id(api: BrokerLlmApi) -> &'static str {
        match api {
            BrokerLlmApi::OpenAi => "openai",
            BrokerLlmApi::Anthropic => "anthropic",
            BrokerLlmApi::Gemini => "gemini",
        }
    }
}

impl RemoteTuiTransport for CliRemoteTransport {
    fn next_event(&mut self) -> BoxFuture<'_, Result<Option<SequencedEvent>>> {
        let client = Arc::clone(&self.client);
        Box::pin(async move { Ok(client.next_event().await) })
    }

    fn send_request(&mut self, req: DaemonRequest) -> BoxFuture<'_, Result<DaemonResponse>> {
        let client = Arc::clone(&self.client);
        Box::pin(async move { client.request(req).await })
    }

    fn upload_attachment(
        &mut self,
        session_id: Uuid,
        filename: String,
        _mime_type: String,
        bytes: Vec<u8>,
    ) -> BoxFuture<'_, Result<String>> {
        let client = Arc::clone(&self.client);
        Box::pin(async move {
            let dir = tempfile::tempdir()?;
            let safe_name = std::path::Path::new(&filename)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or("attachment.bin");
            let temp_path = dir.path().join(safe_name);
            tokio::fs::write(&temp_path, &bytes).await?;
            let (att_ref, _sha, _size) = client.stage_attachment(session_id, &temp_path).await?;
            Ok(att_ref.remote_path)
        })
    }

    fn reconnect(
        &mut self,
        session_id: Uuid,
        after_seq: u64,
        takeover: bool,
    ) -> BoxFuture<'_, Result<(AttachmentRole, Vec<SequencedEvent>)>> {
        Box::pin(async move {
            let (new_client, new_bridge) =
                connect_host_daemon(&self.cfg, &self.host_alias, self.batch, self.ssh_backend)
                    .await?;
            let new_client = Arc::new(new_client);
            let mode = if takeover {
                AttachMode::Takeover
            } else {
                AttachMode::ReadOnly
            };
            let resp = new_client
                .request(DaemonRequest::SessionAttach {
                    session_id,
                    after_seq,
                    mode,
                })
                .await?;
            let DaemonResponse::SessionAttached {
                events,
                assigned_role,
                ..
            } = resp
            else {
                anyhow::bail!("unexpected response on reconnect: {resp:?}");
            };
            self.client = new_client;
            self._bridge = new_bridge;
            Ok((assigned_role, events))
        })
    }

    fn list_keyring_status(&mut self) -> Vec<(BrokerLlmApi, bool)> {
        [
            BrokerLlmApi::OpenAi,
            BrokerLlmApi::Anthropic,
            BrokerLlmApi::Gemini,
        ]
        .into_iter()
        .map(|api| {
            let present = self
                .vault
                .has_secret(Self::provider_id(api))
                .unwrap_or(false);
            (api, present)
        })
        .collect()
    }

    fn store_keyring_secret(&mut self, api: BrokerLlmApi, secret: String) -> Result<()> {
        self.vault
            .set_secret(Self::provider_id(api), SecretString::from(secret))?;
        Ok(())
    }

    fn delete_keyring_secret(&mut self, api: BrokerLlmApi) -> Result<()> {
        let _ = self.vault.delete_secret(Self::provider_id(api))?;
        Ok(())
    }

    fn format_hosts_lines(&mut self) -> Vec<Line<'static>> {
        let mut lines = vec![
            Line::from(Span::styled(
                format!(" Configured SSH Hosts ({}) ", self.cfg.hosts.len()),
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
        ];
        if self.cfg.hosts.is_empty() {
            lines.push(Line::from(Span::styled(
                format!("  • {} (ad-hoc SSH target)", self.host_alias),
                Style::default().fg(Color::Green),
            )));
            return lines;
        }
        for (alias, host) in &self.cfg.hosts {
            let marker = if alias == &self.host_alias {
                "● "
            } else {
                "○ "
            };
            let port_str = host.port.map(|p| format!(":{p}")).unwrap_or_default();
            let ws_str = host
                .default_workspace
                .as_deref()
                .map(|w| format!("  ws:{w}"))
                .unwrap_or_default();
            lines.push(Line::from(vec![
                Span::styled(
                    format!("  {marker}{alias:<18} "),
                    Style::default()
                        .fg(if alias == &self.host_alias {
                            Color::Green
                        } else {
                            Color::Cyan
                        })
                        .add_modifier(Modifier::BOLD),
                ),
                Span::raw(format!("{}{port_str}{ws_str}", host.destination)),
            ]));
        }
        lines
    }

    fn open_port_tunnel(
        &mut self,
        session_id: Uuid,
        remote_port: u16,
        local_port: Option<u16>,
    ) -> BoxFuture<'_, Result<u16>> {
        Box::pin(async move {
            let tunnel = self
                .client
                .open_tcp_tunnel(Some(session_id), remote_port, local_port)
                .await?;
            let bound = tunnel.local_port;
            self.active_tunnels.push(tunnel);
            Ok(bound)
        })
    }
}
