/// Spec 0022 §3: a launch from a node's harness bundle binds the installed bundle read-only at
/// the image's path (`/opt/aq/harnesses/<name>`), runs the CLI from that path, and checks the
/// executable against the catalog's digest in the sandbox before the runner, the only step
/// that reads the credential, starts. The scripted daemon runs nothing: the check itself is
/// run against a bundle in `aq-node-service` (`harness_bundles::tests`).
#[cfg(feature = "provider_records")]
#[tokio::test]
async fn sandbox_driver_binds_the_harness_bundle_and_checks_it_before_the_runner() {
    use aq_node_service::harness_bundles::BundleMount;
    let bin = tempfile::tempdir().unwrap();
    use std::os::unix::fs::PermissionsExt;
    use sha2::{Digest, Sha256};
    std::fs::write(bin.path().join("codex.payload"), b"fixture").unwrap();
    std::fs::set_permissions(bin.path().join("codex.payload"), std::fs::Permissions::from_mode(0o444)).unwrap();
    std::fs::set_permissions(bin.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
    let mount = BundleMount {
        name: "codex".into(),
        version: aq_codex_mapper::CODEX_CLI_VERSION.into(),
        source: bin.path().to_owned(),
        executable: "codex".into(),
        binary_sha256: format!("{:x}", Sha256::digest(b"fixture")),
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
    let command = container.body["Cmd"][2].as_str().unwrap();
    let check = mount.guard("").unwrap();
    assert!(command.starts_with(&check), "{command}");
    assert!(command.ends_with(aq_worker::sandbox_driver::CODEX_RUNNER));
    assert_eq!(
        container.layer["/aq/in/executable"].data,
        b"/opt/aq/harnesses/codex/codex"
    );
}

/// Without a bundle the create body and the runner are exactly the image launch's.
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
    assert!(mounts.iter().all(|m| m["Target"] != "/opt/aq/harnesses/codex"));
    assert_eq!(
        container.body["Cmd"][2].as_str().unwrap(),
        aq_worker::sandbox_driver::CODEX_RUNNER
    );
    assert_eq!(
        container.layer["/aq/in/executable"].data,
        b"/opt/aq/bin/codex"
    );
}
