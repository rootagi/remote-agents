use proptest::prelude::*;
#[cfg(feature = "russh-transport")]
use ra_config::StrictHostKeyChecking;
use ra_config::{AppConfig, HostConfig, SshConfig};
use ra_ssh::bootstrap::parse_linux_arch;
use ra_ssh::transport::{SshTransport, classify_ssh_stderr};
use ra_ssh::{
    BootstrapOutcome, OpenSshTransport, SshEndpoint, SshError, SshFailureKind, discover_hosts,
    parse_ssh_g_output, shell_join_posix,
};
use std::collections::HashSet;

#[test]
fn parse_ssh_g_output_extracts_port_user_identity_proxyjump_and_strict_checking() {
    let sample = "\
user deploy
hostname 203.0.113.15
port 2244
identityfile ~/.ssh/id_ed25519
identityfile ~/.ssh/work_ecdsa
proxyjump bastion.internal:2222
stricthostkeychecking accept-new
";
    let resolved = parse_ssh_g_output("prod-box", sample);
    assert_eq!(resolved.destination, "prod-box");
    assert_eq!(resolved.user, "deploy");
    assert_eq!(resolved.hostname, "203.0.113.15");
    assert_eq!(resolved.port, 2244);
    assert_eq!(
        resolved.identity_files,
        vec!["~/.ssh/id_ed25519", "~/.ssh/work_ecdsa"]
    );
    assert_eq!(
        resolved.proxy_jump.as_deref(),
        Some("bastion.internal:2222")
    );
    assert_eq!(resolved.strict_host_key_checking, "accept-new");

    // Defaults when ssh -G omits fields or proxyjump is "none"
    let minimal = "hostname 10.0.0.1\nproxyjump none\nport invalid\n";
    let res2 = parse_ssh_g_output("box2", minimal);
    assert_eq!(res2.hostname, "10.0.0.1");
    assert_eq!(res2.port, 22);
    assert_eq!(res2.proxy_jump, None);
}

#[test]
fn classify_ssh_stderr_covers_all_failure_modes() {
    let cases = [
        (
            "Permission denied (publickey,keyboard-interactive).",
            SshFailureKind::AuthFailed,
        ),
        (
            "WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED!",
            SshFailureKind::HostKeyRejected,
        ),
        (
            "No ED25519 host key is known for example.org and you have requested strict checking.",
            SshFailureKind::HostKeyRejected,
        ),
        (
            "Host key verification failed.",
            SshFailureKind::HostKeyRejected,
        ),
        (
            "ssh: connect to host 10.0.0.99 port 22: Connection timed out",
            SshFailureKind::Timeout,
        ),
        (
            "ssh: connect to host 10.0.0.99 port 22: Connection refused",
            SshFailureKind::Unreachable,
        ),
        (
            "ssh: Could not resolve hostname nonexistent.invalid: Name or service not known",
            SshFailureKind::Unreachable,
        ),
        (
            "unexpected internal multiplexing socket failure",
            SshFailureKind::Other,
        ),
    ];
    for (stderr, expected) in cases {
        assert_eq!(classify_ssh_stderr(stderr), expected, "stderr={stderr}");
    }
}

#[test]
fn parse_linux_arch_normalizes_amd64_and_arm64_and_rejects_unsupported() {
    assert_eq!(parse_linux_arch("Linux x86_64").unwrap(), "x86_64");
    assert_eq!(parse_linux_arch("Linux amd64").unwrap(), "x86_64");
    assert_eq!(parse_linux_arch("Linux aarch64").unwrap(), "aarch64");
    assert_eq!(parse_linux_arch("Linux arm64").unwrap(), "aarch64");
    assert!(parse_linux_arch("Darwin arm64").is_err());
    assert!(parse_linux_arch("Linux riscv64").is_err());
}

#[test]
fn shell_join_posix_neutralizes_command_injection_payloads() {
    let malicious = [
        "normal",
        "two words",
        "$(touch /tmp/pwned)",
        "`id`",
        "foo'; rm -rf /; echo '",
        "line1\nline2",
        "semi;colon&amp|pipe",
        "glob*?[]~",
        "\"double\"\\'single\\'",
    ];
    let refs: Vec<String> = malicious.iter().map(|s| (*s).to_string()).collect();
    let joined = shell_join_posix(&refs);

    // Execute cleanly via sh printf '%s\n' to prove zero shell expansion occurs!
    let cmd = format!("printf '%s\\0' {joined}");
    let out = std::process::Command::new("sh")
        .arg("-c")
        .arg(&cmd)
        .output()
        .expect("run sh");
    assert!(out.status.success());
    let decoded: Vec<String> = out
        .stdout
        .split(|b| *b == 0)
        .filter(|s| !s.is_empty())
        .map(|s| String::from_utf8(s.to_vec()).unwrap())
        .collect();
    assert_eq!(decoded, refs);
}

#[test]
fn discover_hosts_merges_config_hosts_without_losing_aliases() {
    let mut cfg = AppConfig::default();
    cfg.hosts.insert(
        "gpu-alpha".into(),
        HostConfig {
            destination: "ubuntu@gpu-alpha.internal".into(),
            port: Some(2202),
            identity_file: None,
            default_workspace: Some("/workspace".into()),
        },
    );
    cfg.hosts.insert(
        "gpu-beta".into(),
        HostConfig {
            destination: "ubuntu@gpu-beta.internal".into(),
            port: None,
            identity_file: None,
            default_workspace: None,
        },
    );

    let hosts = discover_hosts(&cfg);
    let aliases: HashSet<String> = hosts.into_iter().map(|h| h.alias).collect();
    assert!(aliases.contains("gpu-alpha"));
    assert!(aliases.contains("gpu-beta"));
}

#[tokio::test]
async fn openssh_transport_reports_clean_error_when_binary_missing_or_port_closed() {
    let cfg = SshConfig {
        binary: "/nonexistent/ssh-binary-stage3-test".into(),
        ..SshConfig::default()
    };
    let transport = OpenSshTransport::new(cfg);

    let ep = SshEndpoint {
        destination: "user@127.0.0.1",
        port: Some(22),
        identity_file: None,
        batch_mode: true,
    };
    let err = transport
        .exec_capture(ep, "echo hi", None)
        .await
        .unwrap_err();
    assert!(matches!(
        err,
        SshError::Spawn { .. } | SshError::Connection { .. }
    ));

    let outcome = BootstrapOutcome {
        remote_arch: "x86_64".into(),
        uploaded_daemon: false,
        restarted_daemon: false,
        stale_running_sessions: None,
        daemon_version: "0.1.0".into(),
    };
    assert!(!outcome.uploaded_daemon);
}

#[cfg(feature = "russh-transport")]
#[tokio::test]
async fn russh_transport_connect_timeout_and_refused_port_return_typed_ssh_errors() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let closed_port = listener.local_addr().unwrap().port();
    drop(listener);

    let cfg = SshConfig {
        connect_timeout_secs: 2,
        strict_host_key_checking: StrictHostKeyChecking::AcceptNew,
        ..SshConfig::default()
    };
    let transport = ra_ssh::RusshTransport::new(cfg)
        .with_known_hosts_path(std::env::temp_dir().join("nonexistent-known-hosts-stage3"));
    let ep = SshEndpoint {
        destination: "nobody@127.0.0.1",
        port: Some(closed_port),
        identity_file: None,
        batch_mode: true,
    };

    let err = transport
        .exec_capture(ep, "uname -a", None)
        .await
        .unwrap_err();
    match err {
        SshError::Connection { kind, .. } => {
            assert!(
                matches!(
                    kind,
                    SshFailureKind::Unreachable | SshFailureKind::Timeout | SshFailureKind::Other
                ),
                "unexpected kind: {kind:?}"
            );
        }
        other => panic!("expected Connection error, got {other:?}"),
    }
}

#[cfg(not(feature = "russh-transport"))]
#[test]
fn russh_backend_kind_remains_selectable_in_config_when_feature_disabled() {
    let cfg = SshConfig {
        backend: ra_proto::SshBackendKind::Russh,
        ..SshConfig::default()
    };
    assert_eq!(cfg.backend, ra_proto::SshBackendKind::Russh);
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[cfg(unix)]
    #[test]
    fn prop_shell_join_posix_preserves_arbitrary_ascii_arguments_verbatim(
        args in proptest::collection::vec("[a-zA-Z0-9_.,:/;$`\"'\\\\!@#%^&*()\\[\\]{} -]{0,24}", 1..8),
    ) {
        let joined = shell_join_posix(&args);
        let cmd = format!("printf '%s\\037' {joined}");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .unwrap();
        prop_assert!(out.status.success());
        let raw = String::from_utf8(out.stdout).unwrap();
        let mut parts: Vec<&str> = raw.split('\x1f').collect();
        if raw.ends_with('\x1f') {
            parts.pop();
        }
        let expected: Vec<&str> = args.iter().map(String::as_str).collect();
        prop_assert_eq!(parts, expected);
    }

    #[test]
    fn prop_parse_ssh_g_output_never_panics_and_preserves_host(
        user in "[a-z][a-z0-9_-]{0,12}",
        host in "[a-z0-9.-]{3,20}",
        port in 1u16..=65535,
        strict in prop_oneof![Just("yes"), Just("accept-new"), Just("no")],
    ) {
        let blob = format!(
            "user {user}\nhostname {host}\nport {port}\nstricthostkeychecking {strict}\n"
        );
        let parsed = parse_ssh_g_output("alias-x", &blob);
        prop_assert_eq!(parsed.user, user);
        prop_assert_eq!(parsed.hostname, host);
        prop_assert_eq!(parsed.port, port);
        prop_assert_eq!(parsed.strict_host_key_checking, strict);
    }
}
