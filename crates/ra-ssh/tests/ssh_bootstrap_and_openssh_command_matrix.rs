#![cfg(unix)]

use ra_config::{SshConfig, StrictHostKeyChecking};
use ra_ssh::transport::{SshTransport, classify_ssh_stderr};
use ra_ssh::{
    DaemonBootstrapper, OpenSshTransport, SshEndpoint, SshError, SshFailureKind, shell_join_posix,
};
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

fn write_mock_ssh(dir: &std::path::Path, script_body: &str) -> std::path::PathBuf {
    static NEXT_ID: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
    let id = NEXT_ID.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = dir.join(format!("mock-ssh-{id}.tmp"));
    let bin = dir.join(format!("mock-ssh-{id}"));
    std::fs::write(&tmp, script_body).unwrap();
    let mut p = std::fs::metadata(&tmp).unwrap().permissions();
    p.set_mode(0o755);
    std::fs::set_permissions(&tmp, p).unwrap();
    std::fs::rename(&tmp, &bin).unwrap();
    bin
}

#[tokio::test]
async fn openssh_transport_passes_hardened_flags_port_identity_and_captures_output() {
    let tmp = TempDir::new().unwrap();
    let args_log = tmp.path().join("ssh-args.txt");
    let script = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$@\" > \"{}\"\nprintf 'Linux x86_64\\n'\n",
        args_log.display()
    );
    let mock_bin = write_mock_ssh(tmp.path(), &script);

    let cfg = SshConfig {
        binary: mock_bin.display().to_string(),
        connect_timeout_secs: 12,
        server_alive_interval_secs: 20,
        server_alive_count_max: 4,
        strict_host_key_checking: StrictHostKeyChecking::Yes,
        ..SshConfig::default()
    };
    let transport = OpenSshTransport::new(cfg);

    let id_file = tmp.path().join("id_ed25519");
    std::fs::write(&id_file, "FAKE-KEY").unwrap();
    let out = transport
        .exec_capture(
            SshEndpoint {
                destination: "deploy@10.0.0.8",
                port: Some(2222),
                identity_file: Some(id_file.to_str().unwrap()),
                batch_mode: true,
            },
            "uname -s -m",
            None,
        )
        .await
        .expect("capture via mock ssh");

    assert!(out.success);
    assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), "Linux x86_64");

    let recorded = std::fs::read_to_string(&args_log).unwrap();
    assert!(recorded.contains("BatchMode=yes"));
    assert!(recorded.contains("StrictHostKeyChecking=yes"));
    assert!(recorded.contains("ConnectTimeout=12"));
    assert!(recorded.contains("ServerAliveInterval=20"));
    assert!(recorded.contains("ServerAliveCountMax=4"));
    assert!(recorded.contains("2222"));
    assert!(recorded.contains(id_file.to_str().unwrap()));
    assert!(recorded.contains("deploy@10.0.0.8"));
    assert!(recorded.contains("uname -s -m"));
}

#[tokio::test]
async fn openssh_transport_classifies_nonzero_exit_errors_precisely() {
    let tmp = TempDir::new().unwrap();

    for (code, msg, expected_kind) in [
        (
            255,
            "Permission denied (publickey).",
            SshFailureKind::AuthFailed,
        ),
        (
            255,
            "Host key verification failed.",
            SshFailureKind::HostKeyRejected,
        ),
        (
            255,
            "ssh: connect to host 10.1.2.3 port 22: Connection timed out",
            SshFailureKind::Timeout,
        ),
        (
            255,
            "ssh: connect to host 10.1.2.3 port 22: Connection refused",
            SshFailureKind::Unreachable,
        ),
    ] {
        let script = format!("#!/bin/sh\nprintf '%s\\n' \"{msg}\" >&2\nexit {code}\n");
        let bin = write_mock_ssh(tmp.path(), &script);
        let cfg = SshConfig {
            binary: bin.display().to_string(),
            ..SshConfig::default()
        };
        let transport = OpenSshTransport::new(cfg);
        let res = transport
            .exec_capture(
                SshEndpoint {
                    destination: "u@host",
                    port: None,
                    identity_file: None,
                    batch_mode: true,
                },
                "true",
                None,
            )
            .await;
        match res {
            Ok(out) => {
                assert!(!out.success);
                assert_eq!(classify_ssh_stderr(&out.stderr), expected_kind);
            }
            Err(SshError::Connection { kind, .. }) => {
                assert_eq!(kind, expected_kind);
            }
            Err(other) => panic!("unexpected err: {other:?}"),
        }
    }
}

#[tokio::test]
async fn bootstrapper_fails_cleanly_on_unsupported_remote_os_or_missing_local_daemon() {
    let tmp = TempDir::new().unwrap();
    let script = "#!/bin/sh\nprintf 'FreeBSD amd64\\n'\n";
    let bin = write_mock_ssh(tmp.path(), script);
    let cfg = SshConfig {
        binary: bin.display().to_string(),
        ..SshConfig::default()
    };
    let transport = OpenSshTransport::new(cfg);
    let bootstrapper = DaemonBootstrapper::new(&transport);
    let res = bootstrapper
        .connect_bridge(
            SshEndpoint {
                destination: "user@freebsd-box",
                port: Some(22),
                identity_file: None,
                batch_mode: true,
            },
            false,
        )
        .await;
    let err = match res {
        Ok(_) => panic!("expected unsupported FreeBSD error"),
        Err(e) => e,
    };
    assert!(
        err.to_string().contains("FreeBSD") || err.to_string().contains("unsupported"),
        "unexpected err: {err}"
    );

    // shell_join_posix preserves empty strings cleanly via ''
    assert_eq!(shell_join_posix(&["".into(), "a b".into()]), "'' 'a b'");
}
