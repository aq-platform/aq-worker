use aq_session_protocol::{
    ArtifactRef, CONTAINER_CONFINEMENT_CAPABILITY, Capability, Digest, HarnessSettings,
    ModelSettings, Text,
};
use aq_worker::native::{
    adapter::antigravity::{ANTIGRAVITY_CLI_VERSION, AntigravityPaths, AntigravityRoute},
    runner::sandbox::{
        confinement::{
            AttemptSeparation, ConfinementMode, ExecutionConfinement, QualificationRecord,
            authorize,
        },
        harness_config::AntigravityAgentHome,
    },
};
use std::{
    fs,
    os::unix::fs::{MetadataExt, PermissionsExt, symlink},
    path::Path,
};

#[test]
fn antigravity_home_is_empty_and_settings_are_root_owned() {
    // The root installer needs a root-owned, traversable parent outside /tmp.
    if unsafe { libc::geteuid() } != 0 {
        eprintln!("Antigravity home ownership fixture requires root");
        return;
    }
    let root = tempfile::Builder::new()
        .prefix("aq-antigravity-")
        .tempdir_in("/run")
        .unwrap();
    fs::set_permissions(root.path(), fs::Permissions::from_mode(0o755)).unwrap();
    let workspace = root.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    let home = root.path().join("home");
    let settings = root.path().join("settings");
    let text = |value| Text::new(value).unwrap();
    let artifact = ArtifactRef {
        id: text("fixture"),
        version: text("1"),
        digest: Digest::of(b"fixture"),
    };
    let harness = HarnessSettings {
        harness: text("antigravity"),
        cli_version: text(ANTIGRAVITY_CLI_VERSION),
        adapter: artifact.clone(),
        environment: artifact,
        required_capabilities: vec![Capability {
            id: text(CONTAINER_CONFINEMENT_CAPABILITY),
            version: 1,
        }],
    };
    let model = ModelSettings {
        provider: text("google"),
        model: text("gemini-3.8-flash-medium"),
        reasoning: text("default"),
        max_output_tokens: 4096,
        spending_budget: None,
    };
    let authorized = authorize(
        ConfinementMode::Container,
        &ExecutionConfinement {
            permit_container: true,
            require_native: false,
        },
        &QualificationRecord::docker_local("fixture"),
        &AttemptSeparation {
            runner_uid: 0,
            agent: aq_session_host::users::AgentIdentity {
                uid: 1002,
                gid: 1002,
            },
            credentials_attempt_scoped: true,
        },
    )
    .unwrap();
    let capability = format!(
        "{}{}",
        aq_antigravity_mapper::CAPABILITY_PREFIX,
        "a".repeat(64)
    );
    let route = AntigravityRoute {
        origin: "http://127.0.0.1:4321",
        capability: &capability,
        caller_environment: &[],
    };
    let paths = AntigravityPaths {
        workspace: &workspace,
        private_home: &home,
        settings_dir: &settings,
    };
    let install = |paths: AntigravityPaths<'_>| {
        AntigravityAgentHome::install(&authorized, &harness, &model, paths, route)
    };

    let via_link = root.path().join("workspace-link");
    symlink(&workspace, &via_link).unwrap();
    let nested = via_link.join("home");
    assert!(
        install(AntigravityPaths {
            private_home: &nested,
            ..paths
        })
        .is_err()
    );
    assert!(!nested.exists() && !settings.exists());

    let recipe = install(paths).unwrap();
    assert_eq!(recipe.environment["GEMINI_API_KEY"], capability);
    assert_eq!(recipe.environment["HOME"], home.to_str().unwrap());
    let home = home.canonicalize().unwrap();
    let workspace = workspace.canonicalize().unwrap();
    let settings = settings.canonicalize().unwrap();
    assert!(!home.starts_with("/tmp"));
    assert!(!home.starts_with(&workspace) && !workspace.starts_with(&home));
    for other in [&home, &workspace] {
        assert!(!settings.starts_with(other) && !other.starts_with(&settings));
    }
    let identity_and_mode = |path: &Path| {
        let meta = fs::metadata(path).unwrap();
        (meta.uid(), meta.mode() & 0o7777)
    };
    assert_eq!(identity_and_mode(&home), (0, 0o700));
    assert!(fs::read_dir(&home).unwrap().next().is_none());

    let settings_file = settings.join("settings.json");
    assert_eq!(identity_and_mode(&settings), (0, 0o755));
    assert_eq!(identity_and_mode(&settings_file), (0, 0o644));
    let expected = br#"{"modelProvider":"gemini","permissions":{"allow":["command(*)"],"deny":["write_file(/tmp)","read_url(*)","execute_url(*)","mcp(*)"]}}"#;
    assert_eq!(fs::read(&settings_file).unwrap(), expected);

    assert!(install(paths).is_err());
    let retry_home = root.path().join("retry-home");
    assert!(
        install(AntigravityPaths {
            private_home: &retry_home,
            ..paths
        })
        .is_err()
    );
    assert!(!retry_home.exists());
    assert_eq!(fs::read(settings_file).unwrap(), expected);
}
