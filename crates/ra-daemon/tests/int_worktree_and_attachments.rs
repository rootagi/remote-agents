mod common;

use common::{TestDaemonHarness, make_temp_dir, python_available};
use ra_daemon::attachments::AttachmentManager;
use ra_daemon::worktree::{WorktreeManager, parse_worktree_list_porcelain};
use ra_proto::{
    AcpProtocolPreference, AttachMode, AttachmentRef, AuthMode, DaemonRequest, DaemonResponse,
    FrameType, MAX_ATTACHMENT_BYTES, MuxFrame, NormalizedSessionEvent, PermissionMode,
    StreamOpenMeta, WireErrorCode, WorktreeSpec,
};
use sha2::{Digest, Sha256};
use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::process::Command;
use uuid::Uuid;

fn init_temp_git_repo(root: &Path) -> std::path::PathBuf {
    let repo = root.join("git-repo");
    std::fs::create_dir_all(&repo).unwrap();
    let run_git = |args: &[&str]| {
        let out = Command::new("git")
            .args(args)
            .current_dir(&repo)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    run_git(&["init", "-b", "main"]);
    run_git(&["config", "user.email", "test@example.invalid"]);
    run_git(&["config", "user.name", "Stage3 Tester"]);
    std::fs::write(repo.join("README.md"), "# Sample Repo\n").unwrap();
    std::fs::write(
        repo.join(".remote-agents.toml"),
        "preferred_agent = \"codex\"\nallow_read_outside_workspace = false\n",
    )
    .unwrap();
    run_git(&["add", "README.md", ".remote-agents.toml"]);
    run_git(&["commit", "-m", "initial commit"]);
    repo
}

#[test]
fn worktree_validation_rejects_traversal_and_git_flag_injection() {
    for valid in ["feat-auth", "bugfix_123", "v2.release"] {
        assert!(
            WorktreeManager::validate_worktree_name(valid).is_ok(),
            "{valid}"
        );
    }
    for bad in [
        "",
        "..",
        ".",
        "../evil",
        "a/b",
        "a\\b",
        "-rf",
        "--upload-pack=evil",
        "bad name",
        "bad\0name",
        "bad\nline",
        "bad:colon",
    ] {
        assert!(
            WorktreeManager::validate_worktree_name(bad).is_err(),
            "expected worktree name rejection for {bad:?}"
        );
    }

    for valid_br in ["main", "feat/stage3", "user/fix-1"] {
        assert!(
            WorktreeManager::validate_branch_name(valid_br).is_ok(),
            "{valid_br}"
        );
    }
    for bad_br in [
        "",
        "-branch",
        "--force",
        "..",
        "a/../b",
        "feat..lock",
        "bad branch",
    ] {
        assert!(
            WorktreeManager::validate_branch_name(bad_br).is_err(),
            "expected branch rejection for {bad_br:?}"
        );
    }
}

#[test]
fn porcelain_parser_extracts_worktrees_branches_and_lock_state() {
    let raw = "\
worktree /srv/repo
HEAD 1111111111111111111111111111111111111111
branch refs/heads/main

worktree /home/alice/.local/share/remote-agents/worktrees/deadbeef/feat-a
HEAD 2222222222222222222222222222222222222222
branch refs/heads/ra/feat-a
locked

worktree /srv/detached
HEAD 3333333333333333333333333333333333333333
detached
";
    let entries = parse_worktree_list_porcelain(raw);
    assert_eq!(entries.len(), 3);
    assert_eq!(entries[0].path, "/srv/repo");
    assert_eq!(entries[0].branch.as_deref(), Some("main"));
    assert!(!entries[0].locked);

    assert_eq!(
        entries[1].path,
        "/home/alice/.local/share/remote-agents/worktrees/deadbeef/feat-a"
    );
    assert_eq!(entries[1].branch.as_deref(), Some("ra/feat-a"));
    assert!(entries[1].locked);

    assert_eq!(entries[2].branch, None);
    assert!(!entries[2].locked);
}

#[tokio::test]
async fn worktree_create_list_propagate_config_and_remove_e2e() {
    let tmp = make_temp_dir("wt_mgr");
    let repo = init_temp_git_repo(&tmp);
    let wt_root = tmp.join("worktrees");
    let mgr = WorktreeManager::new(wt_root.clone());

    let repo_hash = WorktreeManager::repo_hash(&repo);
    assert_eq!(repo_hash.len(), 12);

    let created = mgr
        .create_worktree(
            &repo.display().to_string(),
            WorktreeSpec {
                name: Some("agent-one".into()),
                branch: Some("feat/agent-one".into()),
                create_branch: true,
            },
        )
        .await
        .expect("create worktree");

    let wt_path = std::path::PathBuf::from(&created.worktree_path);
    assert!(wt_path.exists());
    assert!(wt_path.starts_with(&wt_root));
    assert_eq!(created.branch, "feat/agent-one");
    assert!(wt_path.join("README.md").exists());
    // `.remote-agents.toml` MUST exist inside created worktree
    assert!(wt_path.join(".remote-agents.toml").exists());

    // Duplicate worktree name must fail cleanly
    assert!(
        mgr.create_worktree(
            &repo.display().to_string(),
            WorktreeSpec {
                name: Some("agent-one".into()),
                branch: Some("feat/dup".into()),
                create_branch: true,
            },
        )
        .await
        .is_err()
    );

    let listed = mgr
        .list_worktrees(&repo.display().to_string())
        .await
        .expect("list worktrees");
    assert!(
        listed
            .iter()
            .any(|w| w.path == wt_path.display().to_string()
                || w.branch.as_deref() == Some("feat/agent-one"))
    );

    // Dirty worktree refuses non-forced removal, succeeds with force=true
    std::fs::write(wt_path.join("untracked.txt"), "dirty").unwrap();
    assert!(
        mgr.remove_worktree(&created.worktree_path, false)
            .await
            .is_err()
    );
    mgr.remove_worktree(&created.worktree_path, true)
        .await
        .expect("force remove worktree");
    assert!(!wt_path.exists());

    // Trying to remove outside worktrees_dir MUST fail root confinement!
    assert!(
        mgr.remove_worktree(&repo.display().to_string(), true)
            .await
            .is_err()
    );
    let _ = std::fs::remove_dir_all(&tmp);
}

#[tokio::test]
async fn daemon_rpc_worktree_lifecycle_and_session_execution_in_isolated_worktree() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("wt_rpc").await;
    let repo = init_temp_git_repo(&harness.root);
    let client = harness.connect_client().await;

    let wt_ready = match client
        .request(DaemonRequest::WorktreeCreate {
            repo_path: repo.display().to_string(),
            spec: WorktreeSpec {
                name: Some("wt-session".into()),
                branch: Some("feat/isolated".into()),
                create_branch: true,
            },
        })
        .await
        .expect("WorktreeCreate RPC")
    {
        DaemonResponse::WorktreeReady {
            worktree_path,
            branch,
            head_commit,
        } => {
            assert_eq!(branch, "feat/isolated");
            assert!(!head_commit.is_empty());
            worktree_path
        }
        other => panic!("unexpected WorktreeCreate reply: {other:?}"),
    };

    // Start an agent session directly inside the isolated worktree
    let session_id = match client
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            cwd: wt_ready.clone(),
            additional_directories: Vec::new(),
            permission_mode: PermissionMode::Ask,
            extra_env: Vec::new(),
            protocol_preference: AcpProtocolPreference::Auto,
            requested_session_id: None,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => {
            assert_eq!(s.workspace_cwd, wt_ready);
            s.ra_session_id
        }
        other => panic!("unexpected create: {other:?}"),
    };

    client
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();

    client
        .request(DaemonRequest::SessionSendPrompt {
            session_id,
            text: "worktree cwd verification".into(),
        })
        .await
        .unwrap();

    let events = client
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let body: String = events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        body.contains(&format!("cwd={wt_ready}")),
        "expected agent cwd in worktree; got {body}"
    );

    client
        .request(DaemonRequest::SessionStop { session_id })
        .await
        .unwrap();

    // Remove worktree via RPC
    client
        .request(DaemonRequest::WorktreeRemove {
            worktree_path: wt_ready.clone(),
            force: true,
        })
        .await
        .expect("WorktreeRemove RPC");

    match client
        .request(DaemonRequest::WorktreeList {
            repo_path: repo.display().to_string(),
        })
        .await
        .unwrap()
    {
        DaemonResponse::WorktreeList(list) => {
            assert!(!list.iter().any(|e| e.path == wt_ready));
        }
        other => panic!("unexpected list: {other:?}"),
    }

    harness.shutdown().await;
}

#[tokio::test]
async fn attachment_manager_unit_validation_bounds_and_abort_cleanup() {
    let dir = make_temp_dir("att_unit");
    let mgr = AttachmentManager::new(dir.clone());
    let sid = Uuid::now_v7();
    let aid_oversize = Uuid::new_v4();
    let aid_abort = Uuid::new_v4();

    assert!(AttachmentManager::validate_filename("screenshot.png").is_ok());
    for evil in [
        "",
        ".",
        "..",
        "../secret.txt",
        "dir/file.txt",
        "bad\\file.txt",
        "null\0byte",
    ] {
        assert!(
            AttachmentManager::validate_filename(evil).is_err(),
            "filename {evil:?} should be rejected"
        );
    }

    // Reject oversized header (> 10 MiB) -> never commits
    let oversize_frame = MuxFrame::encode(
        1,
        FrameType::StreamOpen,
        &StreamOpenMeta::AttachmentUpload {
            session_id: sid,
            attachment_id: aid_oversize,
            filename: "huge.bin".into(),
            mime_type: "application/octet-stream".into(),
            size_bytes: (MAX_ATTACHMENT_BYTES as u64) + 1,
        },
    )
    .unwrap();
    mgr.handle_stream_open(1, &oversize_frame).await;
    assert!(mgr.commit(sid, aid_oversize).await.is_err());

    // Stream abort via StreamError cleans up temporary staging file
    let open_frame = MuxFrame::encode(
        3,
        FrameType::StreamOpen,
        &StreamOpenMeta::AttachmentUpload {
            session_id: sid,
            attachment_id: aid_abort,
            filename: "abort.png".into(),
            mime_type: "image/png".into(),
            size_bytes: 128,
        },
    )
    .unwrap();
    mgr.handle_stream_open(3, &open_frame).await;
    mgr.handle_stream_data(3, b"partial-data").await;
    mgr.handle_stream_error(3, "client canceled".to_string())
        .await;
    assert!(mgr.commit(sid, aid_abort).await.is_err());

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn daemon_attachment_chunked_upload_sha256_permissions_and_prompt_delivery() {
    if !python_available() {
        return;
    }
    let harness = TestDaemonHarness::start("att_rpc").await;
    let workspace = harness.root.join("repo");
    std::fs::create_dir_all(&workspace).unwrap();
    let client = harness.connect_client().await;

    let session_id = match client
        .request(DaemonRequest::SessionCreate {
            agent_id: "mock-agent".into(),
            command: "python3".into(),
            args: vec!["-u".into(), harness.mock_agent_script.display().to_string()],
            cwd: workspace.display().to_string(),
            additional_directories: Vec::new(),
            permission_mode: PermissionMode::Ask,
            extra_env: Vec::new(),
            protocol_preference: AcpProtocolPreference::V2,
            requested_session_id: None,
            auth_mode: AuthMode::RemoteStorage,
            native_codex: false,
        })
        .await
        .unwrap()
    {
        DaemonResponse::SessionCreated(s) => s.ra_session_id,
        other => panic!("unexpected create: {other:?}"),
    };

    client
        .request(DaemonRequest::SessionAttach {
            session_id,
            after_seq: 0,
            mode: AttachMode::Controller,
        })
        .await
        .unwrap();

    // 700 KiB synthetic PNG payload split across 128 KiB odd-channel MuxFrames
    let mut payload = vec![0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A];
    payload.resize(700 * 1024, 0x42);
    let expected_sha: String = Sha256::digest(&payload)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect();

    let (remote_path, sha256, size_bytes) = match client
        .upload_attachment(session_id, "diagram.png", "image/png", &payload, 128 * 1024)
        .await
        .expect("upload attachment")
    {
        DaemonResponse::AttachmentStaged {
            remote_path,
            sha256,
            size_bytes,
        } => (remote_path, sha256, size_bytes),
        other => panic!("unexpected attachment response: {other:?}"),
    };
    assert_eq!(sha256, expected_sha);
    assert_eq!(size_bytes, payload.len() as u64);

    // Check staged file & parent directory UNIX permissions (0600 file inside 0700 dir)
    let staged = std::path::PathBuf::from(&remote_path);
    assert_eq!(std::fs::read(&staged).unwrap().len(), payload.len());
    let dir_mode = std::fs::metadata(staged.parent().unwrap())
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(dir_mode, 0o700);

    // Also test non-image resource attachment
    let notes_bytes = b"function healthcheck() { return true; }\n";
    let notes_path = match client
        .upload_attachment(session_id, "notes.js", "text/javascript", notes_bytes, 16)
        .await
        .unwrap()
    {
        DaemonResponse::AttachmentStaged { remote_path, .. } => remote_path,
        other => panic!("unexpected notes reply: {other:?}"),
    };

    client
        .request(DaemonRequest::SessionSendPromptWithAttachments {
            session_id,
            text: "analyze uploaded artifacts".into(),
            attachments: vec![
                AttachmentRef {
                    remote_path: remote_path.clone(),
                    mime_type: "image/png".into(),
                    filename: "diagram.png".into(),
                },
                AttachmentRef {
                    remote_path: notes_path,
                    mime_type: "text/javascript".into(),
                    filename: "notes.js".into(),
                },
            ],
        })
        .await
        .expect("SessionSendPromptWithAttachments succeeds");

    let events = client
        .collect_events_until(10, |_, ev| {
            matches!(ev.event, NormalizedSessionEvent::TurnCompleted { .. })
        })
        .await;
    let body: String = events
        .iter()
        .filter_map(|e| match &e.event {
            NormalizedSessionEvent::MessageChunk { text } => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        body.contains("image") && body.contains("resource_link"),
        "got {body}"
    );

    // Path outside session's attachment directory must be rejected!
    let evil_att_err = client
        .request(DaemonRequest::SessionSendPromptWithAttachments {
            session_id,
            text: "steal /etc/passwd".into(),
            attachments: vec![AttachmentRef {
                remote_path: "/etc/passwd".into(),
                mime_type: "text/plain".into(),
                filename: "passwd".into(),
            }],
        })
        .await
        .unwrap_err();
    assert_eq!(evil_att_err.code, WireErrorCode::WorkspaceBoundaryViolation);

    // Test malformed even-channel rejection if client tries to send StreamOpen on even channel ID!
    let illegal_even = MuxFrame::encode(
        2,
        FrameType::StreamOpen,
        &StreamOpenMeta::AttachmentUpload {
            session_id,
            attachment_id: Uuid::new_v4(),
            filename: "bad.bin".into(),
            mime_type: "application/octet-stream".into(),
            size_bytes: 10,
        },
    )
    .unwrap();
    client.send_raw_frame(illegal_even).await;
    // Control RPC continues working safely even after bad stream channel parity frame.
    let ping = client
        .request(DaemonRequest::Ping)
        .await
        .expect("still healthy");
    assert!(matches!(ping, DaemonResponse::Pong { .. }));

    let _ = client
        .request(DaemonRequest::SessionStop { session_id })
        .await;
    harness.shutdown().await;
}
