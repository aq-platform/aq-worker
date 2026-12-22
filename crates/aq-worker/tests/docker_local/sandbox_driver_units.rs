//! Unit checks of the node driver’s public pieces.

use aq_handoff_note::Secrets;
use aq_worker::backend::docker_local::{DockerLocalConfig, tar::TreeEntry};
use aq_worker::sandbox_driver::{
    CHANNEL_NOTE, DriverConfig, RUNNER_NOTE, channel_ready, input_entries, run, token_leak,
};
use std::io::Write;

/// MS1 review S3a: the token file is read and removed before anything that
/// can fail, even when the driver config itself is unreadable.
#[tokio::test]
async fn token_file_is_removed_even_when_the_driver_config_is_bad() {
    use std::os::unix::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("driver.json");
    let token = dir.path().join("token");
    for (path, data) in [
        (&config, &b"{not a config"[..]),
        (&token, b"fixture-login-0123456789"),
    ] {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .unwrap()
            .write_all(data)
            .unwrap();
    }
    assert!(run(&config).await.is_err());
    assert!(!token.exists(), "the leased token must not stay on disk");
}

/// 0006 §5.4/§8: no channel socket, no launch; the env names the socket;
/// an `aqa_` credential anywhere that leaves the sandbox is a leak.
#[test]
fn channel_is_required_named_in_env_and_its_credential_guarded() {
    let root = tempfile::tempdir().unwrap();
    let mut config: DriverConfig = serde_json::from_value(serde_json::json!({
        "docker_local": DockerLocalConfig::new("/run/x.sock".into()),
        "template": format!("sha256:{}", "a".repeat(64)),
        "owner": {"node_id": uuid::Uuid::from_u128(1), "boot_id": uuid::Uuid::from_u128(2),
            "attempt_id": uuid::Uuid::from_u128(3)},
        "hard_deadline_ms": 1, "resources": {"cpu_millis": 1000, "memory_bytes": 1u64 << 30, "pids": 64},
        "workspace": "/w", "token_file": "/t", "executable": "/e", "arguments": [], "environment": {},
        "settings_json": "{}", "result_dir": null, "max_workspace_bytes": 1, "agent_channel": true,
    }))
    .unwrap();
    let error = channel_ready(&config).unwrap_err().to_string();
    assert!(error.starts_with("agent_channel_unavailable"), "{error}");
    config.docker_local.channel_root = Some(root.path().into());
    let dir = root.path().join(uuid::Uuid::from_u128(3).to_string());
    std::fs::create_dir(&dir).unwrap();
    assert!(
        channel_ready(&config).is_err(),
        "a directory without a socket"
    );
    let _socket = std::os::unix::net::UnixListener::bind(dir.join("aq.sock")).unwrap();
    channel_ready(&config).unwrap();
    config.environment = [("PATH".into(), "/usr/bin:/bin".into())].into();
    let inputs = input_entries(&config, b"p").unwrap();
    let text = |name: &str| match inputs.iter().find(|e| e.path() == name) {
        Some(TreeEntry::File { data, .. }) => String::from_utf8(data.clone()).unwrap(),
        _ => panic!("{name}"),
    };
    let env = "PATH=/opt/aq/bin:/usr/bin:/bin\nAQ_CHANNEL=unix:/aq/channel/aq.sock\n";
    assert_eq!(text("env"), env);

    // Every docker-local harness gets only the node-owned result protocol.
    let task = "Keep this task text.\n";
    // Renderers may omit the module's final newline.
    let startup = format!("{task}{}", aq_agent_result_local::STARTUP_TEXT.trim_end());
    for harness in [
        aq_worker::sandbox_driver::DriverHarness::OpenCode,
        aq_worker::sandbox_driver::DriverHarness::Codex,
        aq_worker::sandbox_driver::DriverHarness::Claude,
        aq_worker::sandbox_driver::DriverHarness::Antigravity,
    ] {
        let mut candidate = config.clone();
        candidate.harness = harness;
        let inputs = input_entries(&candidate, startup.as_bytes()).unwrap();
        let file = |name: &str| match inputs.iter().find(|e| e.path() == name).unwrap() {
            TreeEntry::File { data, .. } => std::str::from_utf8(data).unwrap(),
            _ => panic!("not a file"),
        };
        assert!(file("prompt").starts_with(task));
        assert!(!file("prompt").contains("$AQ_AGENT_RESULT_DIR/submissions/request.json"));
        assert!(!file("prompt").contains("result submit --request-file"));
        assert!(file("prompt").contains(RUNNER_NOTE));
        assert!(!file("env").contains("AQ_AGENT_RESULT_"));
        for name in ["AQ_AGENT_RESULT_DIR", "AQ_AGENT_RESULT_COMMAND"] {
            candidate
                .environment
                .insert(name.into(), "/aq/work/result".into());
            assert!(input_entries(&candidate, startup.as_bytes()).is_err());
            candidate.environment.remove(name);
        }
    }

    let prompt = text("prompt");
    let channel_notes = [CHANNEL_NOTE, aq_handoff_note::harness::SUSPENSION_NOTE].concat();
    assert!(prompt.ends_with(&channel_notes));
    // The capture method follows the runner note; the closing-line rule is unchanged.
    let runner_capture = [RUNNER_NOTE, aq_handoff_note::harness::CAPTURE_NOTE].concat();
    assert_eq!(prompt.matches(&runner_capture).count(), 1);
    assert!(
        RUNNER_NOTE.contains("End with exactly one line: Changes: ...; Checks: exact commands")
    );
    let credential = format!("aqa_{}", "Q".repeat(43));
    let file = |data: &str| TreeEntry::File {
        path: "f".into(),
        mode: 0o644,
        data: data.into(),
    };
    let token = &Secrets::new(b"fixture-login-0123456789abcdef", None);
    assert!(token_leak(&[file(&credential)], b"", token).is_some());
    assert!(token_leak(&[], credential.as_bytes(), token).is_some());
    assert!(token_leak(&[file("starts_with(\"aqa_\")")], b"", token).is_none());
    // A shape the base tree already held (a fixture in the repository) is no leak.
    let kept = &Secrets::new(b"fixture-login-0123456789abcdef", [credential.as_bytes()]);
    assert!(token_leak(&[file(&credential)], credential.as_bytes(), kept).is_none());
    assert!(token_leak(&[file(&format!("{credential}x"))], b"", kept).is_some());
    // A variable that would replace the subscription login is refused.
    config.environment = [("ANTHROPIC_API_KEY".into(), "x".into())].into();
    assert!(input_entries(&config, b"p").is_err(), "API key env refused");
}

/// Spec 0016 §3 (W3): conflicts that merging main left go into the agent's task context.
#[test]
fn workspace_startup_names_checkout_provenance_and_resources_for_both_harnesses() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worktree");
    let repository = uuid::Uuid::from_u128(7);
    let mut worktree = aq_node_git::Worktree {
        attempt: uuid::Uuid::from_u128(3),
        repository: dir.path().join("repo.git"),
        path: path.clone(),
        grant: aq_node_git::Grant {
            endpoint: format!("/v1/git/{repository}"),
            repository_id: repository,
            base: "a".repeat(40),
            task_ref: "refs/heads/aq/t".into(),
            lease: Some("b".repeat(40)),
            update_from_main: true,
            allow_merge: false,
            optional_history: false,
            branches: Default::default(),
        },
        start: "b".repeat(40),
        synced: aq_node_git::Synced::Fetched,
        conflicts: vec!["src/a.rs".into()],
        prepared: None,
        main: None,
        fetched: Default::default(),
    };
    let record = path.with_extension("grant.json");
    std::fs::write(&record, serde_json::to_vec(&worktree).unwrap()).unwrap();
    let mut config: DriverConfig = serde_json::from_value(serde_json::json!({
        "docker_local": DockerLocalConfig::new("/run/x.sock".into()),
        "template": format!("sha256:{}", "a".repeat(64)),
        "owner": {"node_id": uuid::Uuid::from_u128(1), "boot_id": uuid::Uuid::from_u128(2),
            "attempt_id": uuid::Uuid::from_u128(3)},
        "hard_deadline_ms": 1, "resources": {"cpu_millis": 1000, "memory_bytes": 1u64 << 30, "pids": 64},
        "workspace": "/w", "token_file": "/t", "executable": "/e", "arguments": [], "environment": {},
        "settings_json": "{}", "result_dir": null, "max_workspace_bytes": 1,
    }))
    .unwrap();
    let prompt = |config: &DriverConfig| match input_entries(config, b"p")
        .unwrap()
        .into_iter()
        .find(|e| e.path() == "prompt")
    {
        Some(TreeEntry::File { data, .. }) => String::from_utf8(data).unwrap(),
        _ => panic!("prompt"),
    };
    assert!(!prompt(&config).contains("conflict markers"));
    config.workspace = path.clone();
    assert!(prompt(&config).contains("conflict markers in these paths:\n- \"src/a.rs\""));
    worktree.conflicts.clear();
    std::fs::write(&record, serde_json::to_vec(&worktree).unwrap()).unwrap();
    assert!(prompt(&config).contains("The merge was clean"));
    // Through the channel, the agent of a node worktree can record a commit.
    assert!(!prompt(&config).contains(aq_node_git::COMMIT_NOTE));
    config.agent_channel = true;
    assert!(prompt(&config).ends_with(aq_node_git::COMMIT_NOTE));
    config.agent_channel = false;

    worktree.grant.update_from_main = false;
    std::fs::write(record, serde_json::to_vec(&worktree).unwrap()).unwrap();
    let sibling = uuid::Uuid::from_u128(8);
    let sibling_repo = uuid::Uuid::from_u128(9);
    let sibling_commit = "c".repeat(40);
    std::fs::write(
        path.with_extension("workspaces.json"),
        serde_json::to_vec(&serde_json::json!({
            "workspaces": [{
                "project_id": sibling, "project_revision": 1, "binding_generation": 1,
                "access": "write", "checkout_head": sibling_commit,
                "endpoint": format!("/v1/git/workspaces/{sibling}/{sibling_repo}"),
                "repository_id": sibling_repo, "base": sibling_commit, "lease": null,
                "task_ref": "refs/heads/aq/t", "update_from_main": false,
            }],
            "services": [{"service": "postgres"}],
        }))
        .unwrap(),
    )
    .unwrap();
    config.postgres = true;
    config.arguments = vec!["--".into()];
    for harness in [
        aq_worker::sandbox_driver::DriverHarness::Claude,
        aq_worker::sandbox_driver::DriverHarness::Codex,
    ] {
        config.harness = harness;
        let text = prompt(&config);
        assert!(text.contains(&format!(
            "Home checkout /aq/work starts from retained task commit {}",
            "b".repeat(40)
        )));
        assert!(text.contains("did not integrate current main"));
        assert!(text.contains(&format!(
            "/aq/projects/{sibling} (writable, revision {sibling_commit})"
        )));
        assert!(text.contains("psql \"$DATABASE_URL\""));
        assert!(text.contains("postgres://postgres:test@127.0.0.1:5432/postgres"));
        assert!(!text.contains("/aq/main"), "no main view was checked out");
        assert!(!text.contains("/v1/git/"));
        assert!(!text.contains(dir.path().to_str().unwrap()));
    }
}

/// The view of main the node checked out goes to `/aq/main`, read-only and
/// named in the prompt even when it exceeds the legacy copy bound.
#[test]
fn the_main_view_is_uploaded_read_only_at_aq_main_beyond_the_legacy_copy_bound() {
    use aq_sandbox_archive::projects::upload_trees;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("worktree");
    std::fs::create_dir(&path).unwrap();
    let repository = uuid::Uuid::from_u128(7);
    let main = "d".repeat(40);
    let worktree = aq_node_git::Worktree {
        attempt: uuid::Uuid::from_u128(3),
        repository: dir.path().join("repo.git"),
        path: path.clone(),
        grant: aq_node_git::Grant {
            endpoint: format!("/v1/git/{repository}"),
            repository_id: repository,
            base: "a".repeat(40),
            task_ref: "refs/heads/aq/t".into(),
            lease: None,
            update_from_main: false,
            allow_merge: false,
            optional_history: false,
            branches: Default::default(),
        },
        start: "a".repeat(40),
        synced: aq_node_git::Synced::Fetched,
        conflicts: vec![],
        prepared: None,
        main: Some(main.clone()),
        fetched: Default::default(),
    };
    let record = path.with_extension("grant.json");
    std::fs::write(&record, serde_json::to_vec(&worktree).unwrap()).unwrap();
    let view = aq_node_git::main_view(&path);
    std::fs::create_dir_all(view.join("src")).unwrap();
    std::fs::write(view.join("src/lib.rs"), "main\n").unwrap();
    std::fs::write(view.join(".git"), "gitdir: /node/repo.git/worktrees/x\n").unwrap();

    let trees = upload_trees(&path, 1 << 20).unwrap();
    let [tree] = trees.as_slice() else {
        panic!("one tree")
    };
    assert_eq!(tree.target, "/aq/main");
    assert!(tree.project.is_nil());
    let files: Vec<_> = (tree.entries.iter())
        .filter_map(|entry| match entry {
            TreeEntry::File { path, mode, data } => Some((path.as_str(), *mode, data.clone())),
            TreeEntry::SpoolFile { path, mode, data } => {
                use std::io::Read;
                let mut bytes = Vec::new();
                data.reader().unwrap().read_to_end(&mut bytes).unwrap();
                Some((path.as_str(), *mode, bytes))
            }
            _ => None,
        })
        .collect();
    assert_eq!(files.len(), 1, "no .git: {files:?}");
    assert_eq!(files[0].0, "src/lib.rs");
    assert_eq!(files[0].1 & 0o222, 0, "read-only");
    assert_eq!(files[0].2, b"main\n");
    assert!(
        !upload_trees(&path, 2).unwrap().is_empty(),
        "legacy bound does not omit the view"
    );

    let mut config: DriverConfig = serde_json::from_value(serde_json::json!({
        "docker_local": DockerLocalConfig::new("/run/x.sock".into()),
        "template": format!("sha256:{}", "a".repeat(64)),
        "owner": {"node_id": uuid::Uuid::from_u128(1), "boot_id": uuid::Uuid::from_u128(2),
            "attempt_id": uuid::Uuid::from_u128(3)},
        "hard_deadline_ms": 1, "resources": {"cpu_millis": 1000, "memory_bytes": 1u64 << 30, "pids": 64},
        "workspace": "/w", "token_file": "/t", "executable": "/e", "arguments": [], "environment": {},
        "settings_json": "{}", "result_dir": null, "max_workspace_bytes": 1,
    }))
    .unwrap();
    assert!(
        !config.read_only_git,
        "old driver configurations keep Git disabled"
    );
    config.workspace = path.clone();
    let prompt = match input_entries(&config, b"p")
        .unwrap()
        .into_iter()
        .find(|e| e.path() == "prompt")
    {
        Some(TreeEntry::File { data, .. }) => String::from_utf8(data).unwrap(),
        _ => panic!("prompt"),
    };
    assert!(prompt.contains(&format!("commit {main}")) && prompt.contains("/aq/main"));
    assert!(!prompt.contains(dir.path().to_str().unwrap()));
    assert!(!prompt.contains(aq_sandbox_archive::git_source::NOTE));
}
