use super::*;

const CHECKPOINT_AGENT: &[&str] = &[
    "set -eu",
    "command -v aq-worker > worker-path",
    "aq-worker --version > worker-version",
    "aq-worker harness-checkpoint --help > checkpoint-help",
    "aq-worker harness-checkpoint --wait-id \"$AQ_FIXTURE_WAIT\" </dev/null > checkpoint-idle",
    "while [ \"${AQ_FIXTURE_AWAIT_CHECKPOINT:-}\" = 1 ] && [ ! -f checkpoint-requested ]; do sleep .05; done",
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

struct CheckpointRetention(aq_lifecycle_protocol::Binding);
impl aq_node_service::artifacts::ArtifactRoutes for CheckpointRetention {
    async fn begin(
        &self,
        request: &aq_node_service::artifacts::BeginArtifact,
    ) -> anyhow::Result<aq_node_service::artifacts::ArtifactTransferStatus> {
        use aq_lifecycle_protocol::{ArtifactRole, Digest, RetentionReceipt, SummaryClaim, Text};
        assert_eq!(request.attempt_id, self.0.attempt_id);
        assert_eq!(request.role, ArtifactRole::Checkpoint);
        let summary: SummaryClaim = serde_json::from_value(json!({
            "text": "checkpoint fixture", "context_references": [], "pending_operation_ids": []
        }))
        .unwrap();
        let bytes = serde_json::to_vec(&summary).unwrap();
        assert_eq!(request.bytes, bytes.len() as u64);
        assert_eq!(request.artifact.digest, Digest::of(&bytes));
        Ok(aq_node_service::artifacts::ArtifactTransferStatus {
            transfer_id: Uuid::new_v4(),
            offset: request.bytes,
            bytes: request.bytes,
            state: "retained".into(),
            receipt: Some(RetentionReceipt {
                receipt_id: Uuid::new_v4(),
                owner: Text::new("fixture archive").unwrap(),
                binding_digest: aq_lifecycle_protocol::canonical_digest(&self.0).unwrap(),
                artifact: request.artifact.clone(),
                role: request.role.clone(),
                bytes: request.bytes,
                retained_at_ms: 1,
                retained_until_ms: 2,
            }),
        })
    }

    async fn chunk(
        &self,
        _: Uuid,
        _: Uuid,
        _: u64,
        _: &[u8],
    ) -> anyhow::Result<aq_node_service::artifacts::ArtifactTransferStatus> {
        panic!("the captured summary already has a retention receipt")
    }

    async fn commit(
        &self,
        _: Uuid,
        _: &aq_node_service::artifacts::CommitArtifact,
    ) -> anyhow::Result<aq_node_service::artifacts::ArtifactTransferStatus> {
        panic!("the captured summary already has a retention receipt")
    }
}
impl aq_node_service::agent_checkpoint::CheckpointRoutes for CheckpointRetention {
    async fn effects(
        &self,
        _: &aq_node_service::agent_checkpoint::EffectsRequest,
    ) -> anyhow::Result<aq_node_service::agent_checkpoint::EffectsResponse> {
        panic!("this server fixture serves the harness checkpoint")
    }
}

struct FixtureIssuer;
impl aq_agent_channel::CredentialIssuer for FixtureIssuer {
    fn issue(&self, previous: u64) -> aq_agent_channel::IssueFuture<'_> {
        Box::pin(async move {
            Ok(aq_agent_channel::Issued {
                token: format!("{}{}", aq_agent_channel::CREDENTIAL_PREFIX, "t".repeat(43)).into(),
                version: previous + 1,
                expires_at_ms: aq_handoff_note::now_ms() + 60_000,
            })
        })
    }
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
    use aq_agent_channel::{AgentChannel, ChannelConfig};
    use aq_lifecycle_protocol::{Message, Packet, SessionIdentity};
    use aq_node_service::agent_checkpoint::HarnessLifecycle;
    use aq_worker::hibernation::{AgentLifecycle, CheckpointRequest, HarnessCheckpoint, InputGate};
    use aq_worker::sandbox_driver::DriverHarness;
    use std::sync::Arc;

    let worker = checkpoint_host_worker();
    for harness in [DriverHarness::Claude, DriverHarness::Codex] {
        let dir = tempfile::tempdir().unwrap();
        let channels = dir.path().join("channels");
        std::fs::create_dir(&channels).unwrap();
        let owner = owner(1, 2, 3);
        let attempt = owner.attempt_id;
        let wait = Uuid::new_v4();
        let fixture: Value = serde_json::from_str(include_str!(
            "../../../aq-lifecycle-protocol/artifacts/fixtures.json"
        ))
        .unwrap();
        let packet: Packet = serde_json::from_value(fixture["valid_packets"][2].clone()).unwrap();
        let Message::Suspend(mut intent) = packet.body.message else {
            unreachable!()
        };
        intent.binding.attempt_id = attempt;
        if let SessionIdentity::Remote {
            node_id,
            boot_id,
            attempt_id,
            ..
        } = &mut intent.binding.session
        {
            (*node_id, *boot_id, *attempt_id) = (owner.node_id, owner.boot_id, attempt);
        }
        intent.continuation.wait.wait_id = wait;
        let journal = dir.path().join("input");
        let endpoint =
            Arc::new(HarnessCheckpoint::open(&journal, intent.binding.clone(), vec![]).unwrap());
        let channel = AgentChannel::open(
            ChannelConfig {
                attempt_id: attempt,
                directory: channels.join(attempt.to_string()),
                origin: "http://127.0.0.1:9".into(),
                access: None,
                not_after_ms: aq_handoff_note::now_ms() + 60_000,
            },
            Arc::new(FixtureIssuer),
        )
        .await
        .unwrap();
        channel.set_suspension(endpoint.clone()).unwrap();
        let launch = run_driver(DONE, &[], (b"", b""), |config| {
            checkpoint_fixture(config, harness, channels.clone(), &worker, wait);
            config
                .environment
                .insert("AQ_FIXTURE_AWAIT_CHECKPOINT".into(), "1".into());
        })
        .await;
        assert_eq!(launch.code, 0);
        let name = owner.deterministic_name();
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
        let child = tokio::process::Command::new("/bin/bash")
            .arg("-c")
            .arg(rebase(command))
            .kill_on_drop(true)
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap();
        let idle = local.join("work/checkpoint-idle");
        bounded(async {
            while std::fs::read_to_string(&idle).as_deref().ok()
                != Some("No checkpoint requested for this wait.\n")
            {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        let now = aq_handoff_note::now_ms();
        intent.issued_at_ms = now;
        intent.deadline_ms = now + 10_000;
        let request = CheckpointRequest::for_intent(&intent).unwrap();
        let gate = InputGate::new(&journal).unwrap();
        let operation = Uuid::new_v4();
        gate.admit(operation).unwrap();
        let checkpoint = tokio::task::spawn_blocking(move || {
            let mut lifecycle =
                HarnessLifecycle::new(endpoint, CheckpointRetention(intent.binding)).unwrap();
            let receipt = lifecycle.request_checkpoint(&request).unwrap().unwrap();
            assert_eq!(receipt.artifact.id, request.artifact_id);
            lifecycle.close_input().unwrap()
        });
        bounded(async {
            while !gate.quiescing().unwrap() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        std::fs::write(local.join("work/checkpoint-requested"), "").unwrap();
        let output = bounded(child.wait_with_output()).await.unwrap();
        assert!(
            output.status.success(),
            "runner stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_checkpoint_exchange(&local.join("work"), &worker, mounted.to_str().unwrap());
        assert_eq!(
            bounded(checkpoint)
                .await
                .unwrap()
                .last_accepted_operation_id,
            Some(operation)
        );
        assert!(gate.admit(Uuid::new_v4()).is_err());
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
