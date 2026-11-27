use proptest::prelude::*;
use ra_config::{AppConfig, HostConfig, SshConfig, StrictHostKeyChecking};
use ra_ssh::bootstrap::parse_linux_arch;
use ra_ssh::transport::{SshTransport, classify_ssh_stderr};
use ra_ssh::{
    OpenSshTransport, SshEndpoint, SshError, SshFailureKind, discover_hosts, parse_ssh_g_output,
    shell_join_posix,
};
use std::collections::HashSet;

#[test]
fn parse_ssh_g_output_handles_ipv6_bracketed_host_multiple_identities_and_uppercase_values() {
    let raw = "\
user ops-admin
hostname 2001:db8::10
port 65000
identityfile ~/.ssh/id_one
identityfile ~/.ssh/id_two
identityfile ~/.ssh/id_three
proxyjump bastion-a,bastion-b
stricthostkeychecking yes
";
    let res = parse_ssh_g_output("ipv6-node", raw);
    assert_eq!(res.user, "ops-admin");
    assert_eq!(res.hostname, "2001:db8::10");
    assert_eq!(res.port, 65000);
    assert_eq!(res.identity_files.len(), 3);
    assert_eq!(res.proxy_jump.as_deref(), Some("bastion-a,bastion-b"));
    assert_eq!(res.strict_host_key_checking, "yes");
}

#[test]
fn discover_hosts_deduplicates_when_same_alias_exists_in_config_toml() {
    let mut cfg = AppConfig::default();
    for i in 0..8 {
        cfg.hosts.insert(
            format!("node-{i:02}"),
            HostConfig {
                destination: format!("ops@10.10.0.{}", i + 1),
                port: Some(2200 + i),
                identity_file: None,
                default_workspace: Some(format!("/srv/app-{i}")),
            },
        );
    }
    let hosts = discover_hosts(&cfg);
    let mut seen = HashSet::new();
    for h in &hosts {
        assert!(seen.insert(h.alias.clone()), "duplicate alias {}", h.alias);
    }
    for i in 0..8 {
        assert!(seen.contains(&format!("node-{i:02}")));
    }
}

#[test]
fn classify_ssh_stderr_recognizes_network_unreachable_dns_and_key_changed_variants() {
    let table = [
        ("No route to host", SshFailureKind::Unreachable),
        ("Network is unreachable", SshFailureKind::Unreachable),
        ("Name or service not known", SshFailureKind::Unreachable),
        ("Operation timed out", SshFailureKind::Timeout),
        ("Connection timed out", SshFailureKind::Timeout),
        (
            "Permission denied (publickey,gssapi-keyex).",
            SshFailureKind::AuthFailed,
        ),
        (
            "Host key for [127.0.0.1]:2222 has changed and you have requested strict checking.",
            SshFailureKind::HostKeyRejected,
        ),
        (
            "StrictHostKeyChecking refused unknown fingerprint",
            SshFailureKind::HostKeyRejected,
        ),
        ("mysterious error 42", SshFailureKind::Other),
    ];
    for (stderr, expected) in table {
        assert_eq!(classify_ssh_stderr(stderr), expected, "{stderr}");
    }
}

#[tokio::test]
async fn openssh_transport_strict_checking_accept_new_option_format_and_error_display() {
    let cfg = SshConfig {
        strict_host_key_checking: StrictHostKeyChecking::AcceptNew,
        binary: "/nonexistent/ssh-binary-stage3".into(),
        ..SshConfig::default()
    };
    assert_eq!(cfg.strict_host_key_checking.as_ssh_arg(), "accept-new");

    let transport = OpenSshTransport::new(cfg);
    let err = transport
        .exec_capture(
            SshEndpoint {
                destination: "user@example.invalid",
                port: Some(2222),
                identity_file: None,
                batch_mode: false,
            },
            "echo test",
            None,
        )
        .await
        .unwrap_err();
    match err {
        SshError::Spawn { bin, .. } => assert!(bin.contains("ssh-binary-stage3")),
        other => panic!("expected Spawn error, got {other:?}"),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_parse_linux_arch_only_accepts_amd64_and_arm64_variants(
        os in prop_oneof![Just("Linux"), Just("Darwin"), Just("FreeBSD")],
        arch in prop_oneof![Just("x86_64"), Just("amd64"), Just("aarch64"), Just("arm64"), Just("i686"), Just("s390x")],
    ) {
        let uname = format!("{os} {arch}");
        let res = parse_linux_arch(&uname);
        let expect_ok = os == "Linux" && matches!(arch, "x86_64" | "amd64" | "aarch64" | "arm64");
        prop_assert_eq!(res.is_ok(), expect_ok);
    }

    #[test]
    fn prop_shell_join_posix_handles_single_quotes_newlines_and_dollar_braces(
        s in "[a-zA-Z0-9_'\"$\\n ;|&()]{1,28}",
    ) {
        let joined = shell_join_posix(std::slice::from_ref(&s));
        let cmd = format!("printf '%s' {joined}");
        let out = std::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .output()
            .unwrap();
        prop_assert!(out.status.success());
        prop_assert_eq!(String::from_utf8(out.stdout).unwrap(), s);
    }
}
