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

fn agy_fixture_login(email: &str, expiry: &str) -> Vec<u8> {
    json!({
        "auth_method": "consumer",
        "id_token_email": email,
        "token": {
            "access_token": Uuid::new_v4().simple().to_string(),
            "refresh_token": Uuid::new_v4().simple().to_string(),
            "token_type": "Bearer",
            "expiry": expiry,
            "expires_in": 3599,
        }
    })
    .to_string()
    .into_bytes()
}

#[tokio::test]
async fn antigravity_driver_stages_login_and_blocks_refreshed_secrets_in_copy_back() {
    use aq_antigravity_mapper::{login, login_egress};
    let leased = agy_fixture_login("fixture@example.invalid", "2026-12-10T06:00:00+02:00");
    let refreshed = agy_fixture_login("fixture@example.invalid", "2026-12-10T05:00:00Z");
    let secrets = login::Login::parse(&refreshed).unwrap().secrets();
    for leak in [false, true] {
        let run = run_driver_with_docker(AGY_RESULT, &[], (b"", b""), |config, docker| {
            antigravity_driver_config(config);
            std::fs::remove_file(&config.token_file).unwrap();
            write_private_fixture(&config.token_file, &leased);
            docker.on_start_write(login::FILE, refreshed.clone());
            let output = if leak { secrets[1].to_vec() } else { b"fixture-complete\n".to_vec() };
            docker.on_start_write("/aq/work/fixture-output", output);
        })
        .await;
        assert_eq!(run.code, i32::from(leak));
        assert_eq!(run.dir.path().join("work/fixture-output").exists(), !leak);
        let container = run.docker.container(&run.docker.container_names()[0]).unwrap();
        assert_eq!(container.body["HostConfig"]["NetworkMode"], "none");
        assert_eq!(
            container.body["HostConfig"]["ExtraHosts"],
            json!(["daily-cloudcode-pa.googleapis.com:127.0.0.2", "oauth2.googleapis.com:127.0.0.3"]),
        );
        assert_eq!(
            container.body["HostConfig"]["Sysctls"],
            json!({ "net.ipv4.ip_unprivileged_port_start": "0" }),
        );
        let material = &container.layer["/aq/private/material"];
        assert_eq!(material.mode & 0o777, 0o600);
        assert!(material.data == leased);
        let transcript = run.dir.path().join("private/transcript");
        assert!(!transcript.join(agy::SOCKET).exists());
        assert!(transcript.join(login_egress::SOCKET).exists());
    }
}

#[tokio::test]
async fn antigravity_writes_back_only_the_newer_login_for_the_leased_account() {
    use aq_agent_channel::login::{LEASE_FILE, LoginLease, WriteBack};
    use aq_antigravity_mapper::login;
    use aq_worker::native::runner::write_back_login;

    let email = "fixture@example.invalid";
    let leased = agy_fixture_login(email, "2026-12-10T06:00:00+02:00");
    let refreshed = agy_fixture_login(email, "2026-12-10T05:00:00Z");
    let lease = LoginLease::of(&leased, json!({}), json!({}), Uuid::from_u128(9), 3).unwrap();
    assert!(agy::credential_lease(&leased, || Ok(None)).is_err());
    assert!(agy::credential_lease(b"fixture-key", || unreachable!()).unwrap().is_none());
    assert_eq!(agy::credential_lease(&leased, || Ok(Some(lease.clone()))).unwrap(), Some(lease.clone()));
    let driver = tempfile::tempdir().unwrap();
    write_private_fixture(&driver.path().join(LEASE_FILE), &serde_json::to_vec(&lease).unwrap());
    write_private_fixture(&driver.path().join("driver.json"), br#"{"harness":"antigravity"}"#);
    let (link, uploads) = login_writeback_receiver().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, axum::Router::new()).await.unwrap() });
    let bearer = Uuid::new_v4().simple().to_string();
    let refused = aq_agent_channel::NodeLink::new(&origin, &bearer, None, None).unwrap();

    for (held, expected) in [
        (refreshed.clone(), Some(WriteBack::Accepted(4))),
        (leased, None),
        (agy_fixture_login(email, "2026-12-10T05:00:00+01:00"), None),
        (agy_fixture_login("other@example.invalid", "2026-12-10T05:00:00Z"), None),
        (b"{}".to_vec(), None),
    ] {
        let docker = ScriptedDocker::new().runner(Runner::StaysRunning);
        docker.on_start_write(login::FILE, held);
        let mut h = harness_with(docker, |_| {}).await;
        let sandbox = h.backend.create(&self::request(1, 2, 3)).await.unwrap();
        h.backend.deliver_private_material(&sandbox, PrivateMaterial::new(b"fixture".to_vec())).await.unwrap();
        h.backend.start_runner(&sandbox).await.unwrap();
        assert!(h.backend.stop(&sandbox).await.is_confirmed());
        let ids = (Uuid::from_u128(1), Uuid::from_u128(3));
        assert_eq!(write_back_login(&mut h.backend, ids, driver.path(), &link).await.unwrap(), expected);
        if expected.is_some() {
            assert!(write_back_login(&mut h.backend, ids, driver.path(), &refused).await.is_err());
            assert!(driver.path().join(aq_handoff_note::PRESERVED_MARKER).exists());
        }
    }
    assert!(*uploads.lock().unwrap() == vec![refreshed]);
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
        assert!(container.body["HostConfig"]["ExtraHosts"].is_null());
        assert!(container.body["HostConfig"]["Sysctls"].is_null());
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
    let authority = std::fs::read_to_string(root.join("authority")).unwrap();
    let port = authority.parse::<std::net::SocketAddr>().unwrap().port();
    let login = root.join("login-fixture").exists();
    let socket = if login { aq_antigravity_mapper::login_egress::SOCKET } else { agy::SOCKET };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let proxy = tokio::net::UnixListener::bind(events.join(socket)).unwrap();
    let peer = tokio::spawn(async move {
        for index in 0..if login { 2 } else { 1 } {
            let (mut stream, _) = proxy.accept().await.unwrap();
            if login {
                assert_eq!(stream.read_u8().await.unwrap(), index);
            }
            let mut request = [0; 6];
            stream.read_exact(&mut request).await.unwrap();
            assert_eq!(&request, b"probe\n");
            stream.write_all(b"ready\n").await.unwrap();
        }
    });
    let result = agy::run_at(&root, paths, &events, &authority, port).await;
    if root.join("leak").exists() || root.join("structured-error").exists() {
        assert!(result.unwrap_err().to_string().contains("transcript withheld"));
    } else {
        let failure = std::fs::read_to_string(root.join("failure")).unwrap_or_default();
        let expected = if failure.starts_with("missing-") { 1 } else if !failure.is_empty() { 2 } else { 0 };
        assert_eq!(result.unwrap(), expected);
    }
    peer.await.unwrap();
}

#[test]
fn antigravity_runner_executes_fake_cli_and_container_stop_ends_its_process_tree() {
    run_agy_fixtures(&[
        (false, false, false, None),
        (false, true, false, None),
        (true, false, true, None),
        (false, false, false, Some("structured")),
        (true, false, false, Some("structured")),
        (false, false, false, Some("stderr")),
    ]);
}

#[test]
fn antigravity_runner_reports_typed_failure_for_exit_zero_without_final_message() {
    run_agy_fixtures(&[
        (false, false, false, Some("missing-terminal")),
        (false, false, false, Some("missing-response")),
        (false, false, false, Some("missing-blank")),
        (true, false, false, Some("missing-terminal")),
        (true, false, false, Some("missing-response")),
        (true, false, false, Some("missing-blank")),
    ]);
}

#[test]
fn antigravity_login_delivers_usage_before_publication_and_replays_once() {
    run_agy_fixtures(&[(true, false, false, None), (true, true, false, None)]);
}

fn run_agy_fixtures(cases: &[(bool, bool, bool, Option<&str>)]) {
    use std::{fs, os::unix::{fs::PermissionsExt, process::CommandExt}, process::{Command, Stdio}};
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("Antigravity runner fixture requires root for the qualified settings layout");
        return;
    }
    for &(login, cancel, leak, failure) in cases {
        let live = login && !leak && failure.is_none();
        let temp = tempfile::tempdir_in("/run").unwrap();
        let root = temp.path();
        fs::set_permissions(root, fs::Permissions::from_mode(0o755)).unwrap();
        for name in ["in", "private", "work", "events"] {
            fs::create_dir(root.join(name)).unwrap();
        }
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        fs::write(root.join("authority"), port.local_addr().unwrap().to_string()).unwrap();
        fs::write(root.join("port"), port.local_addr().unwrap().port().to_string()).unwrap();
        drop(port);
        let capability = format!("{}{}", aq_antigravity_mapper::CAPABILITY_PREFIX, "b".repeat(64));
        let material = if login {
            fs::write(root.join("login-fixture"), b"").unwrap();
            write_private_fixture(
                &root.join("refreshed"),
                &agy_fixture_login("fixture@example.invalid", "2026-12-10T05:00:00Z"),
            );
            agy_fixture_login("fixture@example.invalid", "2026-12-10T04:00:00Z")
        } else {
            capability.into_bytes()
        };
        write_private_fixture(&root.join("private/material"), &material);
        if login {
            write_private_fixture(&root.join("leased"), &material);
        }
        let mut recording = agy_fixture_events();
        let observations = live.then(|| {
            recording = recording.replace("gemini-3.8-flash-medium", LOGIN_MODEL);
            if cancel {
                let current = fs::read(root.join("refreshed")).unwrap();
                let current = aq_antigravity_mapper::login::Login::parse(&current).unwrap();
                recording = recording.replace("Done: stub reply.", current.tokens()[0]);
            }
            fs::write(root.join("observe"), b"").unwrap();
            LoginObservations::start(root)
        });
        fs::write(root.join("recording"), &recording).unwrap();
        let fake = root.join("fake-agy");
        let script = r#"#!/bin/bash
set -eu
test "$1" = --input-format
test "$2" = stream-json
test "$3" = --output-format
test "$4" = stream-json
test "$AGY_CLI_DISABLE_AUTO_UPDATE" = true
test ! -e ../private/material
test "$PWD" = "$(dirname "$HOME")/work"
if test -e ../login-fixture; then
    test -z "${GEMINI_API_KEY+x}${GOOGLE_GEMINI_BASE_URL+x}"
    test -z "${HTTPS_PROXY+x}${http_proxy+x}${HTTP_PROXY+x}${ALL_PROXY+x}"
    token_file="$HOME/.gemini/antigravity-cli/antigravity-oauth-token"
    test "$(stat -c %a "$token_file")" = 600
    test "$(stat -c %a "$HOME")" = 700
    test -f "${11}"
    test "$(grep -c modelProvider "${11}" || :)" = 0
    cmp -s ../leased "$token_file"
    port=$(cat ../port)
    for ip in 127.0.0.2 127.0.0.3; do
        exec 4<>"/dev/tcp/$ip/$port"
        printf 'probe\n' >&4
        read -r -u 4 response
        test "$response" = ready
        exec 4>&-
    done
    cp ../refreshed "$token_file"
    if test -e ../leak; then
        cat "$token_file"
        printf '\n'
    fi
else
    test -n "$GEMINI_API_KEY"
    test -z "${HTTPS_PROXY+x}"
    test "$(grep -c '"modelProvider":"gemini"' "${11}")" = 1
    authority=${GOOGLE_GEMINI_BASE_URL#http://}
    exec 4<>"/dev/tcp/${authority%:*}/${authority##*:}"
    printf 'probe\n' >&4
    read -r -u 4 response
    test "$response" = ready
    exec 4>&-
fi
cat > ../prompt-received
if test -e ../failure; then
    if [[ "$(cat ../failure)" = missing-* ]]; then
        printf 'fixture-complete\n' > fixture-output
        head -n 3 ../recording
        case "$(cat ../failure)" in
            missing-response) printf '%s\n' '{"event":"result","result":{"status":"SUCCESS"}}' ;;
            missing-blank) printf '%s\n' '{"event":"result","result":{"status":"SUCCESS","response":"  \n"}}' ;;
        esac
        exit 0
    elif test "$(cat ../failure)" = structured; then
        if test -e ../structured-error; then
            cat ../structured-error
        else
            printf '%s\n' '{"event":"result","result":{"status":"ERROR","response":"","error":{"message":"invalid model selection: unknown model"}}}'
        fi
        printf 'less useful stderr\n' >&2
    else
        printf 'invalid model selection: unknown model\n' >&2
    fi
    exit 2
fi
printf 'fixture-complete\n' > fixture-output
if test -e ../observe; then
    head -n 3 ../recording
    cat ../leased ../refreshed >&2
    printf '\n' >&2
    while ! test -e ../release; do sleep 0.01; done
    tail -n 1 ../recording
elif test -e ../cancel; then
    head -n 1 ../recording
    sleep 600 & echo "$!" > ../child
    wait
else
    cat ../recording
fi
"#;
        fs::write(&fake, script).unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
        let (harness, mut model) = agy_settings(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY);
        if live {
            model.model = LOGIN_MODEL.try_into().unwrap();
        }
        let mut args = agy::arguments(&harness, &model, true).unwrap();
        *args.last_mut().unwrap() = root.join("settings/settings.json").display().to_string();
        fs::write(root.join("in/args"), args.join("\n")).unwrap();
        let environment = if login {
            "PATH=/usr/bin:/bin\nHTTPS_PROXY=http://127.0.0.1:1\nhttp_proxy=http://127.0.0.1:1\n"
        } else {
            "PATH=/usr/bin:/bin\n"
        };
        fs::write(root.join("in/env"), environment).unwrap();
        fs::write(root.join("in/executable"), fake.as_os_str().as_encoded_bytes()).unwrap();
        fs::write(root.join("in/prompt"), "Edit the workspace.\n").unwrap();
        if let Some(failure) = failure {
            fs::write(root.join("failure"), failure).unwrap();
        }
        let mut secrets = Vec::new();
        if login && failure == Some("structured") {
            let refreshed = fs::read(root.join("refreshed")).unwrap();
            secrets = aq_antigravity_mapper::login::Login::parse(&refreshed).unwrap().secrets();
            let secret = std::str::from_utf8(&secrets[0]).unwrap();
            let message = format!("invalid model selection: unknown model {secret} {}", "é".repeat(1000));
            let event = json!({"event":"result", "result":{"status":"ERROR", "error":{"message":message}}});
            write_private_fixture(&root.join("structured-error"), format!("{event}\n").as_bytes());
        }
        if cancel {
            fs::write(root.join("cancel"), b"").unwrap();
        }
        if leak {
            fs::write(root.join("leak"), b"").unwrap();
        }
        let mut command = Command::new(std::env::current_exe().unwrap());
        command.args(["--exact", "antigravity_fake_cli_process"])
            .env("AQ_TEST_ANTIGRAVITY_ROOT", root)
            .process_group(0);
        if failure.is_some() || live {
            command.arg("--nocapture").stdout(Stdio::piped()).stderr(Stdio::piped());
        }
        let mut child = command.spawn().unwrap();
        let events = root.join("events").join(agy::TRANSCRIPT_FILE);
        if let Some(observations) = observations {
            let delivered = observations.usage();
            let running = child.try_wait().unwrap().is_none();
            let unpublished = !events.exists() && !root.join("out/stop.json").exists();
            if cancel || delivered.is_err() {
                unsafe { libc::kill(-(child.id() as i32), libc::SIGTERM) };
            } else {
                fs::write(root.join("release"), b"").unwrap();
            }
            let output = child.wait_with_output().unwrap();
            delivered.expect("no live login usage before publication");
            assert!(running && unpublished);
            assert_eq!(output.status.success(), !cancel);
            if cancel {
                assert!(!events.exists() && !root.join("out/stop.json").exists());
            } else {
                assert_eq!(fs::read_to_string(&events).unwrap(), recording);
                let marker = fs::read(root.join("out/stop.json")).unwrap();
                let stream = aq_handoff_note::harness::stop_stream(&marker).unwrap();
                assert_eq!(aq_handoff_note::final_text(&stream).as_deref(), Some(AGY_RESULT));
            }
            observations.finish(root, cancel, output);
        } else if cancel {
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
        } else if failure.is_some_and(|failure| failure.starts_with("missing-")) {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success(), "{output:?}");
            let marker = fs::read(root.join("out/stop.json")).unwrap();
            let stream = aq_handoff_note::harness::stop_stream(&marker).unwrap();
            let result: Value = serde_json::from_slice(&stream).unwrap();
            assert_eq!(result["subtype"], "error_missing_final_message");
            assert_eq!(result["is_error"], true);
            assert!(aq_handoff_note::final_text(&stream).unwrap().contains("missing_final_message"));
            assert!(aq_handoff_note::proven_success(&stream, Some(0), &[]).is_err());
            let diagnostic = aq_sandbox_archive::cli_error::failure_stream(&stream, b"", Some(0), &[]).unwrap();
            assert!(aq_handoff_note::final_text(&diagnostic).unwrap().contains("missing_final_message"));
            assert!(aq_handoff_note::proven_success(&diagnostic, Some(0), &[]).is_err());
            assert!(events.exists());
            assert_eq!(fs::read(root.join("work/fixture-output")).unwrap(), b"fixture-complete\n");
        } else if let Some(failure) = failure {
            let output = child.wait_with_output().unwrap();
            assert!(output.status.success());
            let stream = if failure == "structured" {
                aq_handoff_note::harness::stop_stream(&fs::read(root.join("out/stop.json")).unwrap()).unwrap()
            } else {
                assert!(!root.join("out/stop.json").exists());
                Vec::new()
            };
            let stream = aq_sandbox_archive::cli_error::failure_stream(&stream, &output.stderr, Some(2), &secrets).unwrap();
            let text = aq_handoff_note::final_text(&stream).unwrap();
            if login {
                assert!(!events.exists());
                assert!(text.starts_with("invalid model selection: unknown model *****"));
                assert!(!text.contains(std::str::from_utf8(&secrets[0]).unwrap()));
                assert!(text.ends_with(" [clipped]"));
                assert!(text.len() <= aq_sandbox_archive::cli_error::ERROR_BYTES);
            } else {
                assert_eq!(text, "invalid model selection: unknown model");
            }
            assert!(aq_handoff_note::proven_success(&stream, Some(2), &[]).is_err());
        } else if leak {
            assert!(child.wait().unwrap().success());
            assert!(!events.exists());
            assert!(!root.join("out/stop.json").exists());
        } else {
            assert!(child.wait().unwrap().success());
            assert_eq!(fs::read_to_string(events).unwrap(), agy_fixture_events());
            let marker = fs::read(root.join("out/stop.json")).unwrap();
            let stream = aq_handoff_note::harness::stop_stream(&marker).unwrap();
            assert_eq!(aq_handoff_note::final_text(&stream).as_deref(), Some(AGY_RESULT));
        }
        assert!(!root.join("private/material").exists());
        if login {
            let relative = aq_antigravity_mapper::login::RELATIVE_FILE;
            assert!(fs::read(root.join("home").join(relative)).unwrap() == fs::read(root.join("refreshed")).unwrap());
        } else {
            assert!(fs::read_dir(root.join("home")).unwrap().next().is_none());
        }
        let prompt: Value = serde_json::from_slice(&fs::read(root.join("prompt-received")).unwrap()).unwrap();
        assert_eq!(prompt, json!({"event":"user","message":{"content":"Edit the workspace.\n"}}));
        if failure.is_none() {
            assert_eq!(fs::read(root.join("work/fixture-output")).unwrap(), b"fixture-complete\n");
        }
    }
}

const LOGIN_MODEL: &str = "gemini-4-neon-high";

struct LoginObservations {
    node: aq_observation_store::node::Node,
    handle: aq_observation_store::node::SourceHandle,
    events: std::sync::mpsc::Receiver<aq_lifecycle_protocol::ObservationRecord>,
    replay: std::sync::mpsc::Receiver<()>,
    captured: std::sync::mpsc::Receiver<Vec<u8>>,
}

impl LoginObservations {
    fn start(root: &Path) -> Self {
        use aq_admission::observation_source;
        use aq_worker::native::launch::claude_docker::observe;

        let entry = reference_entry();
        let mut offer = observation_offer(&entry, 88, "antigravity", true);
        let m = &mut offer.manifest;
        let (harness, model) = agy_settings(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY);
        m.harness.cli_version = harness.cli_version;
        for cap in m
            .harness
            .required_capabilities
            .iter_mut()
            .chain(&mut offer.required_capabilities)
        {
            if cap.id.as_str() == aq_session_protocol::NATIVE_CONFINEMENT_CAPABILITY {
                *cap = harness.required_capabilities[0].clone();
            }
        }
        m.terminal.input_enabled = false;
        m.model = model;
        m.model.max_output_tokens = m.context.reserved_output_tokens;
        m.model.model = LOGIN_MODEL.try_into().unwrap();
        agy::validate_manifest(m).unwrap();
        offer.binding.launch_manifest_digest = aq_session_protocol::canonical_digest(m).unwrap();
        let source = observation_source::source_id(offer.binding.attempt_id, 1, &entry).unwrap();
        let capabilities: Value = serde_json::from_str(include_str!(
            "../../../aq-observation-engine/artifacts/capabilities.json"
        ))
        .unwrap();
        let pin = capabilities["parsers"]
            .as_array()
            .unwrap()
            .iter()
            .find(|p| p["harness"] == "antigravity")
            .unwrap();
        let (accepted, events) = std::sync::mpsc::channel();
        let (replayed, replay) = std::sync::mpsc::channel();
        let (output, captured) = std::sync::mpsc::channel();
        let ledger = ObservationLedger {
            source,
            binding: aq_admission::transport::lifecycle_binding(&offer).unwrap(),
            parser: serde_json::from_value(pin["parser"].clone()).unwrap(),
            through: 0,
            lost: None,
            accepted,
            replayed,
            output,
        };
        let node = observation_node(root, Some(ledger));
        let account = |p: &str| (p == "google").then(|| "leased-account".into());
        let missing = observation_offer(&entry, 88, "antigravity", false);
        assert!(
            observe(
                Some(&node.observations()),
                &missing,
                account,
                root.join("events")
            )
            .is_none()
        );
        let handle = observe(
            Some(&node.observations()),
            &offer,
            account,
            root.join("events"),
        )
        .expect("enrolled login source");
        assert_eq!(handle.source_id(), source);
        Self {
            node,
            handle,
            events,
            replay,
            captured,
        }
    }

    fn usage(&self) -> anyhow::Result<()> {
        use aq_lifecycle_protocol::{Counter, CounterBasis, ObservationKind::*};
        let next = || self.events.recv_timeout(Duration::from_secs(3));
        anyhow::ensure!(matches!(next()?.body.kind, TurnBoundary { in_turn: true }));
        let Usage { usage } = next()?.body.kind else {
            anyhow::bail!("expected usage")
        };
        let call = &usage.call;
        anyhow::ensure!(
            call.provider.as_str() == "google"
                && call.account_reference.as_str() == "leased-account"
        );
        anyhow::ensure!(call.model.as_str() == LOGIN_MODEL && usage.basis == CounterBasis::PerCall);
        let init: Value = serde_json::from_str(AGY_EVENTS.lines().next().unwrap())?;
        anyhow::ensure!(
            call.native_call_id.as_str()
                == format!("agy-step:{}/1", init["conversation_id"].as_str().unwrap())
        );
        let c = &usage.counters;
        anyhow::ensure!(
            [
                c.input.clone(),
                c.output.clone(),
                c.cache_read.clone(),
                c.reasoning.clone()
            ] == [276, 6, 1024, 0].map(|value| Counter::Known { value })
        );
        self.replay.recv_timeout(Duration::from_secs(3))?;
        Ok(())
    }

    fn finish(self, root: &Path, cancel: bool, output: std::process::Output) {
        use aq_lifecycle_protocol::ObservationKind;
        if !cancel {
            let end = self.events.recv_timeout(Duration::from_secs(3)).unwrap();
            assert!(matches!(
                end.body.kind,
                ObservationKind::TurnBoundary { in_turn: false }
            ));
        }
        drop(self.handle);
        self.node.shutdown();
        assert!(
            self.events.try_recv().is_err(),
            "duplicate charge or unexpected event"
        );

        let mut public = [output.stdout, output.stderr].concat();
        public.extend(self.captured.try_iter().flatten());
        let stream = std::fs::read(root.join("out/stop.json"))
            .ok()
            .and_then(|marker| aq_handoff_note::harness::stop_stream(&marker))
            .unwrap_or_default();
        let result = aq_handoff_note::conclusion_of(
            "Antigravity",
            &stream,
            (!cancel).then_some(0),
            &["fixture-output".into()],
            false,
        );
        let claim = aq_agent_result_local::SubmissionInput {
            schema_version: 1,
            conclusion: aq_agent_result_local::Conclusion::new(result).unwrap(),
        };
        public.extend(aq_agent_result_local::encode(&claim).unwrap());
        for dir in ["work", "out", "events"] {
            for entry in std::fs::read_dir(root.join(dir)).unwrap() {
                let path = entry.unwrap().path();
                if path.is_file() {
                    public.extend(std::fs::read(path).unwrap());
                }
            }
        }
        for name in ["leased", "refreshed"] {
            let login = aq_antigravity_mapper::login::Login::parse(
                &std::fs::read(root.join(name)).unwrap(),
            )
            .unwrap();
            for marker in login.tokens().into_iter().chain([login.email()]) {
                assert!(
                    !public.windows(marker.len()).any(|w| w == marker.as_bytes()),
                    "login marker escaped"
                );
            }
        }
    }
}
