//! Epic 0 W1: one docker-local executor with the Claude and Codex harnesses. The node's
//! native configuration lists both, its inventory advertises both, and each offer's
//! `harness.harness` selects the launch.
#[path = "workspace_package.rs"]
mod workspace_package;

use aq_session_protocol::{ArtifactRef, Digest};
use aq_worker::native::{
    launch::claude_docker::DockerHarness,
    result::ResultInstallationPins,
    runner::{ExecutorConfig, NativeConfig, launch_pins},
};
use serde_json::{Value, json};
use std::os::unix::fs::PermissionsExt;

fn artifact(id: &str) -> Value {
    json!({"id": id, "version": "1", "digest": Digest::of(id.as_bytes())})
}
fn reference(id: &str) -> ArtifactRef {
    serde_json::from_value(artifact(id)).unwrap()
}
/// The installed Claude docker-local executor (as the service template has it).
fn executor(codex: Option<Value>) -> Value {
    let pinned = |id: &str, path: &str| json!({"artifact": artifact(id), "path": path});
    let template = format!("sha256:{}", "5".repeat(64));
    let mut wire = json!({
        "kind": "claude-docker-local-result-local-v1",
        "composite_definition": "/var/lib/aq/composite.json",
        "settings": {
            "environment": artifact("environment"),
            "host": {
                "claude_executable": "/opt/aq/bin/claude", "columns": 120, "rows": 40,
                "docker_local": {"shared_root_fs": true, "socket": "/run/user/1000/aq-sandbox/podman.sock",
                    "templates": [{"digest": template, "image": format!("registry.invalid/aq-template@{template}")}]},
                "helper": pinned("aq.host/aq-session-host", "/var/lib/aq/aq-session-host"),
                "tmux": pinned("aq.host/tmux", "/usr/bin/tmux"),
                "max_workspace_bytes": 268435456, "renderer": artifact("renderer"),
                "root": "/var/lib/aq/host", "template": template
            }
        }
    });
    if let Some(codex) = codex {
        wire["settings"]["codex"] = codex;
    }
    wire
}
fn codex() -> Value {
    json!({
        "adapter": artifact("aq.codex-docker-result-local-adapter"),
        "environment": artifact("environment"),
        "composite_definition": "/var/lib/aq/codex-composite.json",
        "executable": "/opt/aq/bin/codex",
    })
}
/// A whole native configuration of a node with this executor and inventory.
fn native(dir: &std::path::Path, executor: Value, qualifications: &[&str]) -> Value {
    use aq_admission::preparation_v2::{contract_artifact, required_features};
    json!({
        "schema_version": 1,
        "state_dir": dir,
        "git_root": dir.join("git"),
        "git_socket": dir.join("git.sock"),
        "capacity": {"slots": 4, "memory_bytes": 4096, "cpu_millis": 1000, "disk_bytes": 4096},
        "runtime": {"runtime": artifact("runtime"), "qualification": artifact("qualification")},
        "adapter": artifact("aq.claude-result-local-adapter"),
        "renderer": artifact("renderer"),
        "adapter_manifest": dir.join("not-created-manifest"),
        "adapter_manifest_digest": Digest::of(b"manifest"),
        "capabilities": [],
        "features": [],
        "negotiation": {"contract": contract_artifact().unwrap(), "features": required_features()},
        "source_profile": artifact("source"),
        "maximum_preparation_ms": 1000,
        "inventory_definition": dir.join("not-created-inventory"),
        "inventory_reference": artifact("inventory"),
        "inventory_adapter": artifact("inventory-adapter"),
        "inventory_evidence": artifact("inventory-evidence"),
        "harness_qualifications": qualifications.iter().map(|q| artifact(q)).collect::<Vec<_>>(),
        "inventory_ttl_ms": 1000,
        "executor": executor,
    })
}
fn load(dir: &std::path::Path, config: &Value) -> anyhow::Result<NativeConfig> {
    let path = dir.join("native.json");
    let _ = std::fs::remove_file(&path);
    super::write_private(&path, &serde_json::to_vec(config).unwrap());
    NativeConfig::load(&path)
}

/// An installed Claude-only node still loads with no Codex harness; the same executor
/// with a `codex` block, and both harness qualifications in its inventory, offers both.
#[test]
fn native_config_lists_one_docker_local_executor_with_claude_and_codex() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let claude = load(&dir, &native(&dir, executor(None), &["aq.harness/claude"])).unwrap();
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &claude.executor
    else {
        panic!("Claude docker-local executor expected");
    };
    assert!(settings.codex.is_none());
    assert!(settings.opencode.is_none());

    let both = [
        "aq.harness/claude-docker-local",
        "aq.harness/codex-docker-local",
    ];
    let config = load(&dir, &native(&dir, executor(Some(codex())), &both)).unwrap();
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor
    else {
        panic!("Claude docker-local executor expected");
    };
    let codex_settings = settings.codex.as_ref().expect("codex harness");
    assert_eq!(
        codex_settings.executable,
        std::path::Path::new("/opt/aq/bin/codex")
    );
    assert_eq!(
        codex_settings.adapter,
        reference("aq.codex-docker-result-local-adapter")
    );
    assert_eq!(codex_settings.environment, settings.environment);
    assert_eq!(
        config.harness_qualifications,
        both.map(reference).to_vec(),
        "the inventory advertises both harnesses"
    );

    // Closed shapes: an unknown or missing Codex key, or a repeated qualification, is refused.
    let mut extra = codex();
    extra["sandbox"] = json!("workspace-write");
    assert!(load(&dir, &native(&dir, executor(Some(extra)), &both)).is_err());
    let mut missing = codex();
    missing
        .as_object_mut()
        .unwrap()
        .remove("composite_definition");
    assert!(load(&dir, &native(&dir, executor(Some(missing)), &both)).is_err());
    let repeated = [both[1], both[1]];
    assert!(load(&dir, &native(&dir, executor(Some(codex())), &repeated)).is_err());
}

#[test]
fn hosted_inventory_qualifications_require_the_opted_in_launch_image() {
    use aq_worker::backend::TemplateDigest;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let mut executor = executor(Some(codex()));
    executor["settings"]["antigravity"] = json!({
        "adapter": artifact("aq.antigravity-docker-result-local-adapter"),
        "environment": artifact("environment"),
        "composite_definition": dir.join("antigravity-composite.json"),
        "executable": "/opt/aq/harnesses/antigravity/agy",
    });
    let image = executor["settings"]["host"]["template"]
        .as_str()
        .unwrap()
        .to_owned();
    let digest = TemplateDigest::parse(image.clone()).unwrap();
    let wrong = TemplateDigest::parse(format!("sha256:{}", "6".repeat(64))).unwrap();
    let mut config = native(&dir, executor, &["claude", "codex"]);
    let default = load(&dir, &config).unwrap();
    assert_eq!(
        default.inventory_profile(Some(&digest)).0,
        default.harness_qualifications
    );
    config["template_allowlist"] = json!({
        "path": "template-allowlist.json", "antigravity": true,
        "advertise": [{"environment": "qualified@2", "estimated_cold_start_ms": 0,
                       "estimated_cold_start_cost": {"currency":"USD", "micros":0}}]
    });
    config["template_harness_qualifications"] = json!({"antigravity": artifact("antigravity")});
    let allowlist = |version: &str| {
        std::fs::write(dir.join("template-allowlist.json"), json!({
            "schema_version": 1, "entries": [{"name":"qualified", "version":"2", "image_digest":image,
               "harness_versions":{"antigravity":version, "opencode":"1.19.6"}}]
        }).to_string()).unwrap();
    };
    allowlist("1.5.25");
    let opted_in = load(&dir, &config).unwrap();
    assert_eq!(
        opted_in.inventory_profile(Some(&digest)).0,
        ["claude", "codex", "antigravity"].map(reference)
    );
    for resolved in [None, Some(&wrong)] {
        assert_eq!(
            opted_in.inventory_profile(resolved).0,
            default.harness_qualifications
        );
    }
    allowlist("1.5.24");
    let drift = load(&dir, &config).unwrap();
    assert_eq!(
        drift.inventory_profile(Some(&digest)).0,
        opted_in.inventory_profile(Some(&digest)).0
    );
    assert_eq!(
        drift.inventory_profile(Some(&wrong)).0,
        default.harness_qualifications
    );
    allowlist("latest");
    assert!(load(&dir, &config).is_err());
    allowlist("1.5.25");
    config["executor"]["settings"]
        .as_object_mut()
        .unwrap()
        .remove("antigravity");
    assert!(load(&dir, &config).is_err());
}

/// OpenCode on Ollama is advertised (its own inventory qualification) only by a
/// node whose OpenCode settings name an Ollama endpoint; a node without one cannot
/// advertise it, so it is never offered such an attempt.
#[test]
fn opencode_on_ollama_is_advertised_only_with_an_ollama_endpoint() {
    use aq_opencode_mapper::ollama::QUALIFICATION;
    use aq_worker::backend::TemplateDigest;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let dir = dir.path().canonicalize().unwrap();
    let opencode = |ollama: Option<&str>| {
        let mut executor = executor(Some(codex()));
        executor["settings"]["opencode"] = json!({
            "adapter": artifact("aq.opencode-result-local-adapter"),
            "environment": artifact("environment"),
            "composite_definition": dir.join("opencode-composite.json"),
            "executable": "/opt/aq/bin/opencode",
        });
        if let Some(endpoint) = ollama {
            executor["settings"]["opencode"]["ollama"] = json!(endpoint);
        }
        executor
    };
    let image = opencode(None)["settings"]["host"]["template"]
        .as_str()
        .unwrap()
        .to_owned();
    let digest = TemplateDigest::parse(image.clone()).unwrap();
    std::fs::write(dir.join("template-allowlist.json"), json!({
        "schema_version": 1, "entries": [{"name":"qualified", "version":"2", "image_digest":image,
           "harness_versions":{"opencode":"1.19.6"}}]
    }).to_string()).unwrap();
    let profile = |ollama: Option<&str>, qualifications: &[&str]| {
        let mut config = native(&dir, opencode(ollama), &["claude", "codex"]);
        config["template_allowlist"] = json!({
            "path": "template-allowlist.json", "opencode": true,
            "advertise": [{"environment": "qualified@2", "estimated_cold_start_ms": 0,
                           "estimated_cold_start_cost": {"currency":"USD", "micros":0}}]
        });
        let named: serde_json::Map<_, _> = qualifications
            .iter()
            .map(|q| {
                (
                    q.to_string(),
                    if *q == QUALIFICATION {
                        json!(aq_node_service::ollama_inventory::qualification())
                    } else {
                        artifact(q)
                    },
                )
            })
            .collect();
        config["template_harness_qualifications"] = json!(named);
        config
    };
    let node = |ollama, qualifications: &[&str]| load(&dir, &profile(ollama, qualifications));
    let mut dual = profile(Some("127.0.0.1:11434"), &["opencode", QUALIFICATION]);
    dual["executor"]["settings"]["opencode"]["magnitude"] = json!("127.0.0.1:10100");
    assert!(load(&dir, &dual).is_err());
    dual["template_harness_qualifications"]["opencode-magnitude"] =
        json!(aq_node_service::ollama_inventory::magnitude_qualification());
    let configured = load(&dir, &dual).unwrap();
    let (pins, endpoints) = configured.inventory_profile(Some(&digest));
    assert_eq!(pins, ["claude", "codex", "opencode"].map(reference));
    assert!(endpoints.unwrap().magnitude.is_some());
    assert!(configured.inventory_profile(None).1.is_none());
    dual["template_harness_qualifications"]["opencode-magnitude"] =
        json!(aq_node_service::ollama_inventory::qualification());
    assert!(load(&dir, &dual).is_err());
    // The desktop: an Ollama endpoint, so it advertises OpenCode on Ollama.
    let desktop = node(Some("127.0.0.1:11434"), &["opencode", QUALIFICATION]).unwrap();
    assert_eq!(
        desktop.inventory_profile(Some(&digest)).0,
        ["claude", "codex", "opencode"].map(reference)
    );
    assert!(
        node(Some("127.0.0.1:11434"), &["opencode"]).is_err(),
        "endpoint, not advertised"
    );
    assert!(desktop.inventory_profile(Some(&digest)).1.is_some());
    assert!(desktop.inventory_profile(None).1.is_none());
    let bundled = "aq.provider-record-harness-qualification/opencode";
    let config = native(
        &dir,
        opencode(Some("127.0.0.1:11434")),
        &["claude", "codex", bundled],
    );
    let node_with_bundle = load(&dir, &config).unwrap();
    let (pins, endpoint) = node_with_bundle.inventory_profile(Some(&digest));
    assert!(endpoint.is_some());
    assert_eq!(pins, ["claude", "codex", bundled].map(reference));
    assert_eq!(
        node_with_bundle.inventory_profile(None).0,
        ["claude", "codex"].map(reference)
    );
    // The laptop: no endpoint, so the Ollama qualification is refused at load.
    let refused = node(None, &["opencode", QUALIFICATION]).err().unwrap();
    assert!(
        format!("{refused:#}").contains(QUALIFICATION),
        "{refused:#}"
    );
    let laptop = node(None, &["opencode"]).unwrap();
    let advertised = laptop.inventory_profile(Some(&digest)).0;
    assert!(!advertised.contains(&reference(QUALIFICATION)));
    // The endpoint's origin rule holds at load: no routable address or name.
    for bad in ["192.168.1.20:11434", "localhost:11434", "127.0.0.1:0"] {
        assert!(
            node(Some(bad), &["opencode", QUALIFICATION]).is_err(),
            "{bad}"
        );
    }
}

fn pins(adapter: &str) -> ResultInstallationPins {
    ResultInstallationPins {
        adapter: reference(adapter),
        contract: aq_agent_result_local::artifact(),
        client_manifest: reference("aq.agent-result-client-installation"),
        client_executable: reference("client"),
        environment: reference("environment"),
        recipe: reference("recipe"),
        permission_digest: Digest::of(b"plan"),
        reserved_client_bytes: 64 * 1024 * 1024,
    }
}
/// Every recipe a result adapter profile can name is an installable pin, the
/// Codex docker-local one included; an unknown recipe is not.
#[test]
fn installation_pins_accept_each_known_recipe_only() {
    for recipe in [
        aq_codex_mapper::result_local_recipe_artifact(),
        aq_codex_mapper::interactive_result_local_recipe_artifact(),
        aq_worker::native::adapter::claude::docker_local_recipe_artifact(),
        aq_codex_mapper::docker_local::recipe_artifact(),
        aq_antigravity_mapper::docker_local::recipe_artifact(),
        aq_worker::native::adapter::opencode::docker_local_recipe_artifact(),
    ] {
        let mut known = pins("adapter");
        known.recipe = recipe;
        known.validate().unwrap();
    }
    assert!(pins("adapter").validate().is_err());
}
/// The offer's `harness.harness` picks the result pins and so the launch; Codex needs
/// the node's Codex settings, and any other harness is refused before a launch.
#[test]
fn launch_selection_follows_the_offered_harness() {
    let claude = pins("aq.claude-result-local-adapter");
    let codex = pins("aq.codex-docker-result-local-adapter");
    let selected = launch_pins("claude", Some(&claude), Some(&codex), None, None).unwrap();
    assert_eq!(selected, (DockerHarness::Claude, claude.clone()));
    let selected = launch_pins("codex", Some(&claude), Some(&codex), None, None).unwrap();
    assert_eq!(selected, (DockerHarness::Codex, codex.clone()));
    // A Claude-only node: Claude as before, Codex refused.
    assert_eq!(
        launch_pins("claude", Some(&claude), None, None, None)
            .unwrap()
            .1,
        claude
    );
    let refused = launch_pins("codex", Some(&claude), None, None, None).unwrap_err();
    assert!(
        refused.to_string().contains("no Codex harness"),
        "{refused:#}"
    );
    for other in ["gemini", "opencode", "", "Claude"] {
        assert!(
            launch_pins(other, Some(&claude), Some(&codex), None, None).is_err(),
            "{other}"
        );
    }
    assert!(launch_pins("claude", None, Some(&codex), None, None).is_err());
    let antigravity = pins("aq.antigravity-docker-result-local-adapter");
    let selected = launch_pins(
        "antigravity",
        Some(&claude),
        Some(&codex),
        None,
        Some(&antigravity),
    )
    .unwrap();
    assert_eq!(selected, (DockerHarness::Antigravity, antigravity));
}

#[test]
fn opencode_offer_uses_preflighted_native_executor_pins() {
    use aq_session_protocol::Text;
    use aq_worker::native::{
        adapter::result_profile::ResultAdapterKind,
        runner::{InstalledExecutor, NativeExecutor},
    };

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = dir.join("host");
    std::fs::create_dir(&host).unwrap();
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700)).unwrap();
    let program = dir.join("pinned-program");
    std::fs::write(&program, b"test program").unwrap();

    let mut claude = super::result_profile::definition();
    claude.profile = ResultAdapterKind::Claude2318DockerLocalV1;
    claude.recipe = claude.recipe_artifact();
    let claude_body = dir.join("claude.json");
    super::write_private(&claude_body, &claude.encode().unwrap());
    let mut config = native(&dir, executor(None), &["aq.harness/claude-docker-local"]);
    config["adapter"] = json!(claude.artifact().unwrap());
    config["executor"]["composite_definition"] = json!(claude_body);
    let settings = &mut config["executor"]["settings"];
    settings["host"]["root"] = json!(host);
    for program_pin in ["helper", "tmux"] {
        settings["host"][program_pin]["path"] = json!(program);
        settings["host"][program_pin]["artifact"]["digest"] = json!(Digest::of(b"test program"));
    }

    let mut opencode = claude.clone();
    opencode.profile = ResultAdapterKind::OpenCode11835DockerLocalV1;
    opencode.recipe = opencode.recipe_artifact();
    opencode.environment = reference("opencode-environment");
    let opencode_body = dir.join("opencode.json");
    super::write_private(&opencode_body, &opencode.encode().unwrap());
    let adapter = opencode.artifact().unwrap();
    let mut offered = super::result_profile::manifest(true).harness;
    offered.harness = Text::new("opencode").unwrap();
    offered.cli_version = Text::new("1.19.6").unwrap();
    offered.adapter = adapter.clone();
    offered.environment = opencode.environment.clone();

    let worker = dir.join("worker.json");
    super::write_worker_config(&worker);
    let worker = aq_worker::config::WorkerConfig::load(&worker).unwrap();
    let preflight = |wire: &Value| -> anyhow::Result<_> {
        let config = load(&dir, wire)?;
        let mut executor = InstalledExecutor::configured(&worker, &config)?.unwrap();
        executor.preflight(&config)?;
        let InstalledExecutor::Claude(executor) = executor else {
            panic!("docker-local executor expected");
        };
        Ok(executor)
    };
    #[cfg(not(feature = "project_environments"))]
    {
        // The default required channel promises worker-local commit recording.
        // Without that feature preflight must refuse, even for a valid installation.
        let refused = preflight(&config).err().unwrap();
        let message = format!("{refused:#}");
        assert!(message.contains("upgrade_required"), "{message}");
        assert!(message.contains(aq_agent_channel::COMMIT_PATH), "{message}");
        assert!(message.contains("project_environments=false"), "{message}");
        // Pin selection itself needs no channel; keep exercising it in this build.
        config["executor"]["settings"]["host"]["agent_channel"] = json!("disabled");
    }
    let legacy = preflight(&config).unwrap();
    assert!(legacy.select_launch_pins(&offered).is_err());
    let claude_harness = super::result_profile::manifest(true).harness;
    let claude_selection = legacy.select_launch_pins(&claude_harness).unwrap();

    let opencode_settings = json!({
        "adapter": adapter,
        "environment": opencode.environment,
        "composite_definition": opencode_body,
        "executable": "/opt/aq/bin/opencode",
    });
    config["executor"]["settings"]["opencode"] = opencode_settings;
    // OpenCode with no model route enabled is refused at preflight.
    let refused = preflight(&config).err().unwrap();
    assert!(
        format!("{refused:#}").contains("no model route"),
        "{refused:#}"
    );
    config["executor"]["settings"]["opencode"]["ollama"] = json!("127.0.0.1:11434");
    let installed = preflight(&config).unwrap();
    assert_eq!(
        installed.select_launch_pins(&offered).unwrap(),
        (
            DockerHarness::OpenCode,
            ResultInstallationPins::of(&adapter, &opencode, opencode.permission_digest.clone()),
        ),
    );
    assert_eq!(
        installed.select_launch_pins(&claude_harness).unwrap(),
        claude_selection
    );
    for field in ["adapter", "environment"] {
        let mut mismatch = offered.clone();
        match field {
            "adapter" => mismatch.adapter.digest = Digest::of(b"mismatched adapter"),
            _ => mismatch.environment.digest = Digest::of(b"mismatched environment"),
        }
        assert!(installed.select_launch_pins(&mismatch).is_err(), "{field}");
        let mut mismatch = config.clone();
        mismatch["executor"]["settings"]["opencode"][field]["digest"] =
            json!(Digest::of(b"mismatched setting"));
        assert!(preflight(&mismatch).is_err(), "{field}");
    }
    let mut foreign = opencode.clone();
    foreign.runtime = reference("other-runtime");
    let foreign_body = dir.join("foreign-runtime.json");
    super::write_private(&foreign_body, &foreign.encode().unwrap());
    let mut wrong_runtime = config.clone();
    wrong_runtime["executor"]["settings"]["opencode"]["adapter"] =
        json!(foreign.artifact().unwrap());
    wrong_runtime["executor"]["settings"]["opencode"]["composite_definition"] = json!(foreign_body);
    assert!(preflight(&wrong_runtime).is_err());
    for path in [dir.join("absent-definition"), claude_body] {
        let mut wrong_definition = config.clone();
        wrong_definition["executor"]["settings"]["opencode"]["composite_definition"] = json!(path);
        assert!(preflight(&wrong_definition).is_err());
    }
}

/// Gate 1 (2026-11-18): the driver is the worker's own executable, so the two cannot be
/// out of step. A template that still names a separate driver is refused.
#[test]
fn the_driver_is_the_running_executable_and_cannot_be_configured() {
    use sha2::Digest as _;
    let (driver, bytes) = aq_worker::native::launch::claude_docker::own_driver().unwrap();
    let own = std::fs::canonicalize(std::env::current_exe().unwrap()).unwrap();
    let image = std::fs::read(&own).unwrap();
    assert_eq!(driver.path, own);
    assert_eq!(bytes, image.len() as u64);
    assert_eq!(driver.artifact.id.as_str(), "aq.claude-docker-local-driver");
    assert_eq!(
        driver.artifact.digest.as_str(),
        format!("{:x}", sha2::Sha256::digest(&image))
    );

    assert!(serde_json::from_value::<ExecutorConfig>(executor(None)).is_ok());
    let mut pinned = executor(None);
    pinned["settings"]["host"]["driver"] = json!({
        "artifact": artifact("aq.claude-docker-local-driver"),
        "path": "/var/lib/aq/aq-sandbox-driver",
    });
    let refused = serde_json::from_value::<ExecutorConfig>(pinned)
        .err()
        .unwrap();
    assert!(refused.to_string().contains("driver"), "{refused}");
}

/// Spec 0017: an offer in an admitted environment carries that environment's result
/// adapter Definition (`harness.adapter`, retained in the offer) and the environment's
/// definition (`harness.environment`). Its pins are the node's installed pins for that
/// adapter and environment: exactly what the result channel derives from the offer's
/// Definition. A Definition that differs in anything the node installed is refused there,
/// before launch.
#[cfg(feature = "project_environments")]
#[test]
fn an_offer_in_an_admitted_environment_takes_the_pins_of_its_definition() {
    use aq_worker::native::adapter::result_profile::{ResultAdapterDefinition, ResultAdapterKind};
    use aq_worker::native::runner::offered_pins;
    let plan = Digest::of(b"plan");
    let boot = ResultAdapterDefinition {
        schema_version: 1,
        profile: ResultAdapterKind::Claude2318DockerLocalV1,
        runtime: reference("runtime"),
        environment: reference("environment"),
        client_manifest: reference("aq.agent-result-client-installation"),
        client_executable: reference("client"),
        contract: aq_agent_result_local::artifact(),
        recipe: aq_worker::native::adapter::claude::docker_local_recipe_artifact(),
        permission_digest: plan.clone(),
        additional_permission_digests: vec![],
        reserved_client_bytes: 64 * 1024 * 1024,
    };
    let revision = aq_session_protocol::Text::new("1").unwrap();
    let adapter = |d: &ResultAdapterDefinition| d.artifact_at_revision(&revision).unwrap();
    let installed = ResultInstallationPins::of(&adapter(&boot), &boot, plan.clone());
    let harness = |d: &ResultAdapterDefinition| aq_session_protocol::HarnessSettings {
        harness: aq_session_protocol::Text::new("claude").unwrap(),
        cli_version: aq_session_protocol::Text::new(aq_harness_catalog::CLAUDE_CLI_VERSION)
            .unwrap(),
        adapter: adapter(d),
        environment: d.environment.clone(),
        required_capabilities: vec![],
    };
    // The boot environment keeps the installed pins.
    assert_eq!(offered_pins(&installed, &harness(&boot)), installed);
    let web = ResultAdapterDefinition {
        environment: reference("proj.web"),
        ..boot.clone()
    };
    let pins = offered_pins(&installed, &harness(&web));
    assert_ne!(pins.adapter, installed.adapter);
    assert_eq!(
        pins,
        ResultInstallationPins::of(&adapter(&web), &web, plan.clone())
    );
    // A client this node has not installed: the channel's pins differ, so it is refused.
    let foreign = ResultAdapterDefinition {
        client_executable: reference("another-client"),
        ..web
    };
    let pins = offered_pins(&installed, &harness(&foreign));
    assert_ne!(
        pins,
        ResultInstallationPins::of(&adapter(&foreign), &foreign, plan)
    );
}

#[test]
fn native_commands_name_missing_installation_paths() {
    use aq_worker::native::adapter::result_profile::ResultAdapterKind;
    use aq_worker::native::runner::{InstalledExecutor, NativeExecutor};

    let temp = tempfile::tempdir().unwrap();
    let dir = temp.path().canonicalize().unwrap();
    std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let host = dir.join("host");
    std::fs::create_dir(&host).unwrap();
    std::fs::set_permissions(&host, std::fs::Permissions::from_mode(0o700)).unwrap();
    let program = dir.join("program");
    std::fs::write(&program, b"test program").unwrap();
    let mut definition = super::result_profile::definition();
    definition.profile = ResultAdapterKind::Claude2318DockerLocalV1;
    definition.recipe = definition.recipe_artifact();
    let composite = dir.join("composite.json");
    super::write_private(&composite, &definition.encode().unwrap());
    let mut config = native(&dir, executor(None), &["aq.harness/claude-docker-local"]);
    config["adapter"] = json!(definition.artifact().unwrap());
    config["executor"]["composite_definition"] = json!(composite);
    config["executor"]["settings"]["host"]["root"] = json!(host);
    // This fixture checks installation paths, independently of commit recording.
    #[cfg(not(feature = "project_environments"))]
    {
        config["executor"]["settings"]["host"]["agent_channel"] = json!("disabled");
    }
    for name in ["helper", "tmux"] {
        config["executor"]["settings"]["host"][name]["path"] = json!(program);
        config["executor"]["settings"]["host"][name]["artifact"]["digest"] =
            json!(Digest::of(b"test program"));
    }
    let worker = dir.join("worker.toml");
    super::write_worker_config(&worker);
    let loaded = load(&dir, &config).unwrap();
    let worker_config = aq_worker::config::WorkerConfig::load(&worker).unwrap();
    InstalledExecutor::configured(&worker_config, &loaded)
        .unwrap()
        .unwrap()
        .preflight(&loaded)
        .unwrap();

    for pointer in [
        "/state_dir",
        "/executor/composite_definition",
        "/executor/settings/host/root",
        "/executor/settings/host/helper/path",
        "/executor/settings/host/tmux/path",
    ] {
        let missing = dir.join(format!("missing-{}", pointer.replace('/', "-")));
        let mut broken = config.clone();
        *broken.pointer_mut(pointer).unwrap() = json!(missing);
        super::write_private(
            &dir.join("native.json"),
            &serde_json::to_vec(&broken).unwrap(),
        );
        super::assert_refusal(&worker, &dir.join("native.json"), missing.to_str().unwrap());
    }
}

#[test]
fn inventory_preserves_receipt_digest_and_serializes_local_route_separately() {
    use aq_admission::scoped_presence::{InventoryV2, inventory_schema};
    let fixture = include_str!(
        "../../../../vendor/aq-admission-0.1.13/artifacts/scoped-presence-inventory.fixture.json"
    );
    let mut report: InventoryV2 = serde_json::from_str(fixture).unwrap();
    assert_eq!(
        report.digest().unwrap().as_str(),
        "8aa4e53f52c880268557d0982c2ac7aa19d63ce2189c193e14fe4f791ca44ebb"
    );
    let schema: Value = serde_json::from_str(include_str!(
        "../../../../vendor/aq-admission-0.1.13/artifacts/scoped-presence-inventory.schema.json"
    ))
    .unwrap();
    assert_eq!(inventory_schema(), schema);
    let key = aq_opencode_mapper::ollama::QUALIFICATION;
    let route = aq_node_service::ollama_inventory::qualification();
    report
        .template_harness_qualifications
        .insert(key.to_owned(), route.clone());
    report.ollama_models = vec!["qwen3.8:27b-96k".into(), "qwen3.5:9b".into()];
    report.validate().unwrap();
    let json = serde_json::to_value(&report).unwrap();
    assert_eq!(json["template_harness_qualifications"][key], json!(route));
    assert!(!report.qualifications.contains(&route));
    report.ollama_models.push("qwen3.5:9b".into());
    assert!(report.validate().is_err());
}
