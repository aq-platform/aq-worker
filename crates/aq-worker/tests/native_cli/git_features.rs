//! `aq-worker git-features`: per-feature evidence from the installed runtime,
//! never from a configured claim.
use super::*;

fn git_features(native: &Path) -> serde_json::Value {
    let output = Command::new(env!("CARGO_BIN_EXE_aq-worker"))
        .arg("git-features")
        .arg("--native-config")
        .arg(native)
        .output()
        .unwrap();
    assert!(output.status.success(), "{output:?}");
    serde_json::from_slice(&output.stdout).unwrap()
}

fn ids(value: &serde_json::Value) -> Vec<&str> {
    value["advertised_capabilities"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["id"].as_str().unwrap())
        .collect()
}

fn feature<'a>(value: &'a serde_json::Value, id: &str) -> &'a serde_json::Value {
    value["report"]["features"]
        .as_array()
        .unwrap()
        .iter()
        .find(|f| f["id"] == id)
        .unwrap()
}

/// The real Git plus a stand-in `git-lfs` that answers the two probed subcommands.
fn runtime(root: &Path) -> std::path::PathBuf {
    let bin = root.join("git-runtime/bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git = ["/usr/local/bin/git", "/usr/bin/git", "/bin/git"]
        .into_iter()
        .find(|p| Path::new(p).is_file())
        .expect("a Git executable");
    std::os::unix::fs::symlink(git, bin.join("git")).unwrap();
    let client = bin.join("git-lfs");
    std::fs::write(
        &client,
        "#!/bin/sh\ncase \"$1\" in\n  version) echo 'git-lfs/3.8.1 (fixture)';;\n  pointer) f=\"${2#--file=}\"; \
         printf 'version https://git-lfs.github.com/spec/v1\\noid sha256:%s\\nsize %s\\n' \
         \"$(sha256sum \"$f\" | cut -d' ' -f1)\" \"$(wc -c < \"$f\" | tr -d ' ')\";;\n  *) exit 1;;\nesac\n",
    )
    .unwrap();
    std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
    bin.join("git")
}

#[test]
fn git_features_replace_configured_claims_with_per_feature_runtime_proof() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let native = dir.path().join("native.json");
    let mut config = legacy_executor_config(dir.path());
    // A stale configuration claiming both features is not evidence.
    config["capabilities"] = json!([
        {"id": "lfs_v1", "version": 1},
        {"id": "submodule_v1", "version": 1}
    ]);
    write_private(&native, &serde_json::to_vec(&config).unwrap());
    let report = git_features(&native);
    assert!(ids(&report).is_empty(), "{report}");
    for id in ["lfs_v1", "submodule_v1", "leased_branch_v1"] {
        let evidence = feature(&report, id);
        assert_eq!(evidence["supported"], false);
        assert!(
            evidence["refusal"]
                .as_str()
                .unwrap()
                .contains("node Git is not configured")
        );
    }

    // Trusted node Git with a working client: asset and leased-branch support.
    // This executor cannot bind read-only children, so linked support stays off.
    config["node_git"] = json!({
        "repositories": dir.path().join("repositories"),
        "git": runtime(dir.path()),
        "author_name": "AQ node", "author_email": "node@aq.invalid",
        "command_timeout_ms": 60000, "push_attempts": 1, "retry_delay_ms": 10
    });
    write_private(&native, &serde_json::to_vec(&config).unwrap());
    let report = git_features(&native);
    assert_eq!(ids(&report), ["lfs_v1", "leased_branch_v1"], "{report}");
    assert_eq!(feature(&report, "lfs_v1")["supported"], true);
    assert!(
        feature(&report, "submodule_v1")["refusal"]
            .as_str()
            .unwrap()
            .contains("not docker-local")
    );
    let names: Vec<_> = report["report"]["components"]
        .as_array()
        .unwrap()
        .iter()
        .map(|c| c["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["git", "git-lfs"]);
    let fingerprint = report["report"]["runtime_fingerprint"].clone();

    // The client disappears: only asset support goes, and the fingerprint changes.
    std::fs::remove_file(dir.path().join("git-runtime/bin/git-lfs")).unwrap();
    let system_client = ["/usr/bin/git-lfs", "/bin/git-lfs"]
        .iter()
        .any(|p| Path::new(p).exists());
    let report = git_features(&native);
    assert_ne!(report["report"]["runtime_fingerprint"], fingerprint);
    if !system_client {
        assert_eq!(ids(&report), ["leased_branch_v1"], "{report}");
        assert_eq!(feature(&report, "lfs_v1")["supported"], false);
    }
}
