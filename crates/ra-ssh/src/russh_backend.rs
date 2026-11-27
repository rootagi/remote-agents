use crate::transport::{
    SshBridgeProcess, SshCaptureOutput, SshEndpoint, SshError, SshFailureKind, SshTransport,
};
use ra_config::{SshConfig, StrictHostKeyChecking};
use russh::ChannelMsg;
use russh::client::{self, AuthResult, Handle};
use russh::keys::known_hosts::{
    check_known_hosts, check_known_hosts_path, learn_known_hosts, learn_known_hosts_path,
};
use russh::keys::{PrivateKeyWithHashAlg, PublicKeyOrCertificate, load_secret_key};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

/// Embedded pure-Rust SSH transport powered by `russh` (`--features russh-transport`).
#[derive(Debug, Clone)]
pub struct RusshTransport {
    config: SshConfig,
    known_hosts_path: Option<PathBuf>,
}

impl RusshTransport {
    #[must_use]
    pub fn new(config: SshConfig) -> Self {
        Self {
            config,
            known_hosts_path: None,
        }
    }

    #[must_use]
    pub fn with_known_hosts_path(mut self, path: PathBuf) -> Self {
        self.known_hosts_path = Some(path);
        self
    }

    async fn connect_and_auth(
        &self,
        endpoint: &SshEndpoint<'_>,
    ) -> Result<Handle<ClientHandler>, SshError> {
        let (user, host) = split_user_host(endpoint.destination);
        let port = endpoint.port.unwrap_or(22);

        let cfg = Arc::new(client::Config {
            inactivity_timeout: Some(Duration::from_secs(
                self.config.connect_timeout_secs.max(30),
            )),
            keepalive_interval: Some(Duration::from_secs(self.config.server_alive_interval_secs)),
            keepalive_max: self.config.server_alive_count_max as usize,
            ..Default::default()
        });

        let handler = ClientHandler {
            host: host.clone(),
            port,
            strict: self.config.strict_host_key_checking,
            known_hosts_path: self.known_hosts_path.clone(),
        };

        let addr = format!("{host}:{port}");
        let mut handle = tokio::time::timeout(
            Duration::from_secs(self.config.connect_timeout_secs.max(1)),
            client::connect(cfg, &addr, handler),
        )
        .await
        .map_err(|_| SshError::Connection {
            destination: endpoint.destination.to_string(),
            kind: SshFailureKind::Timeout,
            detail: format!("TCP/SSH handshake to {addr} timed out"),
        })?
        .map_err(|err| map_russh_error(endpoint.destination, err))?;

        let mut authenticated = false;

        // 1. Try explicit identity file or standard ~/.ssh keys.
        let mut candidates = Vec::new();
        if let Some(id_path) = endpoint.identity_file {
            candidates.push(expand_tilde(id_path));
        }
        if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
            candidates.push(home.join(".ssh/id_ed25519"));
            candidates.push(home.join(".ssh/id_ecdsa"));
            candidates.push(home.join(".ssh/id_rsa"));
        }

        let rsa_hash = handle
            .best_supported_rsa_hash()
            .await
            .ok()
            .flatten()
            .flatten();
        for key_path in candidates {
            if !key_path.is_file() {
                continue;
            }
            if let Ok(key) = load_secret_key(&key_path, None) {
                let key_with_alg = PrivateKeyWithHashAlg::new(Arc::new(key), rsa_hash);
                if let Ok(AuthResult::Success) =
                    handle.authenticate_publickey(&user, key_with_alg).await
                {
                    authenticated = true;
                    break;
                }
            }
        }

        // 2. Fall back to SSH_AUTH_SOCK agent if available.
        if !authenticated
            && let Ok(mut agent) = russh::keys::agent::client::AgentClient::connect_env().await
            && let Ok(identities) = agent.request_identities().await
        {
            for identity in identities {
                if let russh::keys::agent::AgentIdentity::PublicKey { key, .. } = identity
                    && let Ok(AuthResult::Success) = handle
                        .authenticate_publickey_with(&user, key, rsa_hash, &mut agent)
                        .await
                {
                    authenticated = true;
                    break;
                }
            }
        }

        if !authenticated {
            return Err(SshError::Connection {
                destination: endpoint.destination.to_string(),
                kind: SshFailureKind::AuthFailed,
                detail: format!("publickey authentication failed for {user}@{host}:{port}"),
            });
        }

        Ok(handle)
    }
}

impl SshTransport for RusshTransport {
    fn exec_capture<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
        stdin_bytes: Option<&'a [u8]>,
    ) -> Pin<Box<dyn Future<Output = Result<SshCaptureOutput, SshError>> + Send + 'a>> {
        Box::pin(async move {
            let handle = self.connect_and_auth(&endpoint).await?;
            let mut channel = handle
                .channel_open_session()
                .await
                .map_err(|e| map_russh_error(endpoint.destination, e))?;
            channel
                .exec(true, remote_command)
                .await
                .map_err(|e| map_russh_error(endpoint.destination, e))?;

            if let Some(bytes) = stdin_bytes {
                channel
                    .data_bytes(bytes.to_vec())
                    .await
                    .map_err(|e| map_russh_error(endpoint.destination, e))?;
            }
            let _ = channel.eof().await;

            let mut stdout = Vec::new();
            let mut stderr = Vec::new();
            let mut status_code = None;

            while let Some(msg) = channel.wait().await {
                match msg {
                    ChannelMsg::Data { data } => stdout.extend_from_slice(&data),
                    ChannelMsg::ExtendedData { data, ext: 1 } => {
                        stderr.extend_from_slice(&data);
                    }
                    ChannelMsg::ExitStatus { exit_status } => {
                        status_code = Some(exit_status as i32);
                    }
                    _ => {}
                }
            }

            Ok(SshCaptureOutput {
                status_code,
                success: status_code == Some(0),
                stdout,
                stderr: String::from_utf8_lossy(&stderr).trim().to_string(),
            })
        })
    }

    fn spawn_piped<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<SshBridgeProcess, SshError>> + Send + 'a>> {
        Box::pin(async move {
            let handle = self.connect_and_auth(&endpoint).await?;
            let channel = handle
                .channel_open_session()
                .await
                .map_err(|e| map_russh_error(endpoint.destination, e))?;
            channel
                .exec(true, remote_command)
                .await
                .map_err(|e| map_russh_error(endpoint.destination, e))?;

            let stream = channel.into_stream();
            let (reader, writer) = tokio::io::split(stream);

            Ok(SshBridgeProcess {
                child: None,
                stdin: Box::pin(writer),
                stdout: Box::pin(reader),
                _guard: Some(Box::new(handle)),
            })
        })
    }
}

struct ClientHandler {
    host: String,
    port: u16,
    strict: StrictHostKeyChecking,
    known_hosts_path: Option<PathBuf>,
}

impl client::Handler for ClientHandler {
    type Error = russh::Error;

    async fn check_server_key(
        &mut self,
        server_public_key: &PublicKeyOrCertificate,
    ) -> Result<bool, Self::Error> {
        let PublicKeyOrCertificate::PublicKey { key: pubkey, .. } = server_public_key else {
            return Ok(false);
        };
        let known = match &self.known_hosts_path {
            Some(path) => check_known_hosts_path(&self.host, self.port, pubkey, path),
            None => check_known_hosts(&self.host, self.port, pubkey),
        };
        match known {
            Ok(true) => Ok(true),
            Ok(false) => {
                if self.strict == StrictHostKeyChecking::AcceptNew {
                    let _ = match &self.known_hosts_path {
                        Some(path) => learn_known_hosts_path(&self.host, self.port, pubkey, path),
                        None => learn_known_hosts(&self.host, self.port, pubkey),
                    };
                    Ok(true)
                } else {
                    Ok(false)
                }
            }
            Err(_) => Ok(false),
        }
    }
}

fn split_user_host(dest: &str) -> (String, String) {
    if let Some((user, host)) = dest.split_once('@') {
        (user.to_string(), host.to_string())
    } else {
        let user = std::env::var("USER").unwrap_or_else(|_| "root".to_string());
        (user, dest.to_string())
    }
}

fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/")
        && let Some(home) = std::env::var_os("HOME").map(PathBuf::from)
    {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn map_russh_error(destination: &str, err: russh::Error) -> SshError {
    let msg = err.to_string();
    let lower = msg.to_ascii_lowercase();
    let kind = if lower.contains("unknown key") || lower.contains("key changed") {
        SshFailureKind::HostKeyRejected
    } else if lower.contains("timed out") {
        SshFailureKind::Timeout
    } else if lower.contains("refused") || lower.contains("unreachable") {
        SshFailureKind::Unreachable
    } else {
        SshFailureKind::Other
    };
    SshError::Connection {
        destination: destination.to_string(),
        kind,
        detail: msg,
    }
}
