use ra_config::{AppConfig, HostConfig, SshConfig};
use ra_ssh::bootstrap::{
    BootstrapError, DaemonBootstrapper, find_local_daemon_binary, parse_linux_arch,
};
use ra_ssh::config::{HostSource, discover_hosts, parse_ssh_g_output};
use ra_ssh::transport::{
    SshBridgeProcess, SshCaptureOutput, SshEndpoint, SshError, SshFailureKind, SshTransport,
    classify_ssh_stderr, shell_join_posix,
};
use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use tempfile::tempdir;
use tokio::io::duplex;

struct RecordedCall {
    destination: String,
    command: String,
    stdin_len: Option<usize>,
}

struct MockTransport {
    exec_results: Mutex<VecDeque<Result<SshCaptureOutput, SshError>>>,
    calls: Arc<Mutex<Vec<RecordedCall>>>,
}

impl MockTransport {
    fn new(results: Vec<Result<SshCaptureOutput, SshError>>) -> Self {
        Self {
            exec_results: Mutex::new(results.into()),
            calls: Arc::new(Mutex::new(Vec::new())),
        }
    }
}

impl SshTransport for MockTransport {
    fn exec_capture<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
        stdin_bytes: Option<&'a [u8]>,
    ) -> Pin<Box<dyn Future<Output = Result<SshCaptureOutput, SshError>> + Send + 'a>> {
        self.calls.lock().unwrap().push(RecordedCall {
            destination: endpoint.destination.to_string(),
            command: remote_command.to_string(),
            stdin_len: stdin_bytes.map(|b| b.len()),
        });
        let res = self
            .exec_results
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Ok(SshCaptureOutput {
                    status_code: Some(0),
                    success: true,
                    stdout: Vec::new(),
                    stderr: String::new(),
                })
            });
        Box::pin(async move { res })
    }

    fn spawn_piped<'a>(
        &'a self,
        endpoint: SshEndpoint<'a>,
        remote_command: &'a str,
    ) -> Pin<Box<dyn Future<Output = Result<SshBridgeProcess, SshError>> + Send + 'a>> {
        self.calls.lock().unwrap().push(RecordedCall {
            destination: endpoint.destination.to_string(),
            command: remote_command.to_string(),
            stdin_len: None,
        });
        let (a_tx, a_rx) = duplex(1024);
        Box::pin(async move {
            Ok(SshBridgeProcess {
                child: None,
                stdin: Box::pin(a_tx),
                stdout: Box::pin(a_rx),
                _guard: None,
            })
        })
    }
}

#[test]
fn parses_ssh_g_ipv6_proxyjump_multiple_identities_and_none_sentinels() {
    let raw = "\
hostname 2001:db8::42
user deploy
port 22022
proxyjump none
identityfile none
identityfile ~/.ssh/id_ed25519
identityfile /etc/ssh/deploy_key
stricthostkeychecking accept-new
";
    let parsed = parse_ssh_g_output("prod-v6", raw);
    assert_eq!(parsed.destination, "prod-v6");
    assert_eq!(parsed.hostname, "2001:db8::42");
    assert_eq!(parsed.user, "deploy");
    assert_eq!(parsed.port, 22022);
    assert!(parsed.proxy_jump.is_none());
    assert_eq!(
        parsed.identity_files,
        vec!["~/.ssh/id_ed25519", "/etc/ssh/deploy_key"]
    );
    assert_eq!(parsed.strict_host_key_checking, "accept-new");
}

#[test]
fn parses_ssh_g_ignores_malformed_lines_and_invalid_ports() {
    let raw = "\
broken_line_without_space
port notaport
hostname 10.9.8.7
proxyjump bastion1,bastion2
";
    let parsed = parse_ssh_g_output("alias1", raw);
    assert_eq!(parsed.hostname, "10.9.8.7");
    assert_eq!(parsed.port, 22);
    assert_eq!(parsed.proxy_jump.as_deref(), Some("bastion1,bastion2"));
}

#[test]
fn discovers_hosts_from_config_toml_only_or_merged() {
    let mut cfg = AppConfig::default();
    cfg.hosts.insert(
        "gpu-cluster".into(),
        HostConfig {
            destination: "ml@10.20.30.40".into(),
            port: Some(2222),
            identity_file: None,
            default_workspace: Some("~/train".into()),
        },
    );
    let list = discover_hosts(&cfg);
    let gpu = list.iter().find(|h| h.alias == "gpu-cluster").unwrap();
    assert_eq!(gpu.destination, "ml@10.20.30.40");
    assert_eq!(gpu.port, Some(2222));
    assert!(matches!(
        gpu.source,
        HostSource::RemoteAgentsConfig | HostSource::Both
    ));
}

#[test]
fn classifies_all_openssh_failure_categories() {
    let cases = [
        (
            "Host key verification failed.",
            SshFailureKind::HostKeyRejected,
        ),
        (
            "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!",
            SshFailureKind::HostKeyRejected,
        ),
        (
            "alice@host: Permission denied (publickey,password).",
            SshFailureKind::AuthFailed,
        ),
        ("Authentication failed.", SshFailureKind::AuthFailed),
        (
            "ssh: connect to host 1.2.3.4 port 22: Connection timed out",
            SshFailureKind::Timeout,
        ),
        (
            "ssh: Could not resolve hostname nope.invalid: Name or service not known",
            SshFailureKind::Unreachable,
        ),
        (
            "ssh: connect to host 127.0.0.1 port 2222: Connection refused",
            SshFailureKind::Unreachable,
        ),
        (
            "ssh: connect to host 10.0.0.1 port 22: No route to host",
            SshFailureKind::Unreachable,
        ),
        (
            "kex_exchange_identification: banner read error",
            SshFailureKind::Other,
        ),
    ];
    for (msg, expected) in cases {
        assert_eq!(classify_ssh_stderr(msg), expected, "msg={msg}");
    }
}

#[test]
fn shell_join_posix_safely_escapes_adversarial_shell_metacharacters() {
    let args = vec![
        "cmd".into(),
        "hello world".into(),
        "it's $HOME `whoami` $(id)".into(),
        "a; rm -rf / && echo pwn".into(),
        "".into(),
    ];
    let joined = shell_join_posix(&args);
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(format!("printf '%s\\0' {joined}"))
        .output()
        .unwrap();
    assert!(out.status.success());
    let trimmed = out.stdout.strip_suffix(b"\0").unwrap_or(&out.stdout);
    let decoded: Vec<String> = trimmed
        .split(|&b| b == 0)
        .map(|s| String::from_utf8_lossy(s).into_owned())
        .collect();
    assert_eq!(decoded, args);
}

#[test]
fn parse_linux_arch_supports_x86_64_and_aarch64_aliases() {
    assert_eq!(parse_linux_arch("Linux x86_64").unwrap(), "x86_64");
    assert_eq!(parse_linux_arch("Linux amd64").unwrap(), "x86_64");
    assert_eq!(parse_linux_arch("Linux aarch64").unwrap(), "aarch64");
    assert_eq!(parse_linux_arch("Linux arm64").unwrap(), "aarch64");

    for bad in ["Darwin arm64", "Linux i386", "Windows_NT x86_64", ""] {
        assert!(matches!(
            parse_linux_arch(bad),
            Err(BootstrapError::UnsupportedPlatform(_))
        ));
    }
}

#[tokio::test]
async fn bootstrapper_skips_upload_when_daemon_version_matches() {
    let expected_ver = env!("CARGO_PKG_VERSION");
    let mock = MockTransport::new(vec![
        Ok(SshCaptureOutput {
            status_code: Some(0),
            success: true,
            stdout: format!("Linux x86_64\nremote-agentsd {expected_ver}\n").into_bytes(),
            stderr: String::new(),
        }),
        Ok(SshCaptureOutput {
            status_code: Some(0),
            success: true,
            stdout: Vec::new(),
            stderr: String::new(),
        }),
    ]);

    let boot = DaemonBootstrapper::new(&mock);
    let ep = SshEndpoint {
        destination: "alice@dev",
        port: Some(22),
        identity_file: None,
        batch_mode: true,
    };
    let (outcome, _bridge) = boot.connect_bridge(ep, true).await.unwrap();
    assert_eq!(outcome.remote_arch, "x86_64");
    assert!(!outcome.uploaded_daemon);
    assert_eq!(outcome.daemon_version, expected_ver);

    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls.len(), 3);
    assert!(calls[2].command.contains("stdio-bridge"));
}

#[tokio::test]
async fn bootstrapper_uploads_daemon_via_stdin_with_sha256_check_when_missing() {
    let dir = tempdir().unwrap();
    let fake_bin = dir.path().join("remote-agentsd");
    let bin_bytes = b"#!/bin/sh\necho fake-daemon\n";
    std::fs::write(&fake_bin, bin_bytes).unwrap();
    // Temporarily point REMOTE_AGENTS_DAEMON_BIN to our test binary (restore via scope guard? wait: avoid cross-test env races by checking find_local_daemon_binary directly and running upload if set).
    let mock = MockTransport::new(vec![
        Ok(SshCaptureOutput {
            status_code: Some(0),
            success: true,
            stdout: b"Linux aarch64\nMISSING\n".to_vec(),
            stderr: String::new(),
        }),
        Ok(SshCaptureOutput {
            status_code: Some(0),
            success: true,
            stdout: Vec::new(),
            stderr: String::new(),
        }),
        Ok(SshCaptureOutput {
            status_code: Some(0),
            success: true,
            stdout: Vec::new(),
            stderr: String::new(),
        }),
    ]);

    unsafe {
        std::env::set_var("REMOTE_AGENTS_DAEMON_BIN", &fake_bin);
    }
    let found = find_local_daemon_binary("aarch64");
    assert_eq!(found.as_deref(), Some(fake_bin.as_path()));

    let boot = DaemonBootstrapper::new(&mock);
    let ep = SshEndpoint {
        destination: "alice@armbox",
        port: None,
        identity_file: None,
        batch_mode: false,
    };
    let res = boot.connect_bridge(ep, false).await;
    unsafe {
        std::env::remove_var("REMOTE_AGENTS_DAEMON_BIN");
    }

    let (outcome, _bridge) = res.unwrap();
    assert_eq!(outcome.remote_arch, "aarch64");
    assert!(outcome.uploaded_daemon);

    let calls = mock.calls.lock().unwrap();
    assert_eq!(calls[0].destination, "alice@armbox");
    assert_eq!(calls[1].stdin_len, Some(bin_bytes.len()));
    assert!(calls[1].command.contains("sha256sum"));
}

#[tokio::test]
async fn bootstrapper_propagates_remote_start_failure() {
    let expected_ver = env!("CARGO_PKG_VERSION");
    let mock = MockTransport::new(vec![
        Ok(SshCaptureOutput {
            status_code: Some(0),
            success: true,
            stdout: format!("Linux x86_64\nremote-agentsd {expected_ver}\n").into_bytes(),
            stderr: String::new(),
        }),
        Ok(SshCaptureOutput {
            status_code: Some(1),
            success: false,
            stdout: Vec::new(),
            stderr: "permission denied".into(),
        }),
    ]);
    let boot = DaemonBootstrapper::new(&mock);
    let ep = SshEndpoint {
        destination: "alice@dev",
        port: None,
        identity_file: None,
        batch_mode: true,
    };
    let err = boot.connect_bridge(ep, false).await.err().unwrap();
    assert!(matches!(err, BootstrapError::RemoteInstall(_)));

    let _ = SshConfig::default();
}
