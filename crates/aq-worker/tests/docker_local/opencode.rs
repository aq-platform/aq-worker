// OpenCode on docker-local nodes: harness selection, the launch recipe, the spawn
// environment, the host profile digest, the observation provider, the in-sandbox
// runner (a fake `opencode` replaying the recorded I3 `--format json` events) and the
// node driver (launch, events, stop, copy-back) against the scripted Docker double.

/// The `opencode run --format json` events of the I3 qualification run.
const OPENCODE_EVENTS: &str =
    include_str!("../../../../docs/implementation/I3-evidence/run-1/opencode.jsonl");

/// A ChatGPT subscription login for OpenCode, built at run time.
fn opencode_login(account: &str, expires: i64) -> Vec<u8> {
    let token = |name: &str| format!("fixture-{name}-{}", "k".repeat(24));
    json!({"openai": {"type": "oauth", "access": token("access"), "refresh": token("refresh"),
        "expires": expires, "accountId": account}})
    .to_string()
    .into_bytes()
}

fn opencode_settings(
    confinement: &str,
) -> (
    aq_session_protocol::HarnessSettings,
    aq_session_protocol::ModelSettings,
) {
    use aq_session_protocol::{Capability, HarnessSettings, ModelSettings, Text};
    let artifact = aq_session_protocol::ArtifactRef {
        id: Text::new("fixture").unwrap(),
        version: Text::new("1").unwrap(),
        digest: aq_session_protocol::Digest::of(b"fixture"),
    };
    let required_capabilities = [confinement]
        .map(|id| Capability {
            id: Text::new(id).unwrap(),
            version: 1,
        })
        .to_vec();
    let harness = HarnessSettings {
        harness: Text::new("opencode").unwrap(),
        cli_version: Text::new(aq_worker::native::adapter::opencode::OPENCODE_CLI_VERSION)
            .unwrap(),
        adapter: artifact.clone(),
        environment: artifact,
        required_capabilities,
    };
    let model = ModelSettings {
        provider: Text::new("openai").unwrap(),
        model: Text::new("gpt-5.5").unwrap(),
        reasoning: Text::new("high").unwrap(),
        max_output_tokens: 4096,
        spending_budget: None,
    };
    (harness, model)
}

fn opencode_recipe_for(
    logins: &[Vec<u8>],
    confinement: &str,
    mode: aq_worker::native::runner::sandbox::confinement::ConfinementMode,
) -> anyhow::Result<aq_worker::native::adapter::opencode::OpenCodeRecipe> {
    let logins: Vec<_> = logins
        .iter()
        .map(|l| zeroize::Zeroizing::new(l.clone()))
        .collect();
    let (harness, model) = opencode_settings(confinement);
    let container = mode == aq_worker::native::runner::sandbox::confinement::ConfinementMode::Container;
    let exe = std::path::Path::new("/opt/aq/bin/opencode");
    aq_opencode_mapper::docker_local::launch_recipe(logins, &harness, &model, container, exe, false)
        .map(|(recipe, _)| recipe)
}

fn opencode_container_recipe() -> aq_worker::native::adapter::opencode::OpenCodeRecipe {
    use aq_worker::native::runner::sandbox::confinement::ConfinementMode;
    opencode_recipe_for(
        &[opencode_login("acct", 1_793_850_000_000)],
        aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY,
        ConfinementMode::Container,
    )
    .unwrap()
}

#[test]
fn opencode_harness_is_selected_only_when_configured() {
    use aq_worker::native::launch::claude_docker::{DockerHarness, select_harness};
    assert_eq!(
        select_harness("opencode", false, true, false).unwrap(),
        DockerHarness::OpenCode
    );
    assert_eq!(
        select_harness("opencode", true, true, false).unwrap(),
        DockerHarness::OpenCode
    );
    for codex in [false, true] {
        let refused = select_harness("opencode", codex, false, false).unwrap_err();
        assert!(
            refused.to_string().contains("no OpenCode harness configured"),
            "{refused:#}"
        );
    }
    // Configuring OpenCode adds nothing else: Codex still needs its own settings.
    assert!(select_harness("codex", false, true, false).is_err());
    assert_eq!(
        select_harness("claude", false, true, false).unwrap(),
        DockerHarness::Claude
    );
    for other in ["OpenCode", "open-code", "gemini", ""] {
        let refused = select_harness(other, true, true, false).unwrap_err();
        assert!(refused.to_string().contains("is not supported"), "{other}");
    }
}

/// One exact ChatGPT subscription login, container confinement, the private home
/// disjoint from the workspace; anything else is refused before a sandbox exists.
#[test]
fn opencode_launch_takes_one_subscription_login_in_container_confinement() {
    use aq_session_protocol::{CONTAINER_CONFINEMENT_CAPABILITY, NATIVE_CONFINEMENT_CAPABILITY};
    use aq_worker::native::adapter::opencode::FORBIDDEN_ENVIRONMENT;
    use aq_worker::native::runner::sandbox::confinement::ConfinementMode::{Container, Native};
    let recipe = opencode_container_recipe();
    assert_eq!(recipe.executable, std::path::Path::new("/opt/aq/bin/opencode"));
    assert_eq!(
        recipe.arguments,
        ["run", "--format", "json", "--pure", "--model", "openai/gpt-5.5"]
    );
    assert_eq!(recipe.working_directory, std::path::Path::new("/aq/work"));
    let env = &recipe.environment;
    assert_eq!(env["HOME"], "/aq/home/opencode");
    assert_eq!(env["OPENCODE_CONFIG"], "/aq/home/opencode/opencode.json");
    // `$XDG_DATA_HOME/opencode/auth.json` is the harness's login file, in the private home.
    assert_eq!(
        format!("{}/opencode/auth.json", env["XDG_DATA_HOME"]),
        aq_worker::sandbox_driver::DriverHarness::OpenCode
            .login_file()
            .unwrap()
    );
    assert!(env.keys().all(|k| !FORBIDDEN_ENVIRONMENT.contains(&k.as_str())));
    let config: Value = serde_json::from_slice(&recipe.config_json).unwrap();
    assert_eq!(config["enabled_providers"], json!(["openai"]));
    assert!(config["provider"]["openai"].get("options").is_none(), "stock endpoint");

    let login = opencode_login("acct", 1_793_850_000_000);
    let container = CONTAINER_CONFINEMENT_CAPABILITY;
    let refused = |logins: &[Vec<u8>], caps: &str, mode| {
        opencode_recipe_for(logins, caps, mode).err().expect("refused").to_string()
    };
    assert!(refused(&[], container, Container).contains("one exact OpenAI"));
    assert!(refused(&[login.clone(), login.clone()], container, Container).contains("one exact"));
    let api = json!({"openai": {"type": "api", "key": format!("fixture-{}", "k".repeat(24))}});
    let api = api.to_string().into_bytes();
    assert!(refused(&[api], container, Container).contains("OpenCode login JSON"));
    let two_providers = {
        let mut auth: Value = serde_json::from_slice(&login).unwrap();
        auth["anthropic"] = auth["openai"].clone();
        auth.to_string().into_bytes()
    };
    assert!(opencode_recipe_for(&[two_providers], container, Container).is_err());
    assert!(refused(std::slice::from_ref(&login), container, Native).contains("container confinement only"));
    let native = NATIVE_CONFINEMENT_CAPABILITY;
    assert!(opencode_recipe_for(&[login], native, Container).is_err());
}

/// The spawn environment the runner exports (`/aq/in/env`) can carry no variable
/// that would bypass the private config or login, whatever put it there.
#[test]
fn opencode_spawn_environment_refuses_every_forbidden_variable() {
    use aq_worker::native::adapter::opencode::FORBIDDEN_ENVIRONMENT;
    use aq_worker::sandbox_driver::{DriverHarness, input_entries};
    let socket = owned_socket();
    let (cache, scratch, work) = (
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
        tempfile::tempdir().unwrap(),
    );
    let docker_local = base_config(&socket, &cache, &scratch);
    let mut config =
        fixture_driver_config(docker_local, work.path().to_path_buf(), work.path().join("t"));
    opencode_driver_config(&mut config);
    let entries = input_entries(&config, b"Fix it.").unwrap();
    let env = entries
        .iter()
        .find_map(|e| match e {
            tar::TreeEntry::File { path, data, .. } if path == "env" => Some(data.clone()),
            _ => None,
        })
        .unwrap();
    let env = String::from_utf8(env).unwrap();
    assert!(env.contains("OPENCODE_CONFIG=/aq/home/opencode/opencode.json\n"));
    for name in FORBIDDEN_ENVIRONMENT {
        assert!(!env.contains(&format!("{name}=")), "{name}");
        let mut bad = config.clone();
        bad.environment.insert((*name).into(), "fixture".into());
        assert!(input_entries(&bad, b"Fix it.").is_err(), "{name}");
    }
    assert_eq!(config.harness, DriverHarness::OpenCode);
}

#[test]
fn host_profile_digest_covers_optional_harnesses_only_when_configured() {
    use aq_worker::native::launch::claude_docker::{
        AntigravityDockerHost, ClaudeDockerHostConfig, CodexDockerHost, OpenCodeDockerHost, profile_digest,
    };
    // The digest main computed: canonical JSON (sorted objects) of the settings.
    let canonical = |value: Value| {
        let mut value = value;
        value.sort_all_objects();
        aq_session_protocol::Digest::of(&serde_json::to_vec(&value).unwrap())
    };
    let pinned = |id: &str, path: &str| {
        json!({"artifact": {"id": id, "version": "1", "digest": aq_session_protocol::Digest::of(id.as_bytes())}, "path": path})
    };
    let template = format!("sha256:{}", "5".repeat(64));
    let config: ClaudeDockerHostConfig = serde_json::from_value(json!({
        "claude_executable": "/opt/aq/bin/claude", "columns": 120, "rows": 40,
        "docker_local": {"shared_root_fs": true, "socket": "/run/user/1000/aq-sandbox/podman.sock",
            "templates": [{"digest": template, "image": format!("registry.invalid/aq-template@{template}")}]},
        "helper": pinned("aq.host/aq-session-host", "/var/lib/aq/aq-session-host"),
        "tmux": pinned("aq.host/tmux", "/usr/bin/tmux"),
        "max_workspace_bytes": 268435456,
        "renderer": {"id": "renderer", "version": "1", "digest": aq_session_protocol::Digest::of(b"renderer")},
        "root": "/var/lib/aq/host", "template": template
    }))
    .unwrap();
    let codex = CodexDockerHost {
        executable: "/opt/aq/bin/codex".into(),
        runtime_bundle: None,
    };
    let opencode = OpenCodeDockerHost {
        executable: "/opt/aq/bin/opencode".into(),
        ..Default::default()
    };
    let claude_only = profile_digest(&config, None, None, None).unwrap();
    let with_codex = profile_digest(&config, Some(&codex), None, None).unwrap();
    assert_eq!(claude_only, canonical(serde_json::to_value(&config).unwrap()));
    assert_eq!(
        with_codex,
        canonical(serde_json::to_value((&config, &codex)).unwrap())
    );
    let all = profile_digest(&config, Some(&codex), Some(&opencode), None).unwrap();
    let claude_opencode = profile_digest(&config, None, Some(&opencode), None).unwrap();
    let digests = [&claude_only, &with_codex, &all, &claude_opencode];
    for (i, a) in digests.iter().enumerate() {
        for b in &digests[i + 1..] {
            assert_ne!(a, b);
        }
    }
    let antigravity = AntigravityDockerHost { executable: aq_antigravity_mapper::EXECUTABLE.into() };
    for (codex, opencode, original) in [
        (None, None, claude_only),
        (Some(&codex), None, with_codex),
        (None, Some(&opencode), claude_opencode),
        (Some(&codex), Some(&opencode), all),
    ] {
        assert_eq!(profile_digest(&config, codex, opencode, None).unwrap(), original);
        assert_ne!(profile_digest(&config, codex, opencode, Some(&antigravity)).unwrap(), original);
    }
}

/// The transcript's provider follows the harness; one the node does not know is
/// skipped, never registered under Anthropic's account.
#[test]
fn observation_provider_follows_the_harness_and_an_unknown_one_is_skipped() {
    use aq_worker::native::launch::claude_docker::observe;
    let entry = reference_entry();
    let dir = tempfile::tempdir().unwrap();
    for (attempt, harness, provider) in [
        (21, "claude", Some("anthropic")),
        (22, "codex", Some("openai")),
        (23, "opencode", Some("openai")),
        (24, "gemini", None),
        (25, "Claude", None),
        (26, "antigravity", Some("google")),
    ] {
        let asked = std::cell::RefCell::new(Vec::<String>::new());
        let account = |p: &str| {
            asked.borrow_mut().push(p.to_owned());
            Some("owner-account".to_owned())
        };
        let offer = observation_offer(&entry, attempt, harness, true);
        assert!(observe(None, &offer, account, dir.path().to_path_buf()).is_none());
        let expected: Vec<String> = provider.into_iter().map(String::from).collect();
        assert_eq!(asked.into_inner(), expected, "{harness}");
    }
}

/// Makes a fixture driver configuration an OpenCode launch (the recipe the
/// launch maps) with the OpenCode transcript mount.
fn opencode_driver_config(config: &mut aq_worker::sandbox_driver::DriverConfig) {
    use aq_worker::sandbox_driver::DriverHarness;
    let recipe = opencode_container_recipe();
    config.harness = DriverHarness::OpenCode;
    config.executable = recipe.executable.to_str().unwrap().into();
    config.arguments = recipe.arguments;
    config.environment = recipe.environment;
    config.settings_json = String::from_utf8(recipe.config_json).unwrap();
    if let Some((_, target)) = config.docker_local.transcript.as_mut() {
        *target = DriverHarness::OpenCode.transcript_dir().into();
    }
}

/// The last `text` event of the recorded run.
fn recorded_text_event() -> Value {
    let last = OPENCODE_EVENTS
        .lines()
        .rfind(|l| l.starts_with(r#"{"type":"text""#))
        .unwrap();
    serde_json::from_str(last).unwrap()
}

/// Lays the runner's `/aq` tree out under `root`, from the driver's own launch
/// inputs; the `opencode` it runs is a fake that `fake` scripts.
fn stage_opencode_runner(root: &std::path::Path, auth: &[u8], fake: &str) -> String {
    use aq_worker::sandbox_driver::{OPENCODE_RUNNER, input_entries};
    use std::os::unix::fs::PermissionsExt;
    let at = |p: &str| root.join(p);
    for d in ["in", "out", "private", "work", "bin"] {
        std::fs::create_dir(at(d)).unwrap();
    }
    std::fs::write(at("work/README.md"), "# scratch\n").unwrap();
    std::fs::write(at("private/material"), auth).unwrap();
    std::fs::write(at("bin/opencode"), fake).unwrap();
    std::fs::set_permissions(at("bin/opencode"), std::fs::Permissions::from_mode(0o755)).unwrap();
    let socket = owned_socket();
    let (cache, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let mut config = fixture_driver_config(
        base_config(&socket, &cache, &scratch),
        at("work"),
        at("token"),
    );
    opencode_driver_config(&mut config);
    config.executable = at("bin/opencode").to_str().unwrap().into();
    let rebase = |data: Vec<u8>| {
        String::from_utf8(data)
            .unwrap()
            .replace("/aq/", &format!("{}/", root.display()))
            .into_bytes()
    };
    for entry in input_entries(&config, b"Fix the add function.").unwrap() {
        if let tar::TreeEntry::File { path, data, .. } = entry {
            std::fs::write(at("in").join(path), rebase(data)).unwrap();
        }
    }
    OPENCODE_RUNNER.replace("/aq/", &format!("{}/", root.display()))
}

fn run_staged_runner(runner: &str) -> std::process::Command {
    let mut command = std::process::Command::new("bash");
    command
        .args(["-c", runner])
        .env_clear()
        .env("PATH", "/usr/bin:/bin")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped());
    command
}

/// The runner installs the login 0600 in the private home only and wipes the
/// material, gives OpenCode the prompt on stdin and the headless argv, keeps the
/// JSON events in the transcript directory and turns the last text event into the
/// stop marker the driver reads.
#[test]
fn opencode_runner_installs_the_login_privately_and_records_the_event_stream() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::fs::write(root.join("events.jsonl"), OPENCODE_EVENTS).unwrap();
    let fake = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && {{ echo 1.18.35; exit 0; }}\n\
         printf '%s\\n' \"$*\" > {r}/argv\ncat > {r}/stdin\npwd > {r}/cwd\n\
         printf '%s\\n' \"${{AQ_AGENT_RESULT_DIR-unset}}\" \"${{AQ_AGENT_RESULT_COMMAND-unset}}\" > {r}/result-env\n\
         cat {r}/events.jsonl\n",
        r = root.display()
    );
    let auth = opencode_login("acct", 1_793_850_000_000);
    let runner = stage_opencode_runner(&root, &auth, &fake);
    // Task evidence can quote this path. stdin is not shell-expanded, so a
    // structured write tool would receive these literal bytes if asked to use it.
    let evidence_path = "$AQ_AGENT_RESULT_DIR/submissions/request.json";
    let prompt_file = root.join("in/prompt");
    let prompt = std::fs::read_to_string(&prompt_file).unwrap();
    std::fs::write(&prompt_file, format!("{prompt}\nEvidence: {evidence_path}")).unwrap();
    let out = run_staged_runner(&runner).output().unwrap();
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{stdout}");
    assert!(stdout.contains("aq-runner: opencode 1.18.35"), "{stdout}");

    let home = root.join("home/opencode");
    let installed = home.join("data/opencode/auth.json");
    assert_eq!(std::fs::read(&installed).unwrap(), auth);
    let mode = std::fs::metadata(&installed).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o600);
    assert!(!root.join("private/material").exists(), "material wiped");
    let leaked: Vec<_> = walk(&root.join("work"))
        .into_iter()
        .filter(|p| p.file_name().is_some_and(|n| n == "auth.json"))
        .collect();
    assert!(leaked.is_empty(), "no login in the workspace: {leaked:?}");
    let config: Value =
        serde_json::from_slice(&std::fs::read(home.join("opencode.json")).unwrap()).unwrap();
    assert_eq!(config["enabled_providers"], json!(["openai"]));

    let read = |p: &str| std::fs::read_to_string(root.join(p)).unwrap();
    assert_eq!(read("argv"), "run --format json --pure --model openai/gpt-5.5\n");
    assert!(read("stdin").starts_with("Fix the add function."), "prompt on stdin");
    assert!(read("stdin").contains(evidence_path), "stdin preserves unexpanded variables");
    assert_eq!(read("result-env"), "unset\nunset\n");
    assert_eq!(read("cwd").trim(), root.join("work").to_str().unwrap());
    assert_eq!(read("out/rc"), "0\n");
    assert_eq!(read("home/opencode/events/run.jsonl"), OPENCODE_EVENTS);
    let marker = std::fs::read(root.join("out/stop.json")).unwrap();
    assert_eq!(serde_json::from_slice::<Value>(&marker).unwrap(), recorded_text_event());
    let stream = aq_handoff_note::harness::stop_stream(&marker).unwrap();
    assert_eq!(
        aq_handoff_note::final_text(&stream).as_deref(),
        recorded_text_event()["part"]["text"].as_str()
    );
}

/// Stopping the runner's process group (what the sandbox stop does to every
/// process in the container) ends OpenCode and anything it started, and a turn
/// that did not end leaves no stop marker.
#[test]
fn stopping_the_opencode_runner_ends_its_process_tree_and_leaves_no_result() {
    use std::os::unix::process::CommandExt;
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    let first = OPENCODE_EVENTS.lines().next().unwrap();
    std::fs::write(root.join("events.jsonl"), format!("{first}\n")).unwrap();
    let fake = format!(
        "#!/bin/sh\n[ \"$1\" = --version ] && exit 0\ncat > /dev/null\ncat {r}/events.jsonl\n\
         sleep 600 & echo $! > {r}/child\nwait\n",
        r = root.display()
    );
    let runner = stage_opencode_runner(&root, &opencode_login("acct", 1), &fake);
    let mut command = run_staged_runner(&runner);
    command.process_group(0);
    let mut child = command.spawn().unwrap();
    let pid_file = root.join("child");
    let transcript = root.join("home/opencode/events/run.jsonl");
    let expected_events = format!("{first}\n");
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    // The fake's write to its pipe can precede tee recording it. Wait for the
    // observation asserted below before stopping every process in the group.
    while !std::fs::read_to_string(&pid_file).is_ok_and(|pid| !pid.trim().is_empty())
        || !std::fs::read_to_string(&transcript).is_ok_and(|events| events == expected_events)
    {
        assert!(child.try_wait().unwrap().is_none(), "runner exited before recording the event");
        assert!(std::time::Instant::now() < deadline, "fake opencode never recorded its event");
        std::thread::sleep(Duration::from_millis(10));
    }
    let grandchild: i32 = std::fs::read_to_string(&pid_file).unwrap().trim().parse().unwrap();
    let group = i32::try_from(child.id()).unwrap();
    assert_eq!(unsafe { libc::kill(-group, libc::SIGTERM) }, 0);
    let status = child.wait().unwrap();
    assert!(!status.success());
    let alive = |pid: i32| {
        std::fs::read_to_string(format!("/proc/{pid}/stat"))
            .is_ok_and(|stat| stat.rsplit(')').next().is_some_and(|s| !s.trim_start().starts_with('Z')))
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    while alive(grandchild) {
        assert!(std::time::Instant::now() < deadline, "OpenCode's child outlived the stop");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(!root.join("out/stop.json").exists(), "no result for a stopped turn");
    assert_eq!(
        std::fs::read_to_string(transcript).unwrap(),
        expected_events,
        "the events seen before the stop stay in the transcript"
    );
}

/// Rewrites the fixture driver's leased login (written for Codex) as OpenCode's.
fn opencode_driver_login(config: &aq_worker::sandbox_driver::DriverConfig) -> Vec<u8> {
    let auth = opencode_login("acct", 1_793_850_000_000);
    std::fs::remove_file(&config.token_file).unwrap();
    write_private_fixture(&config.token_file, &auth);
    auth
}

/// The node driver runs an OpenCode attempt like the others: the login is only
/// private material, the runner's events land in the transcript mount, the last
/// text event is the final message, and the workspace is copied back.
#[tokio::test]
async fn sandbox_driver_runs_opencode_and_copies_its_work_back() {
    use aq_worker::sandbox_driver::DriverHarness;
    let message = "Fixed.\nOutcome: done\nChanges: fixture-output; Checks: none; Limits: none";
    let mut event = recorded_text_event();
    event["part"]["text"] = message.into();
    let auth = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let leased = auth.clone();
    let run = run_driver_with_docker("unused", &[], (b"opencode events\r\n", b""), |config, docker| {
        opencode_driver_config(config);
        *leased.lock().unwrap() = opencode_driver_login(config);
        docker.on_start_write("/aq/out/stop.json", format!("{event}\n").into_bytes());
        let events = format!("{}/run.jsonl", DriverHarness::OpenCode.transcript_dir());
        docker.on_start_write(&events, OPENCODE_EVENTS.as_bytes().to_vec());
    })
    .await;
    assert_eq!(run.code, 0, "proven success");
    let work = run.dir.path().join("work");
    assert_eq!(
        std::fs::read(work.join("fixture-output")).unwrap(),
        b"fixture-complete\n",
        "the runner's work was copied back"
    );
    let names = run.docker.container_names();
    let container = run.docker.container(&names[0]).unwrap();
    assert_eq!(container.status, "exited", "the sandbox is stopped");
    let auth = auth.lock().unwrap().clone();
    assert_eq!(container.layer["/aq/private/material"].data, auth);
    let args = String::from_utf8(container.layer["/aq/in/args"].data.clone()).unwrap();
    assert_eq!(args, "run\n--format\njson\n--pure\n--model\nopenai/gpt-5.5\n");
    let body = container.body.to_string();
    assert!(body.contains("XDG_DATA_HOME/opencode/auth.json"), "the OpenCode runner");
    assert!(!body.contains("CODEX_HOME/auth.json") && !body.contains("CLAUDE_CODE_OAUTH_TOKEN"));
    let events = container.layer["/aq/home/opencode/events/run.jsonl"].data.clone();
    assert_eq!(events, OPENCODE_EVENTS.as_bytes());
    let private = run.dir.path().join("private");
    let exit: Value =
        serde_json::from_slice(&std::fs::read(private.join("exit.json")).unwrap()).unwrap();
    assert_eq!(exit["success"], true);
    let transcript = std::fs::read_to_string(private.join("opencode.jsonl")).unwrap();
    assert!(transcript.contains("Changes: fixture-output"), "{transcript}");
}

#[tokio::test]
async fn opencode_no_changes_claim_with_added_files_is_incomplete() {
    let message = "Outcome: done\nChanges: none; Checks: none; Limits: none";
    let mut event = recorded_text_event();
    event["part"]["text"] = message.into();
    let run = run_driver_with_docker("unused", &[
        ("/aq/work/readme-task.txt", b"task output".to_vec()),
    ], (b"", b""), |config, docker| {
        opencode_driver_config(config);
        opencode_driver_login(config);
        docker.on_start_write("/aq/out/stop.json", format!("{event}\n").into_bytes());
    }).await;
    assert_eq!(run.code, 1);
    let private = run.dir.path().join("private");
    let exit: Value = serde_json::from_slice(&std::fs::read(private.join("exit.json")).unwrap()).unwrap();
    assert_eq!(exit["success"], false);
    let work = run.dir.path().join("work");
    assert!(work.join("readme-task.txt").exists());
    let stream = std::fs::read(private.join("opencode.jsonl")).unwrap();
    let changed = ["fixture-output".into(), "readme-task.txt".into()];
    let report = aq_handoff_note::conclusion_of("OpenCode", &stream, Some(0), &changed, false);
    assert!(report.starts_with("Outcome: incomplete; Changes: fixture-output,readme-task.txt;"), "{report}");
}

#[tokio::test]
async fn opencode_literal_result_submission_is_not_copied_into_checkout() {
    let run = run_driver_with_docker("unused", &[
        ("/aq/work/$AQ_AGENT_RESULT_DIR/submissions/request.json", b"{}".to_vec()),
    ], (b"", b""), |config, docker| {
        opencode_driver_config(config);
        opencode_driver_login(config);
        let mut event = recorded_text_event();
        event["part"]["text"] = "Changes: none".into();
        docker.on_start_write("/aq/out/stop.json", format!("{event}\n").into_bytes());
    }).await;
    assert_ne!(run.code, 0);
    let work = run.dir.path().join("work");
    assert!(!work.join("$AQ_AGENT_RESULT_DIR").exists());
    assert!(!work.join("fixture-output").exists(), "refused before any copy-back");
    assert_eq!(std::fs::read(work.join("README.md")).unwrap(), b"# scratch\n");
}

/// The node's stop of an OpenCode attempt is the sandbox stop: the container (and
/// with it every process of OpenCode) ends, the driver sees the runner gone without
/// a final message, still copies the workspace back, and claims no success.
#[tokio::test]
async fn stopping_an_opencode_sandbox_ends_the_attempt_and_still_copies_back() {
    let run = run_driver_with_docker("unused", &[], (b"", b""), |config, docker| {
        opencode_driver_config(config);
        opencode_driver_login(config);
        // No final message: the turn never ends by itself.
        docker.on_start_write("/aq/out/stop.json", b"{".to_vec());
        let (docker, docker_local) = (docker.clone(), config.docker_local.clone());
        let node = config.owner.node_id;
        tokio::spawn(async move {
            let mut backend = DockerLocalBackend::connect(docker_local, docker.clone())
                .await
                .unwrap();
            loop {
                let owned = backend.list_owned(node).await.unwrap();
                if let Some(running) = owned.iter().find(|e| e.state == SandboxState::Running) {
                    assert!(backend.stop(&running.sandbox).await.is_confirmed());
                    return;
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
    })
    .await;
    assert_eq!(run.code, 1, "a stopped turn is no success");
    let names = run.docker.container_names();
    assert_eq!(run.docker.container(&names[0]).unwrap().status, "exited");
    assert!(
        run.docker
            .requests()
            .iter()
            .any(|(method, path)| *method == DockerMethod::Post && path.contains("/stop?t=")),
        "the sandbox was stopped"
    );
    assert_eq!(
        std::fs::read(run.dir.path().join("work/fixture-output")).unwrap(),
        b"fixture-complete\n",
        "the work done before the stop was copied back"
    );
    let exit: Value = serde_json::from_slice(
        &std::fs::read(run.dir.path().join("private/exit.json")).unwrap(),
    )
    .unwrap();
    assert_eq!(exit["success"], false);
}

/// C5b for OpenCode: it refreshes its login in place, so a stopped OpenCode sandbox
/// whose `auth.json` (in the private home) holds a later expiry of the same account
/// writes it back; an unchanged login writes nothing.
#[tokio::test]
async fn refreshed_opencode_login_is_written_back_from_the_stopped_sandbox() {
    use aq_agent_channel::login::{LEASE_FILE, LoginLease, WriteBack};
    use aq_worker::native::runner::write_back_login;
    let leased = opencode_login("acct", 1_793_850_000_000);
    let refreshed = opencode_login("acct", 1_793_860_000_000);
    let (link, uploads) = login_writeback_receiver().await;
    let driver = tempfile::tempdir().unwrap();
    let lease = LoginLease::of(&leased, json!({}), json!({}), Uuid::from_u128(9), 3).unwrap();
    write_private_fixture(&driver.path().join(LEASE_FILE), &serde_json::to_vec(&lease).unwrap());
    let config = json!({"harness": "opencode"}).to_string();
    write_private_fixture(&driver.path().join("driver.json"), config.as_bytes());
    let login_file = aq_worker::sandbox_driver::DriverHarness::OpenCode.login_file().unwrap();
    for (attempt, held, expected) in [
        (31, leased.clone(), None),
        (32, refreshed.clone(), Some(WriteBack::Accepted(4))),
    ] {
        let docker = ScriptedDocker::new().runner(Runner::StaysRunning);
        docker.on_start_write(login_file, held);
        let mut h = harness_with(docker, |_| {}).await;
        let sandbox = bounded(h.backend.create(&self::request(1, 2, attempt))).await.unwrap();
        let material = PrivateMaterial::new(b"fixture".to_vec());
        bounded(h.backend.deliver_private_material(&sandbox, material)).await.unwrap();
        bounded(h.backend.start_runner(&sandbox)).await.unwrap();
        assert!(bounded(h.backend.stop(&sandbox)).await.is_confirmed());
        let ids = (Uuid::from_u128(1), Uuid::from_u128(attempt));
        let written = write_back_login(&mut h.backend, ids, driver.path(), &link).await;
        assert_eq!(written.unwrap(), expected, "attempt {attempt}");
    }
    assert_eq!(*uploads.lock().unwrap(), vec![refreshed]);
}

/// OpenCode on the Ollama route: no login reaches the sandbox (the material is the
/// empty credential store), the recipe names the `ollama` provider at the sandbox's
/// loopback, the runner starts behind the bridge, and the node relay socket sits in
/// the attempt's owner-only transcript directory.
#[tokio::test]
async fn sandbox_driver_runs_opencode_on_ollama_without_a_login() {
    use aq_opencode_mapper::{docker_local::launch_recipe, ollama};
    let message = "Fixed.\nOutcome: done\nChanges: fixture-output; Checks: none; Limits: none";
    let mut event = recorded_text_event();
    event["part"]["text"] = message.into();
    let run = run_driver_with_docker("unused", &[], (b"", b""), |config, docker| {
        opencode_driver_config(config);
        let (harness, mut model) = opencode_settings(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY);
        model.provider = aq_session_protocol::Text::new("ollama").unwrap();
        model.model = aq_session_protocol::Text::new("qwen3.5:9b").unwrap();
        let exe = std::path::Path::new("/opt/aq/bin/opencode");
        let (recipe, material) = launch_recipe(vec![], &harness, &model, true, exe, true).unwrap();
        config.arguments = recipe.arguments;
        config.settings_json = String::from_utf8(recipe.config_json).unwrap();
        config.ollama = Some(serde_json::from_value(json!("127.0.0.1:11434")).unwrap());
        std::fs::remove_file(&config.token_file).unwrap();
        write_private_fixture(&config.token_file, &material);
        docker.on_start_write("/aq/out/stop.json", format!("{event}\n").into_bytes());
    })
    .await;
    assert_eq!(run.code, 0, "proven success");
    let names = run.docker.container_names();
    let container = run.docker.container(&names[0]).unwrap();
    assert_eq!(container.layer["/aq/private/material"].data, ollama::MATERIAL);
    let args = String::from_utf8(container.layer["/aq/in/args"].data.clone()).unwrap();
    assert_eq!(args, "run\n--format\njson\n--pure\n--model\nollama/qwen3.5:9b\n");
    let settings: Value = serde_json::from_slice(&container.layer["/aq/in/settings.json"].data).unwrap();
    assert_eq!(settings["enabled_providers"], json!(["ollama"]));
    assert_eq!(settings["provider"]["ollama"]["options"]["baseURL"], "http://127.0.0.1:11434/v1");
    let body = container.body.to_string();
    assert!(body.contains("/aq/home/opencode/events/ollama.sock"), "the bridge fronts the runner");
    assert!(body.contains("XDG_DATA_HOME/opencode/auth.json"), "then the OpenCode runner");
    assert_eq!(container.body["HostConfig"]["PortBindings"], json!({}));
    let socket = run.dir.path().join("private/transcript").join(ollama::SOCKET);
    use std::os::unix::fs::FileTypeExt;
    assert!(std::fs::metadata(socket).unwrap().file_type().is_socket(), "node relay socket");
}

#[test]
fn opencode_runner_preserves_structured_errors_and_stderr_failures() {
    for (structured, rc) in [(true, 0), (true, 2), (false, 2)] {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        let auth = opencode_login("acct", 1_793_850_000_000);
        let secrets = DriverHarness::OpenCode.login_secrets(&auth).unwrap();
        let secret = std::str::from_utf8(&secrets[0]).unwrap();
        let message = "invalid model selection: unknown model";
        let text = if structured {
            format!("{message} {secret} {}", "é".repeat(2000))
        } else {
            format!("{} {message} {secret}", "é".repeat(2000))
        };
        let event = json!({"type":"error","error":{"data":{"message":text}}});
        std::fs::write(root.join("events.jsonl"), if structured { format!("{event}\n") } else { String::new() }).unwrap();
        std::fs::write(root.join("diagnostic"), if structured { "less useful stderr" } else { &text }).unwrap();
        let fake = format!("#!/bin/sh\n[ \"$1\" = --version ] && {{ echo fixture; exit 0; }}\ncat {r}/events.jsonl\ncat {r}/diagnostic >&2\nexit {rc}\n", r=root.display());
        let runner = stage_opencode_runner(&root, &auth, &fake);
        let runner = aq_sandbox_archive::cli_error::capture(&runner, DriverHarness::OpenCode)
            .replace("/aq/", &format!("{}/", root.display()));
        let out = run_staged_runner(&runner).stderr(std::process::Stdio::piped()).output().unwrap();
        assert_eq!(out.status.code(), Some(rc));
        let marker = std::fs::read(root.join("out/stop.json")).unwrap_or_default();
        let stream = aq_handoff_note::harness::stop_stream(&marker).unwrap_or_default();
        let stderr = std::fs::read(root.join("out/cli-stderr")).unwrap();
        let error = aq_sandbox_archive::cli_error::failure_stream(&stream, &stderr, Some(rc), &secrets).unwrap();
        let text = aq_handoff_note::final_text(&error).unwrap();
        assert!(text.len() <= aq_sandbox_archive::cli_error::ERROR_BYTES);
        assert!(text.ends_with(" [clipped]"));
        assert!(text.contains("*****"));
        let conclusion = aq_handoff_note::conclusion_of("OpenCode", &error, Some(rc), &[], false);
        assert!(conclusion.contains(message), "{conclusion}");
        assert!(!conclusion.contains(secret));
        assert!(!conclusion.contains("less useful stderr"));
    }
}
