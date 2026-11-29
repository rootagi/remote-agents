use proptest::prelude::*;
use ra_ssh::bootstrap::parse_linux_arch;
use ra_ssh::config::parse_ssh_g_output;
use ra_ssh::transport::{SshFailureKind, classify_ssh_stderr, shell_join_posix};

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn prop_ssh_g_parser_is_order_independent_for_single_directives(
        hostname in "[a-z0-9.-]{3,24}",
        user in "[a-z_][a-z0-9_-]{1,16}",
        port in 1u16..65535,
        jump in proptest::option::of("[a-z0-9.-]{3,20}"),
        reverse in any::<bool>(),
    ) {
        let mut lines = [
            format!("hostname {hostname}"),
            format!("user {user}"),
            format!("port {port}"),
            format!(
                "proxyjump {}",
                jump.as_deref().unwrap_or("none")
            ),
            "stricthostkeychecking yes".to_string(),
        ];
        if reverse {
            lines.reverse();
        }
        let raw = lines.join("\n");
        let parsed = parse_ssh_g_output("target-alias", &raw);
        prop_assert_eq!(parsed.destination, "target-alias");
        prop_assert_eq!(parsed.hostname, hostname);
        prop_assert_eq!(parsed.user, user);
        prop_assert_eq!(parsed.port, port);
        prop_assert_eq!(parsed.proxy_jump, jump);
        prop_assert_eq!(parsed.strict_host_key_checking, "yes");
    }

    #[cfg(unix)]
    #[test]
    fn prop_shell_join_posix_executes_without_injection_under_sh(
        args in proptest::collection::vec("[^\x00]{1,24}", 1..8),
    ) {
        let joined = shell_join_posix(&args);
        let cmd = format!("printf '%s\\n' {joined}");
        // Single-quote count must always be even outside quoted pairs; more directly, verify exact line count/round-trip for non-newline strings.
        if args.iter().all(|a| !a.contains('\n')) {
            let out = std::process::Command::new("sh")
                .arg("-c")
                .arg(&cmd)
                .output()
                .unwrap();
            prop_assert!(out.status.success());
            let stdout = String::from_utf8_lossy(&out.stdout);
            let got: Vec<&str> = stdout.strip_suffix('\n').unwrap_or(&stdout).split('\n').collect();
            prop_assert_eq!(got.len(), args.len());
            for (g, a) in got.iter().zip(args.iter()) {
                prop_assert_eq!(*g, a.as_str());
            }
        }
    }

    #[test]
    fn prop_classify_ssh_stderr_case_insensitive_for_known_patterns(
        prefix in "[a-z0-9: ]{0,16}",
        suffix in "[a-z0-9. ]{0,16}",
        kind_idx in 0u8..4,
    ) {
        let (needle, expected) = match kind_idx {
            0 => ("HOST KEY VERIFICATION FAILED", SshFailureKind::HostKeyRejected),
            1 => ("Permission Denied (publickey)", SshFailureKind::AuthFailed),
            2 => ("Connection Timed Out", SshFailureKind::Timeout),
            _ => ("Connection Refused", SshFailureKind::Unreachable),
        };
        let msg = format!("{prefix} {needle} {suffix}");
        prop_assert_eq!(classify_ssh_stderr(&msg), expected);
    }

    #[test]
    fn prop_arbitrary_ssh_g_lines_never_panic(raw in ".*") {
        let parsed = parse_ssh_g_output("fuzz", &raw);
        prop_assert_eq!(parsed.destination, "fuzz");
        prop_assert!(!parsed.user.is_empty());
        prop_assert!(!parsed.strict_host_key_checking.is_empty());
    }

    #[test]
    fn prop_parse_linux_arch_only_accepts_64bit_linux(os in "[A-Za-z0-9_]{1,12}", arch in "[A-Za-z0-9_]{1,12}") {
        let input = format!("{os} {arch}");
        let res = parse_linux_arch(&input);
        if os == "Linux" && matches!(arch.as_str(), "x86_64" | "amd64" | "aarch64" | "arm64") {
            prop_assert!(res.is_ok());
        } else {
            prop_assert!(res.is_err());
        }
    }
}
