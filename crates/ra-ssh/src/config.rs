use ra_config::AppConfig;
use serde::{Deserialize, Serialize};
use ssh2_config::{ParseRule, SshConfig};
use std::collections::BTreeMap;
use std::fs::File;
use std::io::BufReader;
use std::path::PathBuf;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum SshConfigError {
    #[error("failed executing `{bin} -G`: {source}")]
    Spawn { bin: String, source: std::io::Error },
    #[error("`ssh -G {target}` failed (exit {code:?}): {stderr}")]
    ResolveFailed {
        target: String,
        code: Option<i32>,
        stderr: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HostSource {
    SshConfig,
    RemoteAgentsConfig,
    Both,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiscoveredHost {
    pub alias: String,
    pub destination: String,
    pub hostname: Option<String>,
    pub user: Option<String>,
    pub port: Option<u16>,
    pub source: HostSource,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSshTarget {
    pub destination: String,
    pub hostname: String,
    pub user: String,
    pub port: u16,
    pub identity_files: Vec<String>,
    pub proxy_jump: Option<String>,
    pub strict_host_key_checking: String,
}

/// Discover concrete host aliases from `~/.ssh/config` and `config.toml` hosts.
#[must_use]
pub fn discover_hosts(app_cfg: &AppConfig) -> Vec<DiscoveredHost> {
    let mut map: BTreeMap<String, DiscoveredHost> = BTreeMap::new();

    if let Some(ssh_cfg_path) = default_ssh_config_path()
        && let Ok(file) = File::open(&ssh_cfg_path)
    {
        let mut reader = BufReader::new(file);
        if let Ok(parsed) = SshConfig::default().parse(&mut reader, ParseRule::ALLOW_UNKNOWN_FIELDS)
        {
            for host in parsed.get_hosts() {
                for clause in &host.pattern {
                    if clause.negated {
                        continue;
                    }
                    let alias = clause.pattern.trim();
                    if alias.is_empty()
                        || alias.contains('*')
                        || alias.contains('?')
                        || alias.contains('!')
                    {
                        continue;
                    }
                    map.entry(alias.to_string())
                        .or_insert_with(|| DiscoveredHost {
                            alias: alias.to_string(),
                            destination: alias.to_string(),
                            hostname: host.params.host_name.clone(),
                            user: host.params.user.clone(),
                            port: host.params.port,
                            source: HostSource::SshConfig,
                        });
                }
            }
        }
    }

    for (alias, hcfg) in &app_cfg.hosts {
        map.entry(alias.clone())
            .and_modify(|existing| {
                existing.source = HostSource::Both;
                existing.destination = hcfg.destination.clone();
                if hcfg.port.is_some() {
                    existing.port = hcfg.port;
                }
            })
            .or_insert_with(|| DiscoveredHost {
                alias: alias.clone(),
                destination: hcfg.destination.clone(),
                hostname: None,
                user: None,
                port: hcfg.port,
                source: HostSource::RemoteAgentsConfig,
            });
    }

    map.into_values().collect()
}

/// Resolve effective OpenSSH parameters using `ssh -G`.
pub async fn resolve_ssh_target(
    ssh_bin: &str,
    destination: &str,
    port_override: Option<u16>,
    identity_override: Option<&str>,
) -> Result<ResolvedSshTarget, SshConfigError> {
    let mut cmd = tokio::process::Command::new(ssh_bin);
    cmd.arg("-G");
    if let Some(port) = port_override {
        cmd.args(["-p", &port.to_string()]);
    }
    if let Some(id) = identity_override {
        cmd.args(["-i", id]);
    }
    cmd.arg("--").arg(destination);

    let out = cmd.output().await.map_err(|source| SshConfigError::Spawn {
        bin: ssh_bin.to_string(),
        source,
    })?;

    if !out.status.success() {
        return Err(SshConfigError::ResolveFailed {
            target: destination.to_string(),
            code: out.status.code(),
            stderr: String::from_utf8_lossy(&out.stderr).trim().to_string(),
        });
    }

    let stdout = String::from_utf8_lossy(&out.stdout);
    Ok(parse_ssh_g_output(destination, &stdout))
}

/// Parse key-value lines emitted by `ssh -G`.
#[must_use]
pub fn parse_ssh_g_output(destination: &str, stdout: &str) -> ResolvedSshTarget {
    let mut hostname = destination.to_string();
    let mut user = std::env::var("USER").unwrap_or_else(|_| "root".into());
    let mut port: u16 = 22;
    let mut identity_files = Vec::new();
    let mut proxy_jump = None;
    let mut strict_host_key_checking = "ask".to_string();

    for line in stdout.lines() {
        let Some((key, val)) = line.split_once(' ') else {
            continue;
        };
        let val = val.trim();
        match key {
            "hostname" if !val.is_empty() => hostname = val.to_string(),
            "user" if !val.is_empty() => user = val.to_string(),
            "port" => {
                if let Ok(p) = val.parse::<u16>() {
                    port = p;
                }
            }
            "identityfile" if !val.is_empty() && val != "none" => {
                identity_files.push(val.to_string());
            }
            "proxyjump" if !val.is_empty() && val != "none" => {
                proxy_jump = Some(val.to_string());
            }
            "stricthostkeychecking" if !val.is_empty() => {
                strict_host_key_checking = val.to_string();
            }
            _ => {}
        }
    }

    ResolvedSshTarget {
        destination: destination.to_string(),
        hostname,
        user,
        port,
        identity_files,
        proxy_jump,
        strict_host_key_checking,
    }
}

fn default_ssh_config_path() -> Option<PathBuf> {
    std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".ssh").join("config"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ssh_g_directives() {
        let sample = "\
user alice
hostname 203.0.113.10
port 2222
proxyjump jump.example.com
identityfile ~/.ssh/id_ed25519
identityfile ~/.ssh/id_rsa
stricthostkeychecking yes
";
        let resolved = parse_ssh_g_output("devbox", sample);
        assert_eq!(resolved.user, "alice");
        assert_eq!(resolved.hostname, "203.0.113.10");
        assert_eq!(resolved.port, 2222);
        assert_eq!(resolved.proxy_jump.as_deref(), Some("jump.example.com"));
        assert_eq!(resolved.identity_files.len(), 2);
        assert_eq!(resolved.strict_host_key_checking, "yes");
    }
}
