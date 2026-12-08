use aq_antigravity_mapper::docker_local as agy;
use aq_worker::sandbox_driver::{DriverConfig, DriverHarness};
use std::path::Path;

const AGY_EVENTS: &str = include_str!(
    "../../../../docs/implementation/evidence/antigravity-cli-1.5.25/streams/02-text-pinned-model.stream.jsonl"
);
const AGY_RESULT: &str = "Fixed.\nOutcome: done\nChanges: fixture-output; Checks: none; Limits: none";

fn agy_settings(confinement: &str) -> (aq_session_protocol::HarnessSettings, aq_session_protocol::ModelSettings) {
    use aq_session_protocol::Text;
    let (mut harness, mut model) = opencode_settings(confinement);
    harness.harness = Text::new("antigravity").unwrap();
    harness.cli_version = Text::new(aq_antigravity_mapper::ANTIGRAVITY_CLI_VERSION).unwrap();
    model.provider = Text::new("google").unwrap();
    model.model = Text::new("gemini-3.8-flash-medium").unwrap();
    model.reasoning = Text::new("default").unwrap();
    (harness, model)
}

#[test]
fn antigravity_selection_refuses_missing_host_material_and_native_confinement() {
    use aq_session_protocol::{CONTAINER_CONFINEMENT_CAPABILITY, NATIVE_CONFINEMENT_CAPABILITY};
    use aq_worker::native::launch::claude_docker::{DockerHarness, select_harness};
    assert_eq!(
        select_harness("antigravity", false, false, true).unwrap(),
        DockerHarness::Antigravity
    );
    assert!(select_harness("antigravity", true, true, false).is_err());
    let bad_host = agy::AntigravityDockerHost { executable: "/usr/bin/agy".into() };
    assert!(bad_host.validate().is_err());
    let fixture_key = ["fixture", "google", "key"].join("-");
    for count in [0, 1, 2] {
        assert_eq!(agy::material(&vec![&fixture_key; count]).is_ok(), count == 1);
    }
    assert!(aq_antigravity_mapper::gemini_proxy::parse_key(fixture_key.as_bytes()).is_ok());
    assert!(aq_antigravity_mapper::gemini_proxy::parse_key(br#"{"type":"oauth"}"#).is_err());
    let (harness, model) = agy_settings(CONTAINER_CONFINEMENT_CAPABILITY);
    assert!(agy::arguments(&harness, &model, true).is_ok());
    assert!(agy::arguments(&harness, &model, false).is_err());
    let (harness, model) = agy_settings(NATIVE_CONFINEMENT_CAPABILITY);
    assert!(agy::arguments(&harness, &model, true).is_err());
}

fn antigravity_driver_config(config: &mut DriverConfig) {
    let (harness, model) = agy_settings(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY);
    config.harness = DriverHarness::Antigravity;
    config.arguments = agy::arguments(&harness, &model, true).unwrap();
    config.executable = aq_antigravity_mapper::EXECUTABLE.into();
    config.environment = [("PATH".into(), "/usr/local/bin:/usr/bin:/bin".into())].into();
    config.docker_local.transcript.as_mut().unwrap().1 = config.harness.transcript_dir().into();
}

#[test]
fn antigravity_driver_refuses_caller_credentials_and_wildcard_environment_overrides() {
    let socket = owned_socket();
    let root = tempfile::tempdir().unwrap();
    let base = base_config(&socket, &root, &root);
    let mut config = fixture_driver_config(base, root.path().into(), root.path().join("token"));
    config.docker_local.transcript = Some((root.path().join("transcript"), agy::TRANSCRIPT_DIR.into()));
    antigravity_driver_config(&mut config);
    assert!(aq_worker::sandbox_driver::input_entries(&config, b"prompt").is_ok());
    for name in aq_antigravity_mapper::FORBIDDEN_ENVIRONMENT {
        let name = name.replace('*', "ENDPOINT");
        config.environment.insert(name.clone(), "override".into());
        assert!(aq_worker::sandbox_driver::input_entries(&config, b"prompt").is_err(), "{name}");
        config.environment.remove(&name);
    }
}

fn agy_install_fixture_key(config: &DriverConfig, key: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::remove_file(&config.token_file).unwrap();
    aq_sandbox_archive::private_write(&config.token_file, key.as_bytes()).unwrap();
    assert_eq!(std::fs::metadata(&config.token_file).unwrap().permissions().mode() & 0o777, 0o600);
    assert_ne!(config.token_file.parent().unwrap(), config.workspace);
}

fn agy_fixture_events() -> String {
    AGY_EVENTS.lines().map(|line| {
        let mut event: Value = serde_json::from_str(line).unwrap();
        if event["event"] == "result" {
            event["result"]["response"] = AGY_RESULT.into();
        }
        format!("{event}\n")
    }).collect()
}

#[tokio::test]
async fn antigravity_driver_stages_only_capability_and_copies_back_on_completion_or_stop() {
    let key = ["leased", "google", "fixture", "key"].join("-");
    for stopped in [false, true] {
        let run = run_driver_with_docker(AGY_RESULT, &[], (b"", b""), |config, docker| {
            antigravity_driver_config(config);
            agy_install_fixture_key(config, &key);
            docker.on_start_write(&format!("{}/{}", agy::TRANSCRIPT_DIR, agy::TRANSCRIPT_FILE), agy_fixture_events().into_bytes());
            if stopped {
                docker.on_start_write("/aq/out/stop.json", b"{".to_vec());
                let (docker, docker_local, node) = (docker.clone(), config.docker_local.clone(), config.owner.node_id);
                tokio::spawn(async move {
                    let mut backend = DockerLocalBackend::connect(docker_local, docker).await.unwrap();
                    loop {
                        if let Some(running) = backend.list_owned(node).await.unwrap().into_iter()
                            .find(|entry| entry.state == SandboxState::Running) {
                            assert!(backend.stop(&running.sandbox).await.is_confirmed());
                            return;
                        }
                        tokio::time::sleep(Duration::from_millis(10)).await;
                    }
                });
            }
        }).await;
        assert_eq!(run.code, i32::from(stopped));
        assert_eq!(std::fs::read(run.dir.path().join("work/fixture-output")).unwrap(), b"fixture-complete\n");
        let container = run.docker.container(&run.docker.container_names()[0]).unwrap();
        assert_eq!(container.status, "exited");
        assert!(container.body.to_string().contains(agy::RUNNER));
        assert_eq!(container.body["HostConfig"]["NetworkMode"], "none");
        let material = &container.layer["/aq/private/material"];
        assert_eq!(material.mode & 0o777, 0o600);
        assert!(aq_antigravity_mapper::is_capability(std::str::from_utf8(&material.data).unwrap()));
        assert!(!container.body.to_string().contains(&key));
        for file in container.layer.values() {
            assert!(!file.data.windows(key.len()).any(|part| part == key.as_bytes()));
        }
        assert!(!String::from_utf8_lossy(&container.layer["/aq/in/env"].data).contains("GEMINI_API_KEY"));
        assert_eq!(container.layer[&format!("{}/{}", agy::TRANSCRIPT_DIR, agy::TRANSCRIPT_FILE)].data, agy_fixture_events().as_bytes());
    }
}

fn agy_runner_paths(root: &Path) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    (root.join("work"), root.join("home"), root.join("settings"), root.join("events"))
}

#[tokio::test]
async fn antigravity_fake_cli_process() {
    let Some(root) = std::env::var_os("AQ_TEST_ANTIGRAVITY_ROOT").map(PathBuf::from) else {
        return;
    };
    let (work, home, settings, events) = agy_runner_paths(&root);
    let paths = aq_antigravity_mapper::AntigravityPaths {
        workspace: &work,
        private_home: &home,
        settings_dir: &settings,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let proxy = tokio::net::UnixListener::bind(events.join(agy::SOCKET)).unwrap();
    let peer = tokio::spawn(async move {
        let (mut stream, _) = proxy.accept().await.unwrap();
        let mut request = [0; 6];
        stream.read_exact(&mut request).await.unwrap();
        assert_eq!(&request, b"probe\n");
        stream.write_all(b"ready\n").await.unwrap();
    });
    let authority = std::fs::read_to_string(root.join("authority")).unwrap();
    assert_eq!(agy::run_at(&root, paths, &events, &authority).await.unwrap(), 0);
    peer.await.unwrap();
}

#[test]
fn antigravity_runner_executes_fake_cli_and_container_stop_ends_its_process_tree() {
    use std::{fs, os::unix::{fs::PermissionsExt, process::CommandExt}, process::Command};
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("Antigravity runner fixture requires root for the qualified settings layout");
        return;
    }
    for cancel in [false, true] {
        let temp = tempfile::tempdir_in("/run").unwrap();
        let root = temp.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["in", "private", "work", "events"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(root.join("authority"), port.local_addr().unwrap().to_string()).unwrap();
        drop(port);
        let capability = format!("{}{}", aq_antigravity_mapper::CAPABILITY_PREFIX, "b".repeat(64));
        write_private_fixture(&root.join("private/material"), capability.as_bytes());
        fs::write(root.join("recording"), agy_fixture_events()).unwrap();
        let fake = root.join("fake-agy");
        let script = r#"#!/bin/bash
set -eu
test "$1" = --input-format
test "$2" = stream-json
test "$3" = --output-format
test "$4" = stream-json
test "$AGY_CLI_DISABLE_AUTO_UPDATE" = true
test -n "$GEMINI_API_KEY"
test ! -e ../private/material
test "$PWD" = "$(dirname "$HOME")/work"
authority=${GOOGLE_GEMINI_BASE_URL#http://}
exec 4<>"/dev/tcp/${authority%:*}/${authority##*:}"
printf 'probe\n' >&4
read -r -u 4 response
test "$response" = ready
exec 4>&-
cat > ../prompt-received
printf 'fixture-complete\n' > fixture-output
if test -e ../cancel; then
    head -n 1 ../recording
    sleep 600 & echo "$!" > ../child
    wait
else
    cat ../recording
fi
"#;
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let (harness, model) = agy_settings(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY);
        let mut args = agy::arguments(&harness, &model, true).unwrap();
        *args.last_mut().unwrap() = root.join("settings/settings.json").display().to_string();
        fs::write(root.join("in/args"), args.join("\n")).unwrap();
        fs::write(root.join("in/env"), "PATH=/usr/bin:/bin\n").unwrap();
        fs::write(root.join("in/executable"), fake.as_os_str().as_encoded_bytes()).unwrap();
        fs::write(root.join("in/prompt"), "Edit the workspace.\n").unwrap();
        if cancel {
            fs::write(root.join("cancel"), b"").unwrap();
        }
        let mut child = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "antigravity_fake_cli_process"])
            .env("AQ_TEST_ANTIGRAVITY_ROOT", root)
            .process_group(0)
            .spawn().unwrap();
        let events = root.join("events").join(agy::TRANSCRIPT_FILE);
        if cancel {
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            let pid = loop {
                if let Ok(pid) = fs::read_to_string(root.join("child")).unwrap_or_default().trim().parse::<i32>()
                    && fs::metadata(&events).is_ok_and(|file| file.len() > 0) {
                    break pid;
                }
                if std::time::Instant::now() >= deadline {
                    unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
                    child.wait().unwrap();
                    panic!("fake Antigravity CLI did not start");
                }
                std::thread::sleep(Duration::from_millis(10));
            };
            assert_eq!(unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) }, 0);
            assert!(!child.wait().unwrap().success());
            let deadline = std::time::Instant::now() + Duration::from_secs(10);
            while fs::read_to_string(format!("/proc/{pid}/stat")).is_ok_and(|stat| {
                stat.rsplit(')').next().is_some_and(|state| !state.trim_start().starts_with('Z'))
            }) {
                assert!(std::time::Instant::now() < deadline, "CLI child survived stop");
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(!root.join("out/stop.json").exists());
            assert_eq!(fs::read_to_string(events).unwrap().lines().count(), 1);
        } else {
            assert!(child.wait().unwrap().success());
            assert_eq!(fs::read_to_string(events).unwrap(), agy_fixture_events());
            let marker = fs::read(root.join("out/stop.json")).unwrap();
            let stream = aq_handoff_note::harness::stop_stream(&marker).unwrap();
            assert_eq!(aq_handoff_note::final_text(&stream).as_deref(), Some(AGY_RESULT));
        }
        assert!(!root.join("private/material").exists());
        assert!(fs::read_dir(root.join("home")).unwrap().next().is_none());
        let prompt: Value = serde_json::from_slice(&fs::read(root.join("prompt-received")).unwrap()).unwrap();
        assert_eq!(prompt, json!({"event":"user","message":{"content":"Edit the workspace.\n"}}));
        assert_eq!(fs::read(root.join("work/fixture-output")).unwrap(), b"fixture-complete\n");
    }
}
