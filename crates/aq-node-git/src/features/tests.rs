use super::*;
use crate::test_support::{config, git_executable, node_with};
use std::os::unix::fs::PermissionsExt as _;

/// A trusted runtime directory: the real Git plus an optional `git-lfs`.
fn runtime(root: &Path, lfs: Option<&str>) -> NodeGit {
    let bin = root.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let git = bin.join("git");
    if !git.exists() {
        std::os::unix::fs::symlink(git_executable(), &git).unwrap();
    }
    let client = bin.join("git-lfs");
    match lfs {
        Some(script) => {
            std::fs::write(&client, script).unwrap();
            std::fs::set_permissions(&client, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        None => drop(std::fs::remove_file(&client)),
    }
    let mut c = config(root);
    c.git = git;
    node_with(c)
}

/// Behaves like the client for exactly the two probed subcommands.
fn client(version: &str) -> String {
    format!(
        "#!/bin/sh\ncase \"$1\" in\n  version) echo '{version}';;\n  pointer) f=\"${{2#--file=}}\"; \
         printf 'version https://git-lfs.github.com/spec/v1\\noid sha256:%s\\nsize %s\\n' \
         \"$(sha256sum \"$f\" | cut -d' ' -f1)\" \"$(wc -c < \"$f\" | tr -d ' ')\";;\n  *) exit 1;;\nesac\n"
    )
}

fn system_client() -> bool {
    ["/usr/bin/git-lfs", "/bin/git-lfs"]
        .iter()
        .any(|p| Path::new(p).exists())
        || Path::new(git_executable())
            .canonicalize()
            .ok()
            .and_then(|g| g.parent().map(|d| d.join("git-lfs").exists()))
            .unwrap_or(false)
}

fn probe(node: Option<&NodeGit>, mounts: std::result::Result<(), String>) -> FeatureReport {
    FeatureProbe {
        node,
        read_only_mounts: mounts,
    }
    .run()
}

#[test]
fn every_feature_proven_independently_from_the_actual_runtime() {
    let temp = tempfile::tempdir().unwrap();
    let node = runtime(temp.path(), Some(&client("git-lfs/3.8.1 (fixture)")));
    let report = probe(Some(&node), Ok(()));
    assert_eq!(
        report.supported(),
        BTreeSet::from([LFS_FEATURE, SUBMODULE_FEATURE, LEASED_BRANCH_FEATURE])
    );
    let names: Vec<_> = report.components.iter().map(|c| c.name.as_str()).collect();
    assert_eq!(names, ["git", "git-lfs"]);
    let lfs = &report.components[1];
    assert_eq!(lfs.version, "git-lfs/3.8.1 (fixture)");
    let bytes = std::fs::read(temp.path().join("bin/git-lfs")).unwrap();
    assert_eq!(lfs.sha256, hex(&Sha256::digest(&bytes)));
    assert_eq!(lfs.bytes, bytes.len() as u64);
    assert!(report.components[0].version.starts_with("git version "));
    assert_eq!(report.runtime_fingerprint.len(), 64);
}

#[test]
fn unsupported_mounts_disable_only_linked_support() {
    let temp = tempfile::tempdir().unwrap();
    let node = runtime(temp.path(), Some(&client("git-lfs/3.8.1 (fixture)")));
    let report = probe(Some(&node), Err("no worker-to-daemon path mapping".into()));
    assert_eq!(
        report.supported(),
        BTreeSet::from([LFS_FEATURE, LEASED_BRANCH_FEATURE])
    );
    assert!(
        report
            .refusal(SUBMODULE_FEATURE)
            .unwrap()
            .contains("read-only sibling mounts unavailable: no worker-to-daemon path mapping")
    );
    assert_eq!(report.refusal(LFS_FEATURE), None);
}

#[test]
fn broken_or_dishonest_client_disables_only_asset_support() {
    let temp = tempfile::tempdir().unwrap();
    let broken = runtime(temp.path(), Some("#!/bin/sh\nexit 1\n"));
    let report = probe(Some(&broken), Ok(()));
    assert_eq!(
        report.supported(),
        BTreeSet::from([SUBMODULE_FEATURE, LEASED_BRANCH_FEATURE])
    );
    assert!(
        report
            .refusal(LFS_FEATURE)
            .unwrap()
            .contains(lfs::MISSING_CLIENT)
    );
    assert_eq!(report.components.len(), 1, "no unverified client identity");

    // Reports a version but writes a pointer for other bytes.
    let liar = runtime(
        temp.path(),
        Some(
            "#!/bin/sh\ncase \"$1\" in version) echo git-lfs/3.8.1;; \
             pointer) printf 'version https://git-lfs.github.com/spec/v1\\noid sha256:%064d\\nsize 1\\n' 0;; esac\n",
        ),
    );
    let report = probe(Some(&liar), Ok(()));
    assert_eq!(
        report.supported(),
        BTreeSet::from([SUBMODULE_FEATURE, LEASED_BRANCH_FEATURE])
    );
    assert!(
        report
            .refusal(LFS_FEATURE)
            .unwrap()
            .contains("unexpected pointer")
    );
}

#[test]
fn missing_client_disables_only_asset_support() {
    if system_client() {
        eprintln!(
            "a system git-lfs is on the trusted fallback path; the broken-client case covers this host"
        );
        return;
    }
    let temp = tempfile::tempdir().unwrap();
    let node = runtime(temp.path(), None);
    let report = probe(Some(&node), Ok(()));
    assert_eq!(
        report.supported(),
        BTreeSet::from([SUBMODULE_FEATURE, LEASED_BRANCH_FEATURE])
    );
    assert!(
        report
            .refusal(LFS_FEATURE)
            .unwrap()
            .contains(lfs::MISSING_CLIENT)
    );
}

#[test]
fn no_node_git_supports_no_feature() {
    let report = probe(None, Ok(()));
    assert!(report.supported().is_empty());
    for id in [LFS_FEATURE, SUBMODULE_FEATURE, LEASED_BRANCH_FEATURE] {
        assert!(
            report
                .refusal(id)
                .unwrap()
                .contains("node Git is not configured")
        );
    }
    assert!(report.components.is_empty());
}

#[test]
fn no_stale_capability_survives_a_changed_runtime() {
    let temp = tempfile::tempdir().unwrap();
    let first = probe(
        Some(&runtime(
            temp.path(),
            Some(&client("git-lfs/3.8.1 (fixture)")),
        )),
        Ok(()),
    );
    // Same bytes: same evidence.
    let again = probe(
        Some(&runtime(
            temp.path(),
            Some(&client("git-lfs/3.8.1 (fixture)")),
        )),
        Ok(()),
    );
    assert_eq!(first, again);
    // Upgraded client: same verdicts, new identity.
    let upgraded = probe(
        Some(&runtime(
            temp.path(),
            Some(&client("git-lfs/3.9.0 (fixture)")),
        )),
        Ok(()),
    );
    assert_eq!(upgraded.supported(), first.supported());
    assert_ne!(upgraded.runtime_fingerprint, first.runtime_fingerprint);
    assert_ne!(upgraded.components[1].sha256, first.components[1].sha256);
    // A client broken by the change is reprobed, not remembered.
    let broken = probe(
        Some(&runtime(temp.path(), Some("#!/bin/sh\nexit 3\n"))),
        Ok(()),
    );
    assert!(!broken.supported().contains(LFS_FEATURE));
    assert!(broken.supported().contains(SUBMODULE_FEATURE));
    assert_ne!(broken.runtime_fingerprint, first.runtime_fingerprint);
    // A mount change alters only the linked verdict and the fingerprint.
    let unmounted = probe(
        Some(&runtime(
            temp.path(),
            Some(&client("git-lfs/3.8.1 (fixture)")),
        )),
        Err("mapping removed".into()),
    );
    assert_eq!(
        unmounted.supported(),
        BTreeSet::from([LFS_FEATURE, LEASED_BRANCH_FEATURE])
    );
    assert_ne!(unmounted.runtime_fingerprint, first.runtime_fingerprint);
}

#[test]
fn report_round_trips_with_closed_schema() {
    let temp = tempfile::tempdir().unwrap();
    let node = runtime(temp.path(), Some(&client("git-lfs/3.8.1 (fixture)")));
    let report = probe(Some(&node), Err("none".into()));
    let value = serde_json::to_value(&report).unwrap();
    assert_eq!(value["schema_version"], 1);
    assert!(
        value["features"][0].get("refusal").is_none(),
        "absent field omitted"
    );
    assert_eq!(
        serde_json::from_value::<FeatureReport>(value.clone()).unwrap(),
        report
    );
    let mut extra = value;
    extra["unexpected"] = serde_json::json!(true);
    assert!(serde_json::from_value::<FeatureReport>(extra).is_err());
}

/// The real pinned client, as installed in the native image (`AQ_TEST_GIT_RUNTIME`).
#[test]
fn real_pinned_client_is_proven_by_its_pointer() {
    let Ok(prefix) = std::env::var("AQ_TEST_GIT_RUNTIME") else {
        eprintln!("real Git LFS probe runs via AQ_TEST_GIT_RUNTIME and the image check");
        return;
    };
    let temp = tempfile::tempdir().unwrap();
    let mut c = config(temp.path());
    c.git = Path::new(&prefix).join("bin/git");
    let node = node_with(c);
    let report = probe(Some(&node), Ok(()));
    assert_eq!(
        report.supported(),
        BTreeSet::from([LFS_FEATURE, SUBMODULE_FEATURE, LEASED_BRANCH_FEATURE]),
        "{report:?}"
    );
    let lfs = report
        .components
        .iter()
        .find(|c| c.name == "git-lfs")
        .unwrap();
    assert!(lfs.version.starts_with("git-lfs/3.8.1 "), "{}", lfs.version);
    eprintln!("{}", serde_json::to_string(&report).unwrap());
}
