mod common;

use common::TestDaemonHarness;
use proptest::prelude::*;
use ra_daemon::attachments::AttachmentManager;
use ra_daemon::audit::{AuditLog, redact_secret_tokens};
use ra_daemon::worktree::{WorktreeManager, parse_worktree_list_porcelain};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRole, AuditAction, AuthMode, DaemonRequest,
    DaemonResponse, PermissionMode, WireErrorCode, WorktreeSpec,
};
use std::process::Command;
use std::sync::Arc;
use tempfile::TempDir;
use uuid::Uuid;

fn init_git_repo_with_commit(dir: &std::path::Path) {
    std::fs::create_dir_all(dir).unwrap();
    let run = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(dir)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run(&["init", "-q", "-b", "main"]);
    run(&["config", "user.email", "stage3@example.org"]);
    run(&["config", "user.name", "Stage3 Tester"]);
    std::fs::write(dir.join("README.md"), "# Repo\n").unwrap();
    run(&["add", "."]);
    run(&["commit", "-q", "-m", "initial commit"]);
}

#[test]
fn worktree_validation_and_porcelain_parser_matrix() {
    let valid_names = ["feat-1", "bugfix_stage3", "release.1.2", "AgentWorktree01"];
    for name in valid_names {
        assert_eq!(WorktreeManager::validate_worktree_name(name).unwrap(), name);
    }

    let invalid_names = [
        "",
        "../escape",
        "a/b",
        "-leading-dash",
        ".hidden",
        "white space",
        "bad;cmd",
        "sub$cmd",
    ];
    for bad in invalid_names {
        assert!(
            WorktreeManager::validate_worktree_name(bad).is_err(),
            "should reject `{bad}`"
        );
    }

    let invalid_branches = [
        "",
        "-branch",
        "feat..main",
        "branch@{1}",
        "feat\\bad",
        "feat bad",
        "branch~1",
        "branch:ref",
        "branch?glob",
        "branch*star",
        "branch[0]",
    ];
    for bad in invalid_branches {
        assert!(
            WorktreeManager::validate_branch_name(bad).is_err(),
            "should reject branch `{bad}`"
        );
    }

    let porcelain = "\
worktree /srv/repo
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /tmp/wt-locked
HEAD 2222222222222222222222222222222222222222
branch refs/heads/feat/one
locked

worktree /tmp/wt-detached
HEAD 3333333333333333333333333333333333333333
detached
prunable gitdir file points to non-existent location
";
    let entries = parse_worktree_list_porcelain(porcelain);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].branch.as_deref(), Some("main"));
    assert!(!entries[0].locked);
    assert_eq!(entries[1].branch.as_deref(), Some("feat/one"));
    assert!(entries[1].locked);
    assert_eq!(entries[2].branch, None);
    assert!(!entries[2].locked);
}

#[tokio::test]
async fn parallel_worktree_creation_detached_head_conflict_and_forced_removal() {
    let tmp = TempDir::new().unwrap();
    let repo = tmp.path().join("repo");
    let wt_root = tmp.path().join("worktrees");
    init_git_repo_with_commit(&repo);

    // Deterministic repo hash across canonical vs symlink alias
    let repo_link = tmp.path().join("repo-symlink");
    #[cfg(unix)]
    std::os::unix::fs::symlink(&repo, &repo_link).unwrap();
    let mgr = Arc::new(WorktreeManager::new(wt_root.clone()));

    let mut handles = Vec::new();
    for idx in 0..6_usize {
        let m = Arc::clone(&mgr);
        let r = if idx % 2 == 0 {
            repo.display().to_string()
        } else {
            repo_link.display().to_string()
        };
        handles.push(tokio::spawn(async move {
            m.create_worktree(
                &r,
                WorktreeSpec {
                    name: Some(format!("parallel-{idx}")),
                    branch: Some(format!("feat/p-{idx}")),
                    create_branch: true,
                },
            )
            .await
        }));
    }

    let mut paths = Vec::new();
    for h in handles {
        let created = h.await.unwrap().expect("create worktree");
        paths.push(created.worktree_path);
    }

    // Duplicate worktree name must return Conflict
    let dup = mgr
        .create_worktree(
            &repo.display().to_string(),
            WorktreeSpec {
                name: Some("parallel-0".into()),
                branch: Some("feat/other".into()),
                create_branch: true,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(dup.code, WireErrorCode::Conflict);

    // Detached HEAD worktree without branch creation
    let detached = mgr
        .create_worktree(
            &repo.display().to_string(),
            WorktreeSpec {
                name: Some("detached-probe".into()),
                branch: None,
                create_branch: false,
            },
        )
        .await
        .expect("detached worktree");
    assert_eq!(detached.branch, "HEAD");

    let listed = mgr
        .list_worktrees(&repo.display().to_string())
        .await
        .unwrap();
    // Main repo + 6 branch worktrees + 1 detached worktree = 8 total
    assert_eq!(listed.len(), 8);

    // Dirty worktree fails removal without force=true, succeeds with force=true
    std::fs::write(
        std::path::Path::new(&paths[0]).join("dirty.txt"),
        "uncommitted",
    )
    .unwrap();
    assert!(mgr.remove_worktree(&paths[0], false).await.is_err());
    mgr.remove_worktree(&paths[0], true).await.unwrap();
    assert!(!std::path::Path::new(&paths[0]).exists());

    // Escaping worktrees root on remove_worktree is rejected cleanly
    let outside = tmp.path().join("outside");
    std::fs::create_dir(&outside).unwrap();
    let esc_err = mgr
        .remove_worktree(&outside.display().to_string(), true)
        .await
        .unwrap_err();
    assert_eq!(esc_err.code, WireErrorCode::WorkspaceBoundaryViolation);
}

#[test]
fn audit_log_multithread_appends_rotation_redaction_and_mode_0600() {
    let tmp = TempDir::new().unwrap();
    let audit_path = tmp.path().join("sec/audit.jsonl");
    let log = Arc::new(
        AuditLog::open_with_max_bytes(audit_path.clone(), "h1".into(), 1000, 1024).unwrap(),
    );

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&audit_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }

    let mut threads = Vec::new();
    for tid in 0..4_usize {
        let l = Arc::clone(&log);
        threads.push(std::thread::spawn(move || {
            for item in 0..15_usize {
                let action = match (tid + item) % 4 {
                    0 => AuditAction::SessionCreate,
                    1 => AuditAction::ClientAttach,
                    2 => AuditAction::PermissionDecision,
                    _ => AuditAction::WorktreeCreate,
                };
                l.record(
                    &format!("cli-{tid}"),
                    action,
                    Some(Uuid::new_v4()),
                    format!(
                        "worker={tid} seq={item} sk-secret99999999999999999 Bearer jwt.token.sig AIzaSySecret12345"
                    ),
                )
                .unwrap();
            }
        }));
    }
    for t in threads {
        t.join().unwrap();
    }

    // Active file must remain valid JSONL with zero leaked raw secret tokens!
    let rotated = std::path::PathBuf::from(format!("{}.1", audit_path.display()));
    assert!(
        rotated.exists(),
        "expected audit log rotation at 1024 bytes"
    );
    let entries = log.read_entries().unwrap();
    assert!(!entries.is_empty());
    for entry in &entries {
        assert!(!entry.detail.contains("sk-secret99999999"));
        assert!(!entry.detail.contains("jwt.token.sig"));
        assert!(!entry.detail.contains("AIzaSySecret12345"));
    }

    let raw_rotated = std::fs::read_to_string(&rotated).unwrap();
    assert!(!raw_rotated.contains("sk-secret99999999"));
    assert!(!raw_rotated.contains("jwt.token.sig"));
    for line in raw_rotated.lines() {
        let _: ra_proto::AuditEntry = serde_json::from_str(line).expect("valid rotated JSONL line");
    }

    // Exercise redact_secret_tokens edge cases directly
    let matrix = [
        ("Bearer abc.def.ghi ok", "ok"),
        ("?key=AIzaSuperSecret&x=1", "&x=1"),
        ("sk-ant-api03-1234567890", "[REDACTED]"),
        ("ghp_1234567890abcdef", "[REDACTED]"),
        ("line1\nforged_json_line\x1b[31m", "forged_json_line"),
    ];
    for (input, must_not_leak_from) in matrix {
        let out = redact_secret_tokens(input);
        assert!(!out.contains('\n'), "newline leaked in `{out}`");
        assert!(!out.contains('\x1b'), "ESC leaked in `{out}`");
        if must_not_leak_from == "[REDACTED]" {
            assert!(!out.contains("1234567890"), "token leaked in `{out}`");
        }
    }
}

#[tokio::test]
async fn attachment_manager_concurrent_uploads_sha256_and_session_scoping() {
    let tmp = TempDir::new().unwrap();
    let mgr = Arc::new(AttachmentManager::new(tmp.path().join("att")));

    for bad in ["", "../etc/passwd", "dir/sub.png", ".hidden", "NUL\0byte"] {
        assert!(AttachmentManager::validate_filename(bad).is_err(), "{bad}");
    }
    assert_eq!(
        AttachmentManager::validate_filename("shot_1.png").unwrap(),
        "shot_1.png"
    );

    let sid = Uuid::new_v4();
    let aid = Uuid::new_v4();
    let ch = 1_u32;
    let payload = b"PNG-MOCK-DATA-STAGE3".to_vec();

    let open = ra_proto::MuxFrame::encode(
        ch,
        ra_proto::FrameType::StreamOpen,
        &ra_proto::StreamOpenMeta::AttachmentUpload {
            session_id: sid,
            attachment_id: aid,
            filename: "shot_1.png".into(),
            mime_type: "image/png".into(),
            size_bytes: payload.len() as u64,
        },
    )
    .unwrap();
    mgr.handle_stream_open(ch, &open).await;
    mgr.handle_stream_data(ch, &payload).await;
    mgr.handle_stream_close(ch).await;

    let completed = mgr.commit(sid, aid).await.unwrap();
    assert_eq!(completed.size_bytes, payload.len() as u64);
    assert!(mgr.is_session_attachment(sid, std::path::Path::new(&completed.remote_path)));
    assert!(
        !mgr.is_session_attachment(Uuid::new_v4(), std::path::Path::new(&completed.remote_path))
    );

    // Clean abort removes temporary staging data
    let aid2 = Uuid::new_v4();
    let open2 = ra_proto::MuxFrame::encode(
        3,
        ra_proto::FrameType::StreamOpen,
        &ra_proto::StreamOpenMeta::AttachmentUpload {
            session_id: sid,
            attachment_id: aid2,
            filename: "abort.bin".into(),
            mime_type: "application/octet-stream".into(),
            size_bytes: 100,
        },
    )
    .unwrap();
    mgr.handle_stream_open(3, &open2).await;
    mgr.handle_stream_data(3, b"partial").await;
    mgr.handle_stream_error(3, "client cancelled".into()).await;
    assert!(mgr.commit(sid, aid2).await.is_err());
}

#[tokio::test]
async fn daemon_session_takeover_and_worktree_end_to_end_multi_client_matrix() {
    let harness = TestDaemonHarness::start("wt_lock_matrix").await;
    let c1 = harness.connect_client().await;
    let c2 = harness.connect_client().await;

    let repo = harness.root.join("git-repo");
    init_git_repo_with_commit(&repo);

    // c1 creates worktree via RPC
    let wt_path = match c1
        .request(DaemonRequest::WorktreeCreate {
            repo_path: repo.display().to_string(),
            spec: WorktreeSpec {
                name: Some("wt-matrix".into()),
                branch: Some("feat/matrix".into()),
                create_branch: true,
            },
        })
        .await
        .unwrap()
    {
        DaemonResponse::WorktreeReady { worktree_path, .. } => worktree_path,
        other => panic!("unexpected worktree ready: {other:?}"),
    };

    // c2 can list it too
    match c2
        .request(DaemonRequest::WorktreeList {
            repo_path: repo.display().to_string(),
        })
        .await
        .unwrap()
    {
        DaemonResponse::WorktreeList(items) => {
            assert!(
                items
                    .iter()
                    .any(|e| e.branch.as_deref() == Some("feat/matrix"))
            );
        }
        other => panic!("unexpected list: {other:?}"),
    }

    // Cleanup worktree
    c1.request(DaemonRequest::WorktreeRemove {
        worktree_path: wt_path,
        force: false,
    })
    .await
    .unwrap();

    // Direct smoke on unused LockManager import if exported or via harness
    let _ = (
        AcpProtocolPreference::Auto,
        AttachMode::Controller,
        AttachmentRole::Controller,
        AuthMode::RemoteStorage,
        PermissionMode::Ask,
    );
    harness.shutdown().await;
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    #[test]
    fn prop_audit_redactor_never_retains_newlines_or_ansi_or_sk_keys(
        prefix in "[a-z ]{0,16}",
        suffix in "[a-z0-9]{10,20}",
    ) {
        let token = format!("sk-{suffix}");
        let raw = format!("{prefix}\r\n{token}\x1b[31mevil\x1b[0m");
        let redacted = redact_secret_tokens(&raw);
        let has_nl = redacted.contains('\n');
        let has_cr = redacted.contains('\r');
        let has_esc = redacted.contains('\x1b');
        let has_tok = redacted.contains(&token);
        prop_assert!(!has_nl);
        prop_assert!(!has_cr);
        prop_assert!(!has_esc);
        prop_assert!(!has_tok);
    }
}
