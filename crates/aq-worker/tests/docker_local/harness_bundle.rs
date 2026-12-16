/// Spec 0022 §3: a launch from a node's harness bundle binds the installed bundle read-only at
/// the image's path (`/opt/aq/harnesses/<name>`), runs the CLI from that path, and checks the
/// executable against the catalog's digest in the sandbox before the runner, the only step
/// that reads the credential, starts.
#[cfg(feature = "provider_records")]
#[tokio::test]
async fn sandbox_driver_binds_the_harness_bundle_and_checks_it_before_the_runner() {
    use aq_node_service::harness_bundles::BundleMount;
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir().unwrap();
    let payload = bin.path().join("codex.payload");
    std::fs::write(&payload, CODEX_FIXTURE).unwrap();
    std::fs::set_permissions(&payload, std::fs::Permissions::from_mode(0o555)).unwrap();
    std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let mount = BundleMount {
        name: "codex".into(),
        version: aq_codex_mapper::CODEX_CLI_VERSION.into(),
        source: bin.path().to_owned(),
        executable: "codex".into(),
        binary_sha256: format!("{:x}", Sha256::digest(CODEX_FIXTURE)),
    };
    let run = run_driver(
        "Done.\nChanges: fixture-output; Checks: none; Limits: none",
        &[],
        (b"codex tui\r\n", b""),
        |config| {
            // As the launch sets them for an attempt whose bundle is installed.
            config.executable = mount.executable_path();
            config.harness_bundle = Some(mount.clone());
        },
    )
    .await;
    assert_eq!(run.code, 0);
    let name = run.docker.container_names().remove(0);
    let container = run.docker.container(&name).unwrap();
    let mounts = container.body["HostConfig"]["Mounts"].as_array().unwrap();
    let bundle = json!({"Type": "bind", "Source": bin.path(),
        "Target": "/opt/aq/harnesses/codex", "ReadOnly": true});
    assert_eq!(mounts.iter().filter(|m| **m == bundle).count(), 1);
    assert_eq!(
        container.layer["/aq/in/executable"].data,
        b"/opt/aq/harnesses/codex/codex"
    );
    let arguments = std::str::from_utf8(&container.layer["/aq/in/args"].data).unwrap();
    assert!(
        arguments
            .lines()
            .any(|arg| arg == "check_for_update_on_startup=false")
    );
    std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o700)).unwrap();

    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    let mut command = stage_codex_container_command(&container, root, &run.auth);
    let mounted_payload = root.join("harnesses/codex/codex.payload");
    std::fs::write(&mounted_payload, b"unexpected bundle bytes").unwrap();
    let rejected = command.output().unwrap();
    assert_eq!(rejected.status.code(), Some(aq_node_service::harness_bundles::BUNDLE_DIGEST_MISMATCH));
    assert_eq!(std::fs::read(root.join("private/material")).unwrap(), run.auth);
    assert!(!root.join("home/codex/auth.json").exists());
    std::fs::write(mounted_payload, CODEX_FIXTURE).unwrap();
    assert_codex_fixture_ran(command, root, &run.auth);
}

/// Without a bundle the diagnostic wrapper runs the image's own CLI.
#[cfg(feature = "provider_records")]
#[tokio::test]
async fn sandbox_driver_without_a_harness_bundle_runs_the_image_cli() {
    let run = run_driver(
        "Done.\nChanges: fixture-output; Checks: none; Limits: none",
        &[],
        (b"codex tui\r\n", b""),
        |_| {},
    )
    .await;
    assert_eq!(run.code, 0);
    let name = run.docker.container_names().remove(0);
    let container = run.docker.container(&name).unwrap();
    let mounts = container.body["HostConfig"]["Mounts"].as_array().unwrap();
    assert!(
        mounts
            .iter()
            .all(|m| m["Target"] != "/opt/aq/harnesses/codex")
    );
    assert_eq!(
        container.layer["/aq/in/executable"].data,
        b"/opt/aq/bin/codex"
    );
    let sandbox = tempfile::tempdir().unwrap();
    let root = sandbox.path();
    let command = stage_codex_container_command(&container, root, &run.auth);
    assert_codex_fixture_ran(command, root, &run.auth);
}

#[cfg(feature = "provider_records")]
const CODEX_FIXTURE: &[u8] = b"#!/bin/sh\n\
    if [ \"$1\" = --version ]; then echo fixture; exit 0; fi\n\
    printf '%s\\n' \"$@\" > received-args\n\
    printf 'fixture stderr\\n' >&2\n";

/// Run Docker's actual argv with the sandbox paths relocated into a temp directory.
#[cfg(feature = "provider_records")]
fn stage_codex_container_command(
    container: &Container,
    root: &std::path::Path,
    auth: &[u8],
) -> std::process::Command {
    use std::os::unix::fs::PermissionsExt;
    let prefix = format!("{}/", root.display());
    let rebase = |text: &str| text.replace("/opt/aq/", "/aq/").replace("/aq/", &prefix);
    for d in ["in", "private", "work"] {
        std::fs::create_dir(root.join(d)).unwrap();
    }
    for name in ["args", "env", "executable", "prompt"] {
        let data = &container.layer[&format!("/aq/in/{name}")].data;
        std::fs::write(root.join("in").join(name), rebase(std::str::from_utf8(data).unwrap())).unwrap();
    }
    std::fs::write(root.join("private/material"), auth).unwrap();
    let executable = std::fs::read_to_string(root.join("in/executable")).unwrap();
    let executable = std::path::Path::new(&executable);
    std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
    std::fs::write(executable, CODEX_FIXTURE).unwrap();
    std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o755)).unwrap();
    let [program, flag, script]: [String; 3] = serde_json::from_value(container.body["Cmd"].clone()).unwrap();
    assert_eq!([program.as_str(), flag.as_str()], ["/bin/bash", "-c"]);
    let mut command = std::process::Command::new(program);
    command.args([flag, rebase(&script)]).env_clear().env("PATH", "/usr/bin:/bin");
    command
}

#[cfg(feature = "provider_records")]
fn assert_codex_fixture_ran(mut command: std::process::Command, root: &std::path::Path, auth: &[u8]) {
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    assert_eq!(output.stderr, b"fixture stderr\n");
    assert_eq!(std::fs::read(root.join("out/cli-stderr")).unwrap(), output.stderr);
    assert_eq!(std::fs::read(root.join("home/codex/auth.json")).unwrap(), auth);
    assert!(!root.join("private/material").exists());
    let args = std::fs::read_to_string(root.join("in/args")).unwrap();
    let prompt = std::fs::read_to_string(root.join("in/prompt")).unwrap();
    let received = std::fs::read_to_string(root.join("work/received-args")).unwrap();
    assert_eq!(received, format!("{args}{}\n", prompt.trim_end_matches('\n')));
}

#[cfg(feature = "provider_records")]
#[tokio::test]
async fn sandbox_driver_refuses_a_mismatched_harness_bundle_before_connecting() {
    use aq_handoff_note::driver_exit_success;
    use aq_node_service::harness_bundles::BundleMount;
    use aq_worker::sandbox_driver::{Pane, run_with};

    let fixture = harness().await;
    let dir = tempfile::tempdir().unwrap();
    let token = dir.path().join("token");
    write_private_fixture(&token, &codex_login().0);
    std::fs::write(dir.path().join("context-0.bin"), "unused prompt").unwrap();
    std::fs::write(dir.path().join("codex.payload"), b"different bytes").unwrap();
    let expected = format!("{:x}", Sha256::digest(b"verified bytes"));
    let actual = format!("{:x}", Sha256::digest(b"different bytes"));
    let mut config =
        fixture_driver_config(fixture.backend.config().clone(), dir.path().into(), token);
    config.harness_bundle = Some(BundleMount {
        name: "codex".into(),
        version: aq_codex_mapper::CODEX_CLI_VERSION.into(),
        source: dir.path().into(),
        executable: "codex".into(),
        binary_sha256: expected.clone(),
    });
    let path = dir.path().join("driver.json");
    write_private_fixture(&path, &serde_json::to_vec(&config).unwrap());
    let error = run_with(
        &path,
        Some(dir.path()),
        |docker| DockerLocalBackend::connect(docker, fixture.docker.clone()),
        |_, _| async {
            Err::<(tokio::io::DuplexStream, Pane), _>(anyhow::anyhow!("unexpected terminal"))
        },
    )
    .await
    .unwrap_err();
    assert!(error.to_string().contains(&format!(
        "harness bundle codex digest mismatch: expected {expected}, actual {actual}"
    )));
    assert!(fixture.docker.requests().is_empty());
    assert_eq!(
        driver_exit_success(&dir.path().join("exit.json")),
        Some(false)
    );
}
