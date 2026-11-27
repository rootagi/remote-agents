use assert_cmd::Command;
use predicates::prelude::*;
use std::collections::HashSet;
use tempfile::TempDir;

fn cli_cmd(home: &TempDir) -> Command {
    let mut cmd = Command::cargo_bin("remote-agents").expect("remote-agents bin");
    cmd.env("HOME", home.path())
        .env("XDG_CONFIG_HOME", home.path().join(".config"))
        .env("XDG_STATE_HOME", home.path().join(".local/state"))
        .env("XDG_DATA_HOME", home.path().join(".local/share"))
        .env("SSH_AUTH_SOCK", "")
        .env("REMOTE_AGENTS_SKIP_ENV_PROBE", "1");
    cmd
}

#[test]
fn cli_full_offline_workflow_host_add_remove_agent_select_status_and_disconnect() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join("ra.toml");
    let cfg_str = cfg.to_str().unwrap();

    // 1. Install initializes local config cleanly without panicking
    cli_cmd(&home)
        .args(["--config", cfg_str, "install"])
        .assert()
        .success();
    assert!(cfg.exists());

    // 2. Host add persists alias, port, identity, and default workspace
    cli_cmd(&home)
        .args([
            "--config",
            cfg_str,
            "host",
            "add",
            "stage3-box",
            "deploy@10.99.0.1",
            "--port",
            "2222",
            "--identity",
            "~/.ssh/id_stage3",
            "--workspace",
            "/srv/stage3",
        ])
        .assert()
        .success();

    // 3. Hosts JSON lists the configured host
    let hosts_out = cli_cmd(&home)
        .args(["--config", cfg_str, "--json", "hosts"])
        .output()
        .unwrap();
    assert!(hosts_out.status.success());
    let hosts_json: serde_json::Value = serde_json::from_slice(&hosts_out.stdout).unwrap();
    let arr = hosts_json.as_array().unwrap();
    assert!(arr.iter().any(|h| h["alias"] == "stage3-box"));

    // 4. Select active default agent via `agent codex`
    cli_cmd(&home)
        .args(["--config", cfg_str, "agent", "codex"])
        .assert()
        .success();

    // 5. List built-in agents in both plain and JSON modes
    let agents_out = cli_cmd(&home)
        .args(["--config", cfg_str, "--json", "agents"])
        .output()
        .unwrap();
    assert!(agents_out.status.success());
    let agents_json: serde_json::Value = serde_json::from_slice(&agents_out.stdout).unwrap();
    let ids: HashSet<&str> = agents_json
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|a| a["id"].as_str())
        .collect();
    for required in ["antigravity", "claude", "codex", "gemini", "opencode"] {
        assert!(ids.contains(required), "missing {required}");
    }

    cli_cmd(&home)
        .args(["--config", cfg_str, "agent", "--list"])
        .assert()
        .success()
        .stdout(predicate::str::contains("codex"))
        .stdout(predicate::str::contains("claude"));

    // 6. Local `status --json` works offline before any SSH connection
    let status_out = cli_cmd(&home)
        .args(["--config", cfg_str, "--json", "status"])
        .output()
        .unwrap();
    assert!(status_out.status.success());
    let st: serde_json::Value = serde_json::from_slice(&status_out.stdout).unwrap();
    assert!(st.is_object());

    // 7. Disconnect succeeds cleanly even with no active host context
    cli_cmd(&home)
        .args(["--config", cfg_str, "disconnect"])
        .assert()
        .success();

    // 8. Host remove deletes alias cleanly
    cli_cmd(&home)
        .args(["--config", cfg_str, "host", "remove", "stage3-box"])
        .assert()
        .success();

    let after_rm = cli_cmd(&home)
        .args(["--config", cfg_str, "--json", "hosts"])
        .output()
        .unwrap();
    assert!(after_rm.status.success());
    let after_json: serde_json::Value = serde_json::from_slice(&after_rm.stdout).unwrap();
    assert!(
        !after_json
            .as_array()
            .unwrap()
            .iter()
            .any(|h| h["alias"] == "stage3-box")
    );
}

#[test]
fn cli_secret_status_and_doctor_json_work_with_isolated_xdg_paths() {
    let home = TempDir::new().unwrap();
    let cfg = home.path().join("ra.toml");
    let cfg_str = cfg.to_str().unwrap();

    cli_cmd(&home)
        .args(["--config", cfg_str, "--json", "doctor"])
        .assert()
        .success()
        .stdout(predicate::str::contains("ssh_binary"))
        .stdout(predicate::str::contains("discovered_hosts"))
        .stdout(predicate::str::contains("agent_checks"));

    // Selecting unknown agent fails with non-zero exit code 2
    cli_cmd(&home)
        .args(["--config", cfg_str, "agent", "definitely-unknown-agent"])
        .assert()
        .code(2);

    // Calling start with missing host context fails with non-zero exit code 2
    cli_cmd(&home)
        .args(["--config", cfg_str, "start"])
        .assert()
        .code(2);

    // Selecting workspace before host context is configured fails with exit code 2
    cli_cmd(&home)
        .args(["--config", cfg_str, "workspace", "/tmp"])
        .assert()
        .code(2);
}

#[test]
fn cli_parses_ssh_config_aliases_cleanly_in_hosts_command() {
    let home = TempDir::new().unwrap();
    let ssh_dir = home.path().join(".ssh");
    std::fs::create_dir_all(&ssh_dir).unwrap();
    std::fs::write(
        ssh_dir.join("config"),
        "\
Host build-box
    HostName 198.51.100.10
    User builder
    Port 2200

Host *
    ServerAliveInterval 15
",
    )
    .unwrap();

    let cfg = home.path().join("ra.toml");
    let out = cli_cmd(&home)
        .args(["--config", cfg.to_str().unwrap(), "--json", "hosts"])
        .output()
        .unwrap();
    assert!(out.status.success());
    let parsed: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    let arr = parsed.as_array().unwrap();
    assert!(arr.iter().any(|h| h["alias"] == "build-box"));
    assert!(!arr.iter().any(|h| h["alias"] == "*"));
}
