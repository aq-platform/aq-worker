use super::*;

const CHECKPOINT_AGENT: &[&str] = &[
    "set -eu",
    "command -v aq-worker > worker-path",
    "aq-worker --version > worker-version",
    "aq-worker harness-checkpoint --help > checkpoint-help",
    "aq-worker harness-checkpoint --wait-id \"$AQ_FIXTURE_WAIT\" </dev/null > checkpoint-idle",
    r#"printf '%s\n' '{"text":"checkpoint fixture","context_references":[],"pending_operation_ids":[]}' > summary.json"#,
    "aq-worker harness-checkpoint --wait-id \"$AQ_FIXTURE_WAIT\" < summary.json > checkpoint-pending & child=$!",
    "for i in {1..100}; do grep -q '^Checkpoint accepted by the worker.' checkpoint-pending && break; sleep .05; done",
    "kill \"$child\"; wait \"$child\" || :",
    "grep -q '^Checkpoint accepted by the worker.' checkpoint-pending",
    r#"printf '%s\n' '{"last_assistant_message":"Changes: checkpoint outputs; Checks: checkpoint accepted; Limits: fixture"}' > /aq/out/stop.json"#,
    "while [ \"${AQ_FIXTURE_LIVE:-}\" = 1 ]; do sleep 1; done",
];

fn checkpoint_channel(
    root: &std::path::Path,
    attempt: Uuid,
    wait: Uuid,
) -> tokio::task::JoinHandle<()> {
    use axum::{Json, Router, routing::get};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    let channel = root.join(attempt.to_string());
    std::fs::create_dir_all(&channel).unwrap();
    let listener =
        tokio::net::UnixListener::bind(channel.join(aq_agent_channel::SOCKET_NAME)).unwrap();
    let challenge = json!({"request": {"continuation": {"wait": {"wait_id": wait}}}});
    let expected = challenge.clone();
    let waiting = Arc::new(AtomicBool::new(false));
    let app = Router::new().route(
        aq_agent_channel::CHECKPOINT_PATH,
        get(move || {
            let value = if waiting.swap(true, Ordering::SeqCst) {
                challenge.clone()
            } else {
                Value::Null
            };
            async move { Json(value) }
        })
        .post(move |Json(body): Json<Value>| {
            let accepted = body["challenge"] == expected
                && body["summary"] == json!({
                    "text": "checkpoint fixture", "context_references": [], "pending_operation_ids": []
                });
            async move { Json(json!({"accepted": accepted})) }
        }),
    );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() })
}

fn checkpoint_fixture(
    config: &mut aq_worker::sandbox_driver::DriverConfig,
    harness: aq_worker::sandbox_driver::DriverHarness,
    channel_root: PathBuf,
    worker: &CheckpointWorker,
    wait: Uuid,
) {
    config.harness = harness;
    config.docker_local.channel_root = Some(channel_root);
    config.agent_channel = true;
    config.checkpoint_worker = Some(worker.clone());
    config.executable = "/bin/bash".into();
    config.arguments = vec!["-c".into(), CHECKPOINT_AGENT.join("; ")];
    config
        .environment
        .insert("AQ_FIXTURE_WAIT".into(), wait.to_string());
    if harness.is_claude() {
        config.environment.insert("HOME".into(), "/aq/home".into());
        config
            .environment
            .insert("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into());
        config.settings_json = "{}".into();
        std::fs::write(&config.token_file, b"claude-fixture-material").unwrap();
    } else {
        let recipe = driver_recipe_for(Some(aq_codex_mapper::docker_local::AgentChannel {
            socket: aq_agent_channel::AQ_CHANNEL,
            bin_dir: aq_agent_channel::AQ_BIN,
        }));
        let policy = |key| {
            let prefix = format!("shell_environment_policy.set.{key}=\"");
            recipe
                .arguments
                .iter()
                .find_map(|arg| arg.strip_prefix(&prefix)?.strip_suffix('"'))
                .unwrap()
        };
        assert_eq!(policy("AQ_CHANNEL"), aq_agent_channel::AQ_CHANNEL);
        config
            .environment
            .insert("PATH".into(), policy("PATH").into());
    }
}

fn checkpoint_host_worker() -> CheckpointWorker {
    // Some rustc wrappers run through a shell, which drops the hyphenated
    // Cargo variable at compile time. Cargo also supplies it to the test.
    let source = PathBuf::from(
        std::env::var_os("CARGO_BIN_EXE_aq-worker")
            .expect("Cargo did not provide CARGO_BIN_EXE_aq-worker; run this test with cargo test"),
    );
    let output = std::process::Command::new("sha256sum")
        .arg(&source)
        .output()
        .unwrap();
    assert!(output.status.success());
    let digest = String::from_utf8(output.stdout).unwrap()[..64].to_owned();
    CheckpointWorker { source, digest }
}

fn assert_checkpoint_exchange(work: &std::path::Path, worker: &CheckpointWorker, path: &str) {
    let read = |name| std::fs::read_to_string(work.join(name)).unwrap();
    let host_version = std::process::Command::new(&worker.source)
        .arg("--version")
        .output()
        .unwrap();
    assert!(host_version.status.success());
    assert_eq!(read("worker-path").trim(), path);
    assert_eq!(read("worker-version").as_bytes(), host_version.stdout);
    let help = read("checkpoint-help");
    assert!(help.contains("Usage: aq-worker harness-checkpoint"));
    assert!(help.contains("--wait-id <WAIT_ID>"));
    assert_eq!(
        read("checkpoint-idle"),
        "No checkpoint requested for this wait.\n"
    );
    assert_eq!(
        read("checkpoint-pending"),
        "Checkpoint accepted by the worker. Waiting for suspension.\n"
    );
}

#[tokio::test]
async fn checkpoint_worker_uses_both_production_driver_commands_and_channel() {
    use aq_worker::sandbox_driver::DriverHarness;
    let worker = checkpoint_host_worker();
    for harness in [DriverHarness::Claude, DriverHarness::Codex] {
        let dir = tempfile::tempdir().unwrap();
        let channels = dir.path().join("channels");
        let attempt = owner(1, 2, 3).attempt_id;
        let wait = Uuid::new_v4();
        let exchange = checkpoint_channel(&channels, attempt, wait);
        let launch = run_driver(DONE, &[], (b"", b""), |config| {
            checkpoint_fixture(config, harness, channels.clone(), &worker, wait);
        })
        .await;
        assert_eq!(launch.code, 0);
        let name = owner(1, 2, 3).deterministic_name();
        let container = launch.docker.container(&name).unwrap();
        let mounts = container.body["HostConfig"]["Mounts"].as_array().unwrap();
        assert!(mounts.contains(&json!({
            "Type": "bind", "Source": worker.source, "Target": "/opt/aq/bin/aq-worker", "ReadOnly": true
        })));

        // Execute the Engine command and staged inputs from a temp root with
        // the bind emulated by a symlink. The live test exercises kernel mounts.
        let local = dir.path();
        for sub in ["bin", "in", "work", "private"] {
            std::fs::create_dir(local.join(sub)).unwrap();
        }
        let mounted = local.join("bin/aq-worker");
        std::os::unix::fs::symlink(&worker.source, &mounted).unwrap();
        let rebase = |value: &str| {
            value
                .replace("/opt/aq/bin", local.join("bin").to_str().unwrap())
                .replace(
                    "/aq/channel/",
                    &format!("{}/{attempt}/", channels.display()),
                )
                .replace("/aq/", &format!("{}/", local.display()))
        };
        for (name, file) in container.layer {
            if let Some(name) = name.strip_prefix("/aq/in/") {
                let value = std::str::from_utf8(&file.data).unwrap();
                std::fs::write(local.join("in").join(name), rebase(value)).unwrap();
            }
        }
        let login = if harness.is_claude() {
            b"claude-fixture-material".to_vec()
        } else {
            launch.auth
        };
        std::fs::write(local.join("private/material"), login).unwrap();
        let command = container.body["Cmd"][2].as_str().unwrap();
        let output = tokio::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(rebase(command))
            .output()
            .await
            .unwrap();
        assert!(
            output.status.success(),
            "runner stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_checkpoint_exchange(&local.join("work"), &worker, mounted.to_str().unwrap());
        exchange.abort();
    }
}

#[tokio::test]
#[ignore = "live: requires AQ_DOCKER_LOCAL_SOCKET and AQ_MS1_TEMPLATE_IMAGE"]
async fn checkpoint_worker_in_live_claude_and_codex_sandboxes() {
    use aq_sandbox_archive::{docker_engine::Api, pane};
    use aq_worker::sandbox_driver::{DriverHarness, run_with};
    let worker = checkpoint_host_worker();
    let socket = PathBuf::from(std::env::var("AQ_DOCKER_LOCAL_SOCKET").unwrap());
    let image = std::env::var("AQ_MS1_TEMPLATE_IMAGE").unwrap();
    let template = TemplateDigest::parse(image.rsplit_once('@').unwrap().1).unwrap();
    let mut docker = DockerLocalConfig::new(socket.clone());
    docker.shared_root_fs = true;
    docker.templates.push(AllowedTemplate {
        image: image.clone(),
        digest: template.clone(),
    });
    let mut backend = DockerLocalBackend::connect_unix(docker.clone())
        .await
        .unwrap();
    backend.pull_template(&template).await.unwrap();
    let api = Api::new(
        UnixSocketTransport::new(socket),
        API_VERSION,
        Duration::from_secs(30),
    );
    worker.probe(&api, &image).await.unwrap();

    for harness in [DriverHarness::Claude, DriverHarness::Codex] {
        let dir = tempfile::tempdir().unwrap();
        let work = dir.path().join("work");
        std::fs::create_dir(&work).unwrap();
        let channels = dir.path().join("channels");
        let token = dir.path().join("token");
        write_private_fixture(&token, &codex_login().0);
        let mut config = fixture_driver_config(docker.clone(), work.clone(), token);
        config.owner.attempt_id = Uuid::new_v4();
        config.template = template.clone();
        config.resources.memory_bytes = 256 << 20;
        let wait = Uuid::new_v4();
        let exchange = checkpoint_channel(&channels, config.owner.attempt_id, wait);
        checkpoint_fixture(&mut config, harness, channels, &worker, wait);
        config
            .environment
            .insert("AQ_FIXTURE_LIVE".into(), "1".into());
        let path = dir.path().join("driver.json");
        write_private_fixture(&path, &serde_json::to_vec(&config).unwrap());
        std::fs::write(dir.path().join("context-0.bin"), "Checkpoint fixture.").unwrap();
        let terminal = |socket: PathBuf, route: String| async move {
            Ok((
                pane::attach_unix(&socket, &route).await?,
                pane::Pane {
                    input: Box::new(std::io::empty()),
                    output: Box::new(std::io::sink()),
                    tty: false,
                },
            ))
        };
        let code = run_with(
            &path,
            Some(dir.path()),
            DockerLocalBackend::connect_unix,
            terminal,
        )
        .await
        .unwrap();
        assert_eq!(code, 0);
        assert_checkpoint_exchange(&work, &worker, "/opt/aq/bin/aq-worker");
        exchange.abort();
        let owned = backend.list_owned(config.owner.node_id).await.unwrap();
        let entry = owned
            .iter()
            .find(|entry| entry.sandbox.owner == config.owner)
            .unwrap();
        let authorization =
            DestroyAuthorization::retained(entry.sandbox.clone(), "checkpoint fixture copied back")
                .unwrap();
        assert!(
            backend
                .destroy(&entry.sandbox, &authorization)
                .await
                .is_confirmed()
        );
    }
}
