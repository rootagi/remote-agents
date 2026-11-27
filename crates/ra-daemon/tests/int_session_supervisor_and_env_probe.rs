use ra_daemon::auth::{logout_provider, probe_auth_status};
use ra_daemon::installer::install_agent_on_host;
use ra_daemon::supervisor::{
    build_agent_env, inspect_host_env, probe_login_env, resolve_agent_command,
    resolve_command_in_env,
};
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;
use tempfile::TempDir;

fn create_executable(dir: &std::path::Path, name: &str, body: &str) -> std::path::PathBuf {
    let p = dir.join(name);
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).unwrap();
    }
    std::fs::write(&p, body).unwrap();
    let mut perms = std::fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    std::fs::set_permissions(&p, perms).unwrap();
    p
}

#[test]
fn build_agent_env_filters_unallowlisted_secrets_and_applies_extra_overrides() {
    let mut probed = HashMap::new();
    probed.insert("HOME".into(), "/home/alice".into());
    probed.insert("USER".into(), "alice".into());
    probed.insert("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into());
    probed.insert("OPENAI_API_KEY".into(), "sk-allowlisted-key".into());
    probed.insert("SECRET_OTHER_KEY".into(), "must-not-leak".into());
    probed.insert("AWS_SECRET_ACCESS_KEY".into(), "must-not-leak-aws".into());

    let allowlist = vec!["OPENAI_API_KEY".to_string(), "MISSING_KEY".to_string()];
    let extra = vec![
        ("OPENAI_BASE_URL".into(), "http://127.0.0.1:41234".into()),
        ("OPENAI_API_KEY".into(), "ephem-token-override".into()),
    ];

    let env_vec = build_agent_env(&probed, &allowlist, &extra);
    let env_map: HashMap<String, String> = env_vec.into_iter().collect();

    assert_eq!(env_map.get("HOME").map(String::as_str), Some("/home/alice"));
    assert_eq!(
        env_map.get("OPENAI_BASE_URL").map(String::as_str),
        Some("http://127.0.0.1:41234")
    );
    // Extra overrides allowlisted key cleanly (critical for Model B!)
    assert_eq!(
        env_map.get("OPENAI_API_KEY").map(String::as_str),
        Some("ephem-token-override")
    );
    assert!(!env_map.contains_key("SECRET_OTHER_KEY"));
    assert!(!env_map.contains_key("AWS_SECRET_ACCESS_KEY"));
    assert!(!env_map.contains_key("MISSING_KEY"));
}

#[test]
fn resolve_command_and_agent_command_find_executables_in_path_and_user_space() {
    let tmp = TempDir::new().unwrap();
    let bin_dir = tmp.path().join("bin");
    let home_dir = tmp.path().join("home");
    std::fs::create_dir_all(&bin_dir).unwrap();
    std::fs::create_dir_all(&home_dir).unwrap();

    // Non-executable file is ignored by PATH resolution
    let non_exec = bin_dir.join("not-exec");
    std::fs::write(&non_exec, "#!/bin/sh\necho hi\n").unwrap();

    let real_bin = create_executable(&bin_dir, "my-tool", "#!/bin/sh\necho ok\n");
    let agent_local = create_executable(
        &home_dir.join(".local/share/remote-agents/agents/codex"),
        "codex-acp",
        "#!/bin/sh\necho acp\n",
    );
    let agent_npm_bin = create_executable(
        &home_dir.join(".local/share/remote-agents/agents/claude/node_modules/.bin"),
        "claude-agent-acp",
        "#!/bin/sh\necho npm-acp\n",
    );

    let mut env_map = HashMap::new();
    env_map.insert("PATH".into(), bin_dir.display().to_string());
    env_map.insert("HOME".into(), home_dir.display().to_string());

    assert!(resolve_command_in_env("not-exec", &env_map).is_none());
    assert_eq!(
        resolve_command_in_env("my-tool", &env_map).unwrap(),
        real_bin
    );
    assert_eq!(
        resolve_command_in_env(&real_bin.display().to_string(), &env_map).unwrap(),
        real_bin
    );
    assert_eq!(
        resolve_agent_command("codex", "codex-acp", &env_map).unwrap(),
        agent_local
    );
    assert_eq!(
        resolve_agent_command("claude", "claude-agent-acp", &env_map).unwrap(),
        agent_npm_bin
    );
    assert!(resolve_agent_command("gemini", "missing-bin", &env_map).is_none());
}

#[tokio::test]
async fn probe_login_env_respects_skip_flag_and_inspect_host_env_collects_fields() {
    unsafe {
        std::env::set_var("REMOTE_AGENTS_SKIP_ENV_PROBE", "1");
    }
    let probed = probe_login_env().await;
    assert!(probed.contains_key("PATH"));

    let status = inspect_host_env(&probed).await;
    assert!(!status.shell.is_empty());
}

#[tokio::test]
async fn auth_probe_detects_env_and_file_credentials_and_logout_removes_files_without_leaking_keys()
{
    let tmp = TempDir::new().unwrap();
    let home = tmp.path().join("home");
    std::fs::create_dir_all(home.join(".codex")).unwrap();
    let cred_file = home.join(".codex/auth.json");
    let secret_val = "sk-super-secret-env-key-123456";
    std::fs::write(&cred_file, format!(r#"{{"token":"{secret_val}"}}"#)).unwrap();

    let mut env_map = HashMap::new();
    env_map.insert("HOME".into(), home.display().to_string());
    env_map.insert("PATH".into(), "/usr/bin:/bin".into());
    env_map.insert("OPENAI_API_KEY".into(), secret_val.into());

    let res = probe_auth_status(
        "codex",
        "nonexistent-codex-acp",
        &[],
        &["OPENAI_API_KEY".into()],
        &env_map,
    )
    .await;
    assert!(res.authenticated);
    assert!(
        !res.summary.contains(secret_val),
        "raw secret leaked in summary!"
    );
    assert!(res.summary.contains("OPENAI_API_KEY"));

    // Logout removes local user credential file
    let (cleared, msg) = logout_provider("codex", &env_map).await;
    assert!(
        !cred_file.exists(),
        "credential file should have been removed"
    );
    assert!(cleared.iter().any(|p| p.contains("auth.json")));
    assert!(!msg.is_empty());

    // After removing env key too, probe reports unauthenticated
    env_map.remove("OPENAI_API_KEY");
    let res2 = probe_auth_status(
        "codex",
        "nonexistent-codex-acp",
        &[],
        &["OPENAI_API_KEY".into()],
        &env_map,
    )
    .await;
    assert!(!res2.authenticated);
}

#[tokio::test]
async fn installer_handles_existing_path_non_https_rejection_and_local_agent_bin_reuse() {
    let tmp = TempDir::new().unwrap();
    let bin_dir = tmp.path().join("bin");
    let home_dir = tmp.path().join("home");
    create_executable(&bin_dir, "existing-agent", "#!/bin/sh\necho ok\n");

    let mut env_map = HashMap::new();
    env_map.insert("PATH".into(), bin_dir.display().to_string());
    env_map.insert("HOME".into(), home_dir.display().to_string());

    // 1. Existing binary in PATH returns method="existing"
    let r1 = install_agent_on_host("custom", "existing-agent", None, None, None, &env_map).await;
    assert!(r1.installed);
    assert_eq!(r1.method, "existing");

    // 2. Non-HTTPS URL is rejected cleanly
    let r2 = install_agent_on_host(
        "custom",
        "missing-agent",
        None,
        Some("http://insecure.example.org/agent"),
        Some("deadbeef"),
        &env_map,
    )
    .await;
    assert!(!r2.installed);
    assert!(r2.message.contains("HTTPS"));

    // 3. No npm/binary metadata returns installed=false with clear manual hint
    let r3 = install_agent_on_host("custom", "missing-agent", None, None, None, &env_map).await;
    assert!(!r3.installed);
    assert_eq!(r3.method, "manual");

    // 4. Pre-staged ~/.local/share/remote-agents/agents/<id>/<cmd> is reused
    create_executable(
        &home_dir.join(".local/share/remote-agents/agents/custom"),
        "missing-agent",
        "#!/bin/sh\necho staged\n",
    );
    let r4 = install_agent_on_host("custom", "missing-agent", None, None, None, &env_map).await;
    assert!(r4.installed);
    assert_eq!(r4.method, "local-agent-bin");
}
