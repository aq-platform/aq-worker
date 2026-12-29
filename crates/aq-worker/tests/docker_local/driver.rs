/// A ChatGPT login document built at run time (no credential-shaped literal).
fn codex_login() -> (Vec<u8>, String) {
    let token = |name: &str| format!("fixture-{name}-{}", "z".repeat(24));
    let refresh = token("refresh");
    let auth = json!({
        "auth_mode": "chatgpt",
        "tokens": {"id_token": token("id"), "access_token": token("access"),
            "refresh_token": refresh, "account_id": "fixture-account"},
    });
    (serde_json::to_vec(&auth).unwrap(), refresh)
}

struct CodexDriverRun {
    /// What the pane showed, and what reached the sandbox terminal's input.
    screen: Vec<u8>,
    typed: Vec<u8>,
    attach: String,
    code: i32,
    docker: ScriptedDocker,
    dir: tempfile::TempDir,
    auth: Vec<u8>,
}
/// Runs the node driver's Codex launch (harness `codex`, the docker-local Codex
/// recipe) against the scripted double: the TUI stays running, its `notify`
/// program has left `final_message` in the stop marker, the sandbox terminal
/// prints `tui` and the owner types `keys`. `extra` are files the runner writes.
async fn run_codex_driver(final_message: &str, extra: &[(&str, Vec<u8>)]) -> CodexDriverRun {
    run_codex_driver_on(final_message, extra, b"codex tui\r\n", b"").await
}

#[tokio::test]
async fn legacy_workspace_limit_does_not_reject_launch_or_growth() {
    let result = run_driver(DONE, &[("/aq/work/grown.bin",vec![b'g';128*1024])], (b"", b""), |config| {
        config.max_workspace_bytes = 1;
    }).await;
    assert_eq!(result.code, 0);
    assert_eq!(std::fs::read(result.dir.path().join("work/grown.bin")).unwrap(),vec![b'g';128*1024]);
    assert!(result.docker.requests().iter().any(|(_,path)|path.ends_with("/start")));
}

#[tokio::test]
async fn sibling_upload_failure_after_home_staging_cannot_start_or_copy_back() {
    use aq_node_git::workspaces::{Access, Project, Workspaces, checkout_path};
    use uuid::Uuid;
    let project_id = Uuid::new_v4();
    let repository_id = Uuid::new_v4();
    let result = run_driver_with_docker("must never run", &[], (b"", b""), |config, docker| {
        let sibling = checkout_path(&config.workspace, project_id);
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("sibling.txt"), b"sibling base").unwrap();
        let base = "b".repeat(40);
        let plan = Workspaces {
            workspaces: vec![Project {
                lfs_v1: None, submodule_v1: None,
                project_id, project_revision: 1, binding_generation: 1, access: Access::Write,
                checkout_head: base.clone(),
                git: aq_node_git::Grant {
                    endpoint: format!("/v1/git/workspaces/{project_id}/{repository_id}"),
                    repository_id, base, task_ref: "refs/heads/aq/staging-fixture".into(),
                    lease: None, update_from_main: false, allow_merge: false, optional_history: false, branches: Default::default(),
                },
            }],
            ..Workspaces::default()
        };
        std::fs::write(config.workspace.with_extension("workspaces.json"), serde_json::to_vec(&plan).unwrap()).unwrap();
        for effect in [Effect::Pass, Effect::Pass, Effect::FailBefore(500)] {
            docker.script(Rule { method: DockerMethod::Put, path_prefix: "/v1.44/containers/".into(), effect });
        }
    }).await;
    assert_eq!(result.code, 3);
    assert!(result.attach.is_empty());
    let primary = result.dir.path().join("work");
    assert_eq!(std::fs::read(primary.join("README.md")).unwrap(), b"# scratch\n");
    assert_eq!(std::fs::read(checkout_path(&primary, project_id).join("sibling.txt")).unwrap(), b"sibling base");
    let requests = result.docker.requests();
    assert_eq!(requests.iter().filter(|(method, _)| *method == DockerMethod::Put).count(), 3);
    assert!(requests.iter().all(|(method, path)| !path.ends_with("/start") && (*method != DockerMethod::Get || !path.contains("/archive?"))));
}
async fn run_codex_driver_on(
    final_message: &str,
    extra: &[(&str, Vec<u8>)],
    tui: &[u8],
    keys: &[u8],
) -> CodexDriverRun {
    run_driver(final_message, extra, (tui, keys), |_| {}).await
}
/// `prepare` edits the driver configuration (and the files it names) before the run.
async fn run_driver(
    final_message: &str,
    extra: &[(&str, Vec<u8>)],
    streams: (&[u8], &[u8]),
    prepare: impl FnOnce(&mut aq_worker::sandbox_driver::DriverConfig),
) -> CodexDriverRun {
    run_driver_with_docker(final_message, extra, streams, |config, _| prepare(config)).await
}

async fn run_driver_with_docker(
    final_message: &str,
    extra: &[(&str, Vec<u8>)],
    streams: (&[u8], &[u8]),
    prepare: impl FnOnce(&mut aq_worker::sandbox_driver::DriverConfig, &ScriptedDocker),
) -> CodexDriverRun {
    run_driver_with_expected_refusal(final_message, extra, streams, prepare, None).await
}

async fn run_driver_with_expected_refusal(
    final_message: &str,
    extra: &[(&str, Vec<u8>)],
    streams: (&[u8], &[u8]),
    prepare: impl FnOnce(&mut aq_worker::sandbox_driver::DriverConfig, &ScriptedDocker),
    expected_refusal: Option<&str>,
) -> CodexDriverRun {
    use aq_worker::sandbox_driver::DriverHarness;
    use std::os::unix::fs::PermissionsExt;
    let socket = owned_socket();
    let (cache, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut docker_local = base_config(&socket, &cache, &scratch);
    let docker = ScriptedDocker::new().runner(Runner::StaysRunning);
    let marker = json!({"type":"agent-turn-complete","last-assistant-message":final_message});
    if !final_message.is_empty() {
        docker.on_start_write("/aq/out/stop.json", marker.to_string().into_bytes());
    }
    for (path, data) in extra {
        docker.on_start_write(path, data.clone());
    }

    let dir = tempfile::tempdir().unwrap();
    for d in ["work", "session", "private", "private/transcript"] {
        std::fs::create_dir(dir.path().join(d)).unwrap();
        std::fs::set_permissions(dir.path().join(d), std::fs::Permissions::from_mode(0o700))
            .unwrap();
    }
    let work = dir.path().join("work");
    let sessions = DriverHarness::Codex.transcript_dir();
    docker_local.transcript = Some((dir.path().join("private/transcript"), sessions.into()));
    docker.on_start_write(&format!("{sessions}/2026/rollout.jsonl"), b"{}\n".to_vec());
    std::fs::write(work.join("README.md"), "# scratch\n").unwrap();
    std::fs::write(
        dir.path().join("session/context-0.bin"),
        "Write the fixture.",
    )
    .unwrap();
    let (auth, _) = codex_login();
    let token_file = dir.path().join("private/token");
    write_private_fixture(&token_file, &auth);

    let mut config = fixture_driver_config(docker_local, work, token_file.clone());
    prepare(&mut config, &docker);
    let config_file = dir.path().join("private/driver.json");
    write_private_fixture(&config_file, &serde_json::to_vec(&config).unwrap());
    let session = dir.path().join("session");
    let (screen, typed, attach, code) =
        fixture_terminal(&docker, &config_file, &session, streams, expected_refusal).await;
    assert!(!token_file.exists(), "the leased login never stays on disk");
    CodexDriverRun {
        screen,
        typed,
        attach,
        code,
        docker,
        dir,
        auth,
    }
}

fn write_private_fixture(path: &std::path::Path, data: &[u8]) {
    use std::os::unix::fs::OpenOptionsExt;
    let mut f = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .unwrap();
    std::io::Write::write_all(&mut f, data).unwrap();
}
fn driver_recipe() -> aq_codex_mapper::Recipe {
    driver_recipe_for(None)
}
fn driver_recipe_for(
    channel: Option<aq_codex_mapper::docker_local::AgentChannel<'_>>,
) -> aq_codex_mapper::Recipe {
    use aq_session_protocol::{Capability, HarnessSettings, ModelSettings, Text};
    let artifact = |id: &str| aq_session_protocol::ArtifactRef {
        id: Text::new(id).unwrap(),
        version: Text::new("1").unwrap(),
        digest: aq_session_protocol::Digest::of(id.as_bytes()),
    };
    let harness = HarnessSettings {
        harness: Text::new("codex").unwrap(),
        cli_version: Text::new(aq_codex_mapper::CODEX_CLI_VERSION).unwrap(),
        adapter: artifact("aq.codex-docker-result-local-adapter"),
        environment: artifact("environment"),
        required_capabilities: vec![Capability {
            id: Text::new(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY).unwrap(),
            version: 1,
        }],
    };
    let model = ModelSettings {
        provider: Text::new("openai").unwrap(),
        model: Text::new("gpt-5.5").unwrap(),
        reasoning: Text::new("high").unwrap(),
        max_output_tokens: 4096,
        spending_budget: None,
    };
    aq_codex_mapper::docker_local::map_docker_local(
        aq_codex_mapper::Settings {
            harness: &harness,
            model: &model,
            terminal_input_enabled: false,
        },
        aq_codex_mapper::Paths {
            executable: std::path::Path::new("/opt/aq/bin/codex"),
            workspace: std::path::Path::new("/aq/work"),
            private_home: std::path::Path::new("/aq/home/codex"),
        },
        channel,
    )
    .unwrap()
}
fn fixture_driver_config(
    docker_local: DockerLocalConfig,
    work: PathBuf,
    token_file: PathBuf,
) -> aq_worker::sandbox_driver::DriverConfig {
    use aq_worker::sandbox_driver::{DriverConfig, DriverHarness};
    let recipe = driver_recipe();
    DriverConfig {
        docker_local,
        template: digest(),
        owner: owner(1, 2, 3),
        hard_deadline_ms: std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_millis() as u64
            + 600_000,
        resources: LIMITS,
        workspace: work,
        token_file,
        executable: recipe.executable.to_str().unwrap().into(),
        arguments: recipe.arguments,
        environment: recipe.environment,
        settings_json: String::new(),
        result_dir: None,
        max_workspace_bytes: 1 << 20,
        agent_channel: false,
        postgres: false,
        read_only_git: false,
        conversation_outbox: None,
        transcript_bound: None,
        harness: DriverHarness::Codex,
        codex_runtime_bundle: None,
        build_cache: None,
        play:None,
        checkpoint_worker: None,
        #[cfg(feature = "provider_records")]
        harness_bundle: None,
        ollama: None,
    }
}

#[tokio::test]
async fn a_create_timeout_is_named_and_never_triggers_an_image_pull_or_second_create() {
    let h = harness().await;
    let daemon = h.docker.clone();
    daemon.script(Rule {
        method: DockerMethod::Post,
        path_prefix: "/v1.44/containers/create".into(),
        effect: Effect::StallBeforeApply,
    });
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("context-0.bin"), "Run the fixture.").unwrap();
    let token = dir.path().join("token");
    write_private_fixture(&token, &codex_login().0);
    let mut docker = h.backend.config().clone();
    docker.api_timeout_ms = 20;
    let config = fixture_driver_config(docker, dir.path().to_path_buf(), token);
    let path = dir.path().join("driver.json");
    write_private_fixture(&path, &serde_json::to_vec(&config).unwrap());
    let error = bounded(aq_worker::sandbox_driver::run_with(
        &path,
        Some(dir.path()),
        |config| DockerLocalBackend::connect(config, daemon.clone()),
        |_, _| async {
            Err::<(tokio::io::DuplexStream, aq_worker::sandbox_driver::Pane), _>(
                anyhow::anyhow!("an uncertain create must not attach a terminal"),
            )
        },
    ))
    .await
    .unwrap_err();
    assert_eq!(error.to_string(), "create sandbox");
    assert_eq!(
        error.downcast_ref::<BackendError>(),
        Some(&BackendError::Uncertain(UnconfirmedReason::Timeout))
    );
    let posts = daemon
        .requests()
        .into_iter()
        .filter(|(method, _)| *method == DockerMethod::Post)
        .map(|(_, path)| path)
        .collect::<Vec<_>>();
    assert_eq!(posts.len(), 2);
    assert!(posts[0].starts_with("/v1.44/volumes/create"));
    assert!(posts[1].starts_with("/v1.44/containers/create"));
}

async fn fixture_terminal(
    docker: &ScriptedDocker,
    config_file: &std::path::Path,
    session: &std::path::Path,
    (tui, keys): (&[u8], &[u8]),
    expected_refusal: Option<&str>,
) -> (Vec<u8>, Vec<u8>, String, i32) {
    use aq_worker::sandbox_driver::run_with;
    let connect = |c| DockerLocalBackend::connect(c, docker.clone());
    // The sandbox terminal (a duplex stream) and the pane (two pipes).
    use std::io::{Read, Write};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (ours, mut sandbox) = tokio::io::duplex(1 << 16);
    let (input, mut keyboard) = std::io::pipe().unwrap();
    let (mut shown, output) = std::io::pipe().unwrap();
    keyboard.write_all(keys).unwrap();
    drop(keyboard);
    sandbox.write_all(tui).await.unwrap();
    let attached = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
    let seen = attached.clone();
    let terminal = |_socket: std::path::PathBuf, path: String| async move {
        *seen.lock().unwrap() = path;
        let pane = aq_worker::sandbox_driver::Pane {
            input: Box::new(input),
            output: Box::new(output),
            tty: false,
        };
        Ok((ours, pane))
    };
    let result = tokio::time::timeout(
        Duration::from_secs(300),
        run_with(config_file, Some(session), connect, terminal),
    )
    .await
    .expect("driver hung");
    let code = if let Some(expected) = expected_refusal {
        assert!(result.unwrap_err().to_string().contains(expected));
        3
    } else { result.unwrap() };
    let mut typed = vec![0u8; keys.len()];
    sandbox.read_exact(&mut typed).await.unwrap();
    let mut screen = Vec::new();
    shown.read_to_end(&mut screen).unwrap();
    let attach = attached.lock().unwrap().clone();
    (screen, typed, attach, code)
}

// The driver consumes ordinary files already verified by native preparation.
// LFS descriptors are requirements, not a reason to reject prepared sources.
#[tokio::test]
async fn prepared_primary_only_lfs_uploads_bytes_before_sandbox_start() {
    use aq_node_git::workspaces::{LfsSource, Workspaces};
    use uuid::Uuid;
    let payload: Vec<u8> = (0..=255).cycle().take(1 << 20).collect();
    let result = run_driver(DONE, &[], (b"", b""), |config| {
        config.max_workspace_bytes = 4 << 20;
        let plan = Workspaces {
            primary_lfs_v1: Some(LfsSource {
                repository_id: Uuid::from_u128(1), binding_generation: 1,
                checkout_head: "a".repeat(40), manifest_sha256: "b".repeat(64),
                manifest_size: 100_000,
            }),
            ..Workspaces::default()
        };
        std::fs::write(config.workspace.with_extension("workspaces.json"), serde_json::to_vec(&plan).unwrap()).unwrap();
        std::fs::write(config.workspace.join("brand logo.bin"), &payload).unwrap();
    }).await;
    assert_eq!(result.code, 0);
    assert!(!result.attach.is_empty());
    let name = result.docker.container_names().remove(0);
    let container = result.docker.container(&name).unwrap();
    let work = result.docker.volume(&format!("{name}-work")).unwrap();
    assert_eq!(work.files["/brand logo.bin"].data, payload);
    assert!(!container.layer.keys().chain(work.files.keys()).any(|path| path.contains(".git") || path.contains("workspaces.json")));
    assert_eq!(std::fs::read(result.dir.path().join("work/brand logo.bin")).unwrap(), payload);
}

/// M4 through the node driver and the Docker API double: the child snapshot
/// is bind-mounted read-only at the parent's gitlink path, its placeholder is
/// not uploaded, and copy-back never takes child files into the parent.
#[tokio::test]
async fn submodule_child_mounts_read_only_at_the_parent_gitlink_and_never_copies_back() {
    use aq_node_git::workspaces::{Access, Project, SubmoduleSource, Workspaces, checkout_path, readonly_path};
    use uuid::Uuid;
    let (project, repository) = (Uuid::from_u128(2), Uuid::from_u128(22));
    let output = ("/aq/work/result.txt", b"generated output".to_vec());
    // Docker's archive of /aq/work includes what the bind shows below it.
    let mounted = ("/aq/work/deps/shared/shared.txt", b"child A bytes".to_vec());
    let edit = ("/aq/work/README.md", b"# parent edited\n".to_vec());
    let result = run_driver(DONE, &[output, mounted, edit], (b"", b""), |config| {
        let work = config.workspace.clone();
        std::fs::create_dir_all(work.join("deps/shared")).unwrap();
        let head = "a".repeat(40);
        let record = json!({
            "attempt": config.owner.attempt_id, "repository": work.with_extension("cache"),
            "path": work, "grant": {
                "endpoint": format!("/v1/git/{}", Uuid::from_u128(7)),
                "repository_id": Uuid::from_u128(7), "base": head,
                "task_ref": "refs/heads/aq/fixture", "lease": null, "update_from_main": false
            }, "start": head, "synced": "Fetched"
        });
        std::fs::write(work.with_extension("grant.json"), serde_json::to_vec(&record).unwrap()).unwrap();
        let child = checkout_path(&work, project);
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(child.join("shared.txt"), b"child A bytes").unwrap();
        std::fs::write(child.join(".git"), b"gitdir: /node/repositories/child").unwrap();
        let gitlink = "c".repeat(40);
        let plan = Workspaces { workspaces: vec![Project {
            project_id: project, project_revision: 1, binding_generation: 1,
            access: Access::Read, checkout_head: gitlink.clone(), lfs_v1: None,
            submodule_v1: Some(SubmoduleSource { parent_repository_id: Uuid::from_u128(7),
                parent_commit: head, modules_blob_oid: "d".repeat(40),
                path: "deps/shared".into(), gitlink_oid: gitlink.clone() }),
            git: aq_node_git::Grant { repository_id: repository,
                endpoint: format!("/v1/git/workspaces/{project}/{repository}"),
                base: gitlink, task_ref: "refs/heads/aq/child".into(), lease: None, update_from_main: false, allow_merge: false, optional_history: false, branches: Default::default(), },
        }], ..Workspaces::default() };
        std::fs::write(work.with_extension("workspaces.json"), serde_json::to_vec(&plan).unwrap()).unwrap();
        let root = work.parent().unwrap().to_path_buf();
        config.docker_local.workspace_bind_paths = Some(
            aq_sandbox_archive::docker_engine::WorkspaceBindPaths { worker_root: root.clone(), daemon_root: root },
        );
    }).await;
    assert_eq!(result.code, 0);
    let work = result.dir.path().join("work");
    let name = result.docker.container_names().remove(0);
    let container = result.docker.container(&name).unwrap();
    let mounts = container.body["HostConfig"]["Mounts"].as_array().unwrap();
    let snapshot = readonly_path(&work, project);
    let child = mounts.iter().find(|m| m["Target"] == "/aq/work/deps/shared").unwrap();
    assert_eq!(*child, json!({"Type": "bind", "Source": snapshot.to_str().unwrap(),
        "Target": "/aq/work/deps/shared", "ReadOnly": true}));
    println!("evidence: m4-driver-mounts {}", serde_json::to_string(mounts).unwrap());
    assert_eq!(std::fs::read(snapshot.join("shared.txt")).unwrap(), b"child A bytes");
    assert!(!snapshot.join(".git").exists());
    assert!(mounts.iter().all(|m| m["Target"] != format!("/aq/projects/{project}")));
    // Copy-back: parent edit and output elsewhere, the placeholder stays empty.
    assert_eq!(std::fs::read(work.join("README.md")).unwrap(), b"# parent edited\n");
    assert_eq!(std::fs::read(work.join("result.txt")).unwrap(), b"generated output");
    let placeholder = work.join("deps/shared");
    assert!(placeholder.is_dir() && std::fs::read_dir(&placeholder).unwrap().next().is_none());
    let prompt = std::str::from_utf8(&container.layer["/aq/in/prompt"].data).unwrap();
    assert!(prompt.contains("/aq/work/deps/shared (read-only submodule"), "{prompt}");
}

/// M6 through the node driver and Docker API double: an authorized pin update
/// refuses launch until the trusted index edit is journaled (`IndexUpdated`),
/// then mounts delivered commit C read-only at `deps/shared` alongside an
/// unchanged second pin at `deps/other`, and never copies child files back.
#[tokio::test]
async fn m6_pin_update_mounts_delivered_c_read_only_only_after_index_journal_and_preserves_second_pin() {
    use aq_node_git::workspaces::{
        Access, PinSourceReceipt, PinUpdateEnvelope, PinUpdateJournal, PinUpdatePhase, Project,
        SUBMODULE_PIN_UPDATE_OPERATION, SubmodulePinUpdatePayload, SubmoduleSource, Workspaces,
        checkout_path, readonly_path,
    };
    use uuid::Uuid;

    let (parent_repo, child_project, child_repo, second_project, second_repo) = (
        Uuid::from_u128(7),
        Uuid::from_u128(31),
        Uuid::from_u128(32),
        Uuid::from_u128(41),
        Uuid::from_u128(42),
    );
    let head = "a".repeat(40);
    let old_a = "1".repeat(40);
    let delivered_c = "2".repeat(40);
    let second_pin = "3".repeat(40);
    let modules_blob = "d".repeat(40);

    let setup_work = |config: &mut aq_worker::sandbox_driver::DriverConfig, phase: Option<PinUpdatePhase>| {
        let work = config.workspace.clone();
        std::fs::create_dir_all(work.join("deps/shared")).unwrap();
        std::fs::create_dir_all(work.join("deps/other")).unwrap();
        let record = json!({
            "attempt": config.owner.attempt_id, "repository": work.with_extension("cache"),
            "path": work, "grant": {
                "endpoint": format!("/v1/git/{parent_repo}"),
                "repository_id": parent_repo, "base": head,
                "task_ref": "refs/heads/aq/fixture", "lease": null, "update_from_main": false
            }, "start": head, "synced": "Fetched"
        });
        std::fs::write(work.with_extension("grant.json"), serde_json::to_vec(&record).unwrap()).unwrap();
        let child = checkout_path(&work, child_project);
        std::fs::create_dir_all(&child).unwrap();
        std::fs::write(child.join("shared.txt"), b"delivered C bytes").unwrap();
        std::fs::write(child.join(".git"), b"gitdir: /node/repositories/child").unwrap();
        let second = checkout_path(&work, second_project);
        std::fs::create_dir_all(&second).unwrap();
        std::fs::write(second.join("other.txt"), b"second pin bytes").unwrap();
        let envelope = PinUpdateEnvelope {
            schema_version: 1,
            operation: SUBMODULE_PIN_UPDATE_OPERATION.into(),
            operation_id: Uuid::from_u128(8601),
            attempt_id: config.owner.attempt_id,
            parent_binding_generation: 1,
            payload: SubmodulePinUpdatePayload {
                parent_repository_id: parent_repo,
                parent_commit: head.clone(),
                modules_blob_oid: modules_blob.clone(),
                path: "deps/shared".into(),
                old_oid: old_a.clone(),
                child_repository_id: child_repo,
                child_binding_generation: 2,
                delivered_oid: delivered_c.clone(),
                delivery_receipt_id: Uuid::from_u128(9601),
            },
        };
        let plan = Workspaces {
            workspaces: vec![
                Project {
                    project_id: child_project, project_revision: 1, binding_generation: 2,
                    access: Access::Read, checkout_head: delivered_c.clone(), lfs_v1: None,
                    submodule_v1: Some(SubmoduleSource {
                        parent_repository_id: parent_repo, parent_commit: head.clone(),
                        modules_blob_oid: modules_blob.clone(), path: "deps/shared".into(),
                        gitlink_oid: old_a.clone(),
                    }),
                    git: aq_node_git::Grant {
                        repository_id: child_repo,
                        endpoint: format!("/v1/git/workspaces/{child_project}/{child_repo}"),
                        base: delivered_c.clone(), task_ref: "refs/heads/aq/child".into(),
                        lease: None, update_from_main: false, allow_merge: false, optional_history: false, branches: Default::default(),
                    },
                },
                Project {
                    project_id: second_project, project_revision: 1, binding_generation: 1,
                    access: Access::Read, checkout_head: second_pin.clone(), lfs_v1: None,
                    submodule_v1: Some(SubmoduleSource {
                        parent_repository_id: parent_repo, parent_commit: head.clone(),
                        modules_blob_oid: modules_blob.clone(), path: "deps/other".into(),
                        gitlink_oid: second_pin.clone(),
                    }),
                    git: aq_node_git::Grant {
                        repository_id: second_repo,
                        endpoint: format!("/v1/git/workspaces/{second_project}/{second_repo}"),
                        base: second_pin.clone(), task_ref: "refs/heads/aq/second".into(),
                        lease: None, update_from_main: false, allow_merge: false, optional_history: false, branches: Default::default(),
                    },
                },
            ],
            submodule_pin_update_v1: Some(envelope.clone()),
            ..Workspaces::default()
        };
        std::fs::write(work.with_extension("workspaces.json"), serde_json::to_vec(&plan).unwrap()).unwrap();
        if let Some(phase) = phase {
            let journal = PinUpdateJournal {
                envelope,
                child_project_id: child_project,
                phase,
                original_pin_receipt: PinSourceReceipt {
                    repository_id: child_repo, binding_generation: 2,
                    commit_oid: old_a.clone(), delivery_receipt_id: None,
                },
                delivered_pin_receipt: PinSourceReceipt {
                    repository_id: child_repo, binding_generation: 2,
                    commit_oid: delivered_c.clone(), delivery_receipt_id: Some(Uuid::from_u128(9601)),
                },
            };
            std::fs::write(
                aq_node_git::pin_update::journal_path(&work),
                serde_json::to_vec(&journal).unwrap(),
            ).unwrap();
        }
        let root = work.parent().unwrap().to_path_buf();
        config.docker_local.workspace_bind_paths = Some(
            aq_sandbox_archive::docker_engine::WorkspaceBindPaths { worker_root: root.clone(), daemon_root: root },
        );
    };

    // Interrupted before index edit: driver refuses before starting container.
    let refused = run_driver_with_expected_refusal(
        "must not start before index update",
        &[],
        (b"", b""),
        |config, _| setup_work(config, Some(PinUpdatePhase::ChildFetched)),
        Some("incomplete"),
    ).await;
    assert_eq!(refused.code, 3);
    assert!(refused.docker.requests().iter().all(|(_, path)| !path.ends_with("/start")));

    // Completed index edit: driver mounts C read-only at deps/shared and second pin at deps/other.
    let output = ("/aq/work/out.txt", b"rebuilt against C".to_vec());
    let mounted_c = ("/aq/work/deps/shared/shared.txt", b"delivered C bytes".to_vec());
    let mounted_second = ("/aq/work/deps/other/other.txt", b"second pin bytes".to_vec());
    let edit = ("/aq/work/README.md", b"# parent rebuilt\n".to_vec());
    let result = run_driver(DONE, &[output, mounted_c, mounted_second, edit], (b"", b""), |config| {
        setup_work(config, Some(PinUpdatePhase::IndexUpdated));
    }).await;
    assert_eq!(result.code, 0);
    let work = result.dir.path().join("work");
    let name = result.docker.container_names().remove(0);
    let container = result.docker.container(&name).unwrap();
    let mounts = container.body["HostConfig"]["Mounts"].as_array().unwrap();
    let snap_c = readonly_path(&work, child_project);
    let snap_second = readonly_path(&work, second_project);
    assert_eq!(
        *mounts.iter().find(|m| m["Target"] == "/aq/work/deps/shared").unwrap(),
        json!({"Type": "bind", "Source": snap_c.to_str().unwrap(), "Target": "/aq/work/deps/shared", "ReadOnly": true})
    );
    assert_eq!(
        *mounts.iter().find(|m| m["Target"] == "/aq/work/deps/other").unwrap(),
        json!({"Type": "bind", "Source": snap_second.to_str().unwrap(), "Target": "/aq/work/deps/other", "ReadOnly": true})
    );
    assert_eq!(std::fs::read(snap_c.join("shared.txt")).unwrap(), b"delivered C bytes");
    assert_eq!(std::fs::read(snap_second.join("other.txt")).unwrap(), b"second pin bytes");
    assert_eq!(std::fs::read(work.join("README.md")).unwrap(), b"# parent rebuilt\n");
    assert_eq!(std::fs::read(work.join("out.txt")).unwrap(), b"rebuilt against C");
    for rel in ["deps/shared", "deps/other"] {
        let placeholder = work.join(rel);
        assert!(placeholder.is_dir() && std::fs::read_dir(&placeholder).unwrap().next().is_none());
    }
    let prompt = std::str::from_utf8(&container.layer["/aq/in/prompt"].data).unwrap();
    assert!(prompt.contains(&format!("/aq/work/deps/shared (read-only submodule, revision {delivered_c})")), "{prompt}");
}

/// A git command in a test checkout.
fn checkout_git(dir: &std::path::Path, args: &[&str]) -> String {
    let out = std::process::Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(["-c", "commit.gpgsign=false", "-c", "core.hooksPath=/dev/null"])
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap()
}
/// The worker's fresh checkout of the granted head in the driver's workspace:
/// the fixture README and a committed file the retained work later deleted.
fn fresh_granted_checkout(work: &std::path::Path) -> String {
    std::fs::write(work.join("fresh-only.txt"), "only in the fresh checkout\n").unwrap();
    checkout_git(work, &["init", "-q", "-b", "main"]);
    checkout_git(work, &["add", "-A"]);
    checkout_git(work, &["commit", "-q", "-m", "granted head"]);
    checkout_git(work, &["rev-parse", "HEAD"]).trim().to_owned()
}
/// The `/aq/work` volume the driver uploaded, by path.
fn uploaded_work(run: &CodexDriverRun) -> std::collections::BTreeMap<String, Vec<u8>> {
    let name = run.docker.container_names().remove(0);
    let volume = run.docker.volume(&format!("{name}-work")).unwrap();
    volume.files.into_iter().map(|(path, file)| (path, file.data)).collect()
}
/// The create request without this run's temporary paths and its deadline
/// (and the request digest, which covers the deadline).
fn create_request(run: &CodexDriverRun) -> Value {
    let name = run.docker.container_names().remove(0);
    let body = run.docker.container(&name).unwrap().body.to_string();
    let mut body: Value =
        serde_json::from_str(&body.replace(run.dir.path().to_str().unwrap(), "<run>")).unwrap();
    for label in ["aq.hard-deadline-ms", "aq.request-sha256"] {
        body["Labels"][label] = json!("<per run>");
    }
    body
}

/// The `/aq/in` launch inputs the driver uploaded, by path.
fn launch_inputs(run: &CodexDriverRun) -> std::collections::BTreeMap<String, Vec<u8>> {
    let name = run.docker.container_names().remove(0);
    let container = run.docker.container(&name).unwrap();
    (container.layer.iter())
        .filter(|(path, _)| path.starts_with("/aq/in/"))
        .map(|(path, file)| (path.clone(), file.data.clone()))
        .collect()
}

/// A woken successor (`hibernation::successor::install`, run by
/// `ClaudeDockerExecutor::execute` before its launch boundary): the sandbox's
/// `/aq/work` holds the hydrated retained source (retained HEAD's tree plus its
/// uncommitted changes), not the fresh checkout, and the session reads its
/// bootstrap instructions at `/aq/in/continuation/bootstrap.json`, outside the
/// workspace: the copied-back work and a whole-tree commit of it never carry
/// them. An ordinary launch uploads the fresh checkout and the same inputs,
/// with the same create request.
#[tokio::test]
async fn successor_sandbox_workspace_is_the_hydrated_retained_source() {
    use aq_worker::hibernation::continuation::BOOTSTRAP_FILE;
    use aq_worker::hibernation::successor;
    let bootstrap = br#"{"instruction":"Read this continuation"}"#.to_vec();
    let mut granted = String::new();
    let hydrated = tempfile::tempdir().unwrap();
    // The session edits the workspace during its turn.
    let session_edit = [("/aq/work/notes/session.txt", b"session edit\n".to_vec())];
    let run = run_driver(DONE, &session_edit, (b"", b""), |config| {
        granted = fresh_granted_checkout(&config.workspace);
        // What hydration left in the worker-owned continuation directory.
        let layout = successor::layout(hydrated.path());
        std::fs::create_dir_all(&layout.work_root).unwrap();
        let out = std::process::Command::new("git")
            .args(["clone", "-q"])
            .arg(&config.workspace)
            .arg(layout.workspace())
            .output()
            .unwrap();
        assert!(out.status.success());
        let retained = layout.workspace();
        std::fs::write(retained.join("README.md"), "# scratch\nretained edit\n").unwrap();
        std::fs::remove_file(retained.join("fresh-only.txt")).unwrap();
        std::fs::create_dir(retained.join("notes")).unwrap();
        std::fs::write(retained.join("notes/progress.txt"), "half done\n").unwrap();
        let instructions = layout.work_root.join(BOOTSTRAP_FILE);
        std::fs::create_dir_all(instructions.parent().unwrap()).unwrap();
        std::fs::write(instructions, &bootstrap).unwrap();
        let before = serde_json::to_vec(&*config).unwrap();
        let attempt = config.owner.attempt_id;
        successor::install(hydrated.path(), &config.workspace, attempt, std::path::Path::new("git"))
            .unwrap();
        assert_eq!(serde_json::to_vec(&*config).unwrap(), before, "same driver config");
    })
    .await;
    assert_eq!(run.code, 0);
    let work = uploaded_work(&run);
    assert_eq!(work["/README.md"], b"# scratch\nretained edit\n");
    assert_eq!(work["/notes/progress.txt"], b"half done\n");
    assert!(!work.contains_key("/fresh-only.txt"), "{:?}", work.keys());
    assert!(!work.keys().any(|path| path.contains(".git") || path.contains("aq-continuation")));
    // The session reads the instructions at the documented path under `/aq/in`.
    let inputs = launch_inputs(&run);
    assert_eq!(successor::SANDBOX_BOOTSTRAP_FILE, "/aq/in/continuation/bootstrap.json");
    assert_eq!(inputs[successor::SANDBOX_BOOTSTRAP_FILE], bootstrap);
    // The node checkout keeps the granted head, with the retained work and the
    // session's edit uncommitted, and nothing of the bootstrap instructions.
    let checkout = run.dir.path().join("work");
    assert_eq!(checkout_git(&checkout, &["rev-parse", "HEAD"]).trim(), granted);
    assert_eq!(std::fs::read(checkout.join("notes/session.txt")).unwrap(), b"session edit\n");
    assert!(!checkout.join("aq-continuation").exists());
    let status = checkout_git(&checkout, &["status", "--porcelain", "--untracked-files=all"]);
    let status: std::collections::BTreeSet<_> = status.lines().collect();
    assert_eq!(
        status,
        // `fixture-output`: the scripted runner's own write to `/aq/work`.
        [" M README.md", " D fresh-only.txt", "?? fixture-output", "?? notes/progress.txt", "?? notes/session.txt"]
            .into_iter()
            .collect(),
    );
    // A whole-tree add and commit of the captured work never contains them.
    checkout_git(&checkout, &["add", "-A"]);
    checkout_git(&checkout, &["commit", "-q", "-m", "whole tree"]);
    let committed = checkout_git(&checkout, &["ls-tree", "-r", "--name-only", "HEAD"]);
    assert_eq!(
        committed.lines().collect::<Vec<_>>(),
        ["README.md", "fixture-output", "notes/progress.txt", "notes/session.txt"]
    );

    // An ordinary launch: no install, the fresh checkout is uploaded as it is.
    let ordinary = run_driver(DONE, &[], (b"", b""), |config| {
        fresh_granted_checkout(&config.workspace);
    })
    .await;
    assert_eq!(ordinary.code, 0);
    let fresh = uploaded_work(&ordinary);
    assert_eq!(fresh["/README.md"], b"# scratch\n");
    assert_eq!(fresh["/fresh-only.txt"], b"only in the fresh checkout\n");
    assert!(!fresh.keys().any(|path| path.contains("aq-continuation") || path.contains("notes")));
    // The same launch inputs, without the successor's instructions.
    let mut successor_inputs = inputs;
    successor_inputs.remove(successor::SANDBOX_BOOTSTRAP_FILE);
    assert_eq!(launch_inputs(&ordinary), successor_inputs);
    assert_eq!(create_request(&ordinary), create_request(&run));
}
