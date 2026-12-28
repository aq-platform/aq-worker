use aq_admission::{ArtifactKind, RetainedArtifact};
use aq_session_protocol::Text;
use aq_session_protocol::{ArtifactRef, Digest, LaunchManifest, Validate};
use aq_worker::native::{
    ArtifactAssembly, VerifiedArtifact,
    adapter::result_client::MAX_RESULT_CLIENT_INSTALLATION_BYTES,
    adapter::result_profile::{ExpectedResultAdapter, ResultAdapterDefinition, ResultAdapterKind},
    journal::RuntimeIdentity,
};
fn reference(name: &str) -> ArtifactRef {
    ArtifactRef {
        id: Text::new(name).unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(name.as_bytes()),
    }
}
pub(super) fn definition() -> ResultAdapterDefinition {
    ResultAdapterDefinition {
        schema_version: 1,
        profile: ResultAdapterKind::Codex0166TrustedNodeNamedReadonlyLocalV1,
        runtime: reference("runtime"),
        environment: reference("environment"),
        client_manifest: ArtifactRef {
            id: Text::new("aq.agent-result-client-installation").unwrap(),
            ..reference("client-installation")
        },
        client_executable: reference("client-image"),
        contract: aq_agent_result_local::artifact(),
        recipe: aq_codex_mapper::result_local_recipe_artifact(),
        permission_digest: Digest::of(b"permissions"),
        additional_permission_digests: vec![],
        reserved_client_bytes: MAX_RESULT_CLIENT_INSTALLATION_BYTES,
    }
}
fn descriptor(value: &ResultAdapterDefinition) -> RetainedArtifact {
    RetainedArtifact {
        artifact: value.artifact().unwrap(),
        kind: ArtifactKind::Definition,
        bytes: value.encode().unwrap().len() as u64,
        retention_receipt: reference("retention"),
        retained_at_ms: 1,
        retain_until_ms: 10000,
    }
}
fn retained(descriptor: RetainedArtifact, bytes: &[u8]) -> VerifiedArtifact {
    let mut download = ArtifactAssembly::new(descriptor).unwrap();
    download.append(0, bytes).unwrap();
    download.finish().unwrap()
}
#[test]
fn composite_selection_is_canonical_closed_and_independently_pinned() {
    let value = definition();
    let bytes = value.encode().unwrap();
    ResultAdapterDefinition::decode(&bytes).unwrap();
    assert!(ResultAdapterDefinition::decode(&serde_json::to_vec_pretty(&value).unwrap()).is_err());
    let runtime = RuntimeIdentity {
        runtime: value.runtime.clone(),
        qualification: reference("independent-runtime-qualification"),
    };
    let adapter = value.artifact().unwrap();
    value
        .validate_selected(ExpectedResultAdapter {
            adapter: &adapter,
            runtime: &runtime,
            environment: &value.environment,
        })
        .unwrap();
    let wrong = reference("wrong");
    let wrong_runtime = RuntimeIdentity {
        runtime: wrong.clone(),
        qualification: runtime.qualification.clone(),
    };
    for (adapter, runtime, environment) in [
        (&wrong, &runtime, &value.environment),
        (&adapter, &wrong_runtime, &value.environment),
        (&adapter, &runtime, &wrong),
    ] {
        assert!(
            value
                .validate_selected(ExpectedResultAdapter {
                    adapter,
                    runtime,
                    environment
                })
                .is_err()
        );
    }
    for mode in 0..4 {
        let mut changed = value.clone();
        match mode {
            0 => changed.contract.digest = Digest::of(b"wrong contract"),
            1 => changed.recipe.digest = Digest::of(b"wrong recipe"),
            2 => changed.reserved_client_bytes = 0,
            _ => changed.client_manifest.id = Text::new("wrong-role").unwrap(),
        }
        assert!(ResultAdapterDefinition::decode(&changed.encode().unwrap()).is_err());
    }
}

#[test]
fn selected_definition_revision_preserves_schema_and_exact_retained_pins() {
    let mut value = definition();
    let historical = value.artifact().unwrap();
    assert_eq!(historical.version.as_str(), "1");
    let revision = Text::new("2").unwrap();
    let selected = value.artifact_at_revision(&revision).unwrap();
    assert_eq!(selected.id, historical.id);
    assert_eq!(selected.digest, historical.digest);
    assert_eq!(value.artifact().unwrap(), historical);
    value.client_manifest.version = revision.clone();
    let selected = value.artifact_at_revision(&revision).unwrap();
    let runtime = RuntimeIdentity {
        runtime: value.runtime.clone(),
        qualification: reference("independent-runtime-qualification"),
    };
    value
        .validate_selected(ExpectedResultAdapter {
            adapter: &selected,
            runtime: &runtime,
            environment: &value.environment,
        })
        .unwrap();
    let mut descriptor = descriptor(&value);
    descriptor.artifact = selected.clone();
    let body = retained(descriptor.clone(), &value.encode().unwrap());
    value
        .validate_retained(&selected, std::slice::from_ref(&descriptor), &body)
        .unwrap();
    assert!(
        value
            .validate_retained(&historical, &[descriptor], &body)
            .is_err()
    );
    let mut tampered = selected;
    tampered.digest = Digest::of(b"changed body");
    assert!(
        value
            .validate_selected(ExpectedResultAdapter {
                adapter: &tampered,
                runtime: &runtime,
                environment: &value.environment,
            })
            .is_err()
    );
    assert_eq!(value.schema_version, 1);
    assert_eq!(value.contract, aq_agent_result_local::artifact());
    assert_eq!(
        value.recipe,
        aq_codex_mapper::result_local_recipe_artifact()
    );
}
#[test]
fn retained_definition_requires_its_original_role_descriptor_bytes_and_selection() {
    let value = definition();
    let bytes = value.encode().unwrap();
    let descriptor = descriptor(&value);
    let body = retained(descriptor.clone(), &bytes);
    let selected = value.artifact().unwrap();
    value
        .validate_retained(&selected, std::slice::from_ref(&descriptor), &body)
        .unwrap();
    assert!(
        value
            .validate_retained(
                &reference("foreign adapter"),
                std::slice::from_ref(&descriptor),
                &body
            )
            .is_err()
    );
    assert!(value.validate_retained(&selected, &[], &body).is_err());
    assert!(
        value
            .validate_retained(&selected, &[descriptor.clone(), descriptor.clone()], &body)
            .is_err()
    );
    let mut other_role = descriptor.clone();
    other_role.kind = ArtifactKind::Context;
    let context = retained(other_role.clone(), &bytes);
    assert!(
        value
            .validate_retained(&selected, &[other_role], &context)
            .is_err()
    );
    assert!(
        value
            .validate_retained(&selected, std::slice::from_ref(&descriptor), &context)
            .is_err(),
        "same bytes do not substitute a differently retained role"
    );
    let mut other_descriptor = descriptor.clone();
    other_descriptor.retain_until_ms += 1;
    assert!(
        value
            .validate_retained(&selected, &[other_descriptor], &body)
            .is_err()
    );
}
/// The published manifest, as a Codex (`claude == false`) or Claude docker-local launch.
pub(super) fn manifest(claude: bool) -> LaunchManifest {
    let published: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../../vendor/aq-admission-0.1.7/artifacts/control.fixture.json"
    ))
    .unwrap();
    let mut manifest: LaunchManifest =
        serde_json::from_value(published["native_offer"]["offered"]["offer"]["manifest"].clone())
            .unwrap();
    manifest.terminal.input_enabled = false;
    manifest.model.spending_budget = None;
    if !claude {
        manifest.harness.harness = Text::new("codex").unwrap();
        manifest.harness.cli_version = Text::new(aq_codex_mapper::CODEX_CLI_VERSION).unwrap();
        manifest.model.provider = Text::new("openai").unwrap();
        manifest.model.reasoning = Text::new("low").unwrap();
        return manifest;
    }
    manifest.harness.harness = Text::new("claude").unwrap();
    manifest.harness.cli_version = Text::new(aq_harness_catalog::CLAUDE_CLI_VERSION).unwrap();
    manifest
        .harness
        .required_capabilities
        .retain(|c| c.id.as_str() != aq_session_protocol::NATIVE_CONFINEMENT_CAPABILITY);
    manifest
        .harness
        .required_capabilities
        .push(aq_session_protocol::Capability {
            id: Text::new(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY).unwrap(),
            version: 1,
        });
    manifest.model.provider = Text::new("anthropic").unwrap();
    // The published fixture says "standard", which the Claude recipe cannot map.
    manifest.model.reasoning = Text::new("default").unwrap();
    manifest
}
/// A role's operations as the server scopes them to one project and repository.
fn plan(
    operations: &[&str],
    project: u128,
    repository: u128,
) -> aq_session_protocol::PermissionPlan {
    let scopes: Vec<_> = operations
        .iter()
        .map(|operation| aq_session_protocol::Scope {
            operation: Text::new(*operation).unwrap(),
            resource: Text::new(format!(
                "project:{}/repository:{}",
                uuid::Uuid::from_u128(project),
                uuid::Uuid::from_u128(repository)
            ))
            .unwrap(),
        })
        .collect();
    aq_session_protocol::PermissionPlan {
        requested: scopes.clone(),
        effective: scopes.clone(),
        required: scopes,
        omissions: vec![],
    }
}
const DEVELOPER: &[&str] = &["task.read", "knowledge.read", "source.write"];
const REVIEWER: &[&str] = &["task.read", "knowledge.read"];

/// Spec 0014: the worker launches whatever permission plan a valid manifest carries. Another
/// role's operations, and the same operations on another project and repository, validate on
/// both result profiles against one installed definition; the adapter, the environment and the
/// manifest's own validity are still checked.
#[test]
fn any_permission_plan_of_a_valid_manifest_is_accepted_on_both_result_profiles() {
    for claude in [false, true] {
        let mut manifest = manifest(claude);
        let mut value = definition();
        if claude {
            value.profile = ResultAdapterKind::Claude2318DockerLocalV1;
            value.recipe = value.recipe_artifact();
        }
        value.environment = manifest.harness.environment.clone();
        // What the definition was installed with: one project's developer plan.
        value.permission_digest = permission_digest(&plan(DEVELOPER, 1, 1));
        manifest.harness.adapter = value.artifact().unwrap();
        for offered in [
            plan(DEVELOPER, 1, 1),
            plan(REVIEWER, 1, 1),
            plan(DEVELOPER, 2, 7),
            plan(REVIEWER, 2, 7),
            plan(&[], 3, 3),
        ] {
            let mut launch = manifest.clone();
            launch.permissions = offered;
            launch.validate().unwrap();
            value.validate_manifest(&launch).unwrap();
        }
        let mut invalid = manifest.clone();
        invalid.permissions = plan(REVIEWER, 1, 1);
        invalid.permissions.effective.clear();
        assert!(
            value.validate_manifest(&invalid).is_err(),
            "a plan that denies a required scope is not a valid manifest"
        );
        let mut wrong_adapter = manifest.clone();
        wrong_adapter.harness.adapter = reference("other adapter");
        assert!(value.validate_manifest(&wrong_adapter).is_err());
        let mut wrong_environment = manifest.clone();
        wrong_environment.harness.environment = reference("other environment");
        assert!(value.validate_manifest(&wrong_environment).is_err());
        let mut wrong_harness = manifest.clone();
        wrong_harness.harness.cli_version = Text::new("0.0.1").unwrap();
        assert!(value.validate_manifest(&wrong_harness).is_err());
    }
}

fn permission_digest(value: &impl serde::Serialize) -> Digest {
    let mut value = serde_json::to_value(value).unwrap();
    value.sort_all_objects();
    Digest::of(&serde_json::to_vec(&value).unwrap())
}
/// Installed definitions keep their bytes and digest: the old permission keys are still read
/// (on either profile, whatever they list) and no longer decide anything.
#[test]
fn a_definition_still_carrying_the_old_permission_keys_loads_and_is_selected() {
    for claude in [false, true] {
        let mut value = definition();
        if claude {
            value.profile = ResultAdapterKind::Claude2318DockerLocalV1;
            value.recipe = value.recipe_artifact();
        }
        let without = value.artifact().unwrap();
        value.additional_permission_digests = vec![
            permission_digest(&plan(REVIEWER, 1, 1)),
            value.permission_digest.clone(),
        ];
        let bytes = value.encode().unwrap();
        let loaded = ResultAdapterDefinition::decode(&bytes).unwrap();
        assert_eq!(loaded.encode().unwrap(), bytes);
        let adapter = loaded.artifact().unwrap();
        assert_ne!(adapter, without, "the keys stay part of the installed body");
        let runtime = RuntimeIdentity {
            runtime: loaded.runtime.clone(),
            qualification: reference("independent-runtime-qualification"),
        };
        loaded
            .validate_selected(ExpectedResultAdapter {
                adapter: &adapter,
                runtime: &runtime,
                environment: &loaded.environment,
            })
            .unwrap();
    }
}

/// Codex in the docker-local sandbox has its own result profile: its own adapter id
/// and recipe, and it accepts only container-confined Codex manifests.
#[test]
fn codex_docker_local_profile_selects_container_codex_manifests_only() {
    let mut value = definition();
    value.profile = ResultAdapterKind::Codex0166DockerLocalV1;
    value.recipe = value.recipe_artifact();
    assert_eq!(
        value.recipe,
        aq_codex_mapper::docker_local::recipe_artifact()
    );
    let bytes = value.encode().unwrap();
    let loaded = ResultAdapterDefinition::decode(&bytes).unwrap();
    assert!(loaded.is_codex_docker() && !loaded.is_claude_docker() && !loaded.interactive());
    let adapter = loaded.artifact().unwrap();
    assert_eq!(adapter.id.as_str(), "aq.codex-docker-result-local-adapter");

    let container = |mut m: LaunchManifest| {
        m.harness
            .required_capabilities
            .retain(|c| c.id.as_str() != aq_session_protocol::NATIVE_CONFINEMENT_CAPABILITY);
        m.harness
            .required_capabilities
            .push(aq_session_protocol::Capability {
                id: Text::new(aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY).unwrap(),
                version: 1,
            });
        m
    };
    let mut codex = container(manifest(false));
    let mut value = loaded;
    value.environment = codex.harness.environment.clone();
    codex.harness.adapter = value.artifact().unwrap();
    value.validate_manifest(&codex).unwrap();
    let mut previous = codex.clone();
    previous.harness.cli_version = Text::new("0.166.0").unwrap();
    assert!(value.validate_manifest(&previous).is_err());

    let mut native = manifest(false);
    native.harness.adapter = codex.harness.adapter.clone();
    native.harness.environment = codex.harness.environment.clone();
    assert!(
        value.validate_manifest(&native).is_err(),
        "Codex's own sandbox is not this recipe"
    );
    let mut claude = manifest(true);
    claude.harness.adapter = codex.harness.adapter.clone();
    claude.harness.environment = codex.harness.environment.clone();
    assert!(value.validate_manifest(&claude).is_err());
    let mut interactive = codex.clone();
    interactive.terminal.input_enabled = true;
    assert!(value.validate_manifest(&interactive).is_err());
}

#[cfg(feature = "provider_records")]
#[test]
fn provider_records_worker_accepts_current_claude_and_codex_image_definitions() {
    use aq_worker::native::result::ResultInstallationPins;

    for (harness, profile) in [
        ("claude", ResultAdapterKind::Claude2318DockerLocalV1),
        ("codex", ResultAdapterKind::Codex0166DockerLocalV1),
    ] {
        let mut value = definition();
        value.profile = profile;
        let recipe = &aq_harness_catalog::catalog()
            .harness(harness)
            .unwrap()
            .recipe;
        value.recipe = serde_json::from_value(serde_json::to_value(recipe).unwrap()).unwrap();
        assert_eq!(value.recipe.version.as_str(), "1");
        assert_eq!(value.recipe_artifact().version.as_str(), "2");
        let loaded = ResultAdapterDefinition::decode(&value.encode().unwrap()).unwrap();
        let adapter = loaded.artifact().unwrap();
        ResultInstallationPins::of(&adapter, &loaded, loaded.permission_digest.clone())
            .validate()
            .unwrap();
        value.recipe.digest = Digest::of(b"unexpected image recipe");
        assert!(ResultAdapterDefinition::decode(&value.encode().unwrap()).is_err());
    }
}

/// The long phase admits a docker-local harness only as its exact table row:
/// Codex 0.166 under the docker adapter, without terminal input, in a container.
#[test]
fn long_phase_admits_docker_local_codex_without_terminal_input() {
    use aq_admission::preparation_refresh_v1::PhasePolicy;
    let policy = PhasePolicy {
        schema_version: 3,
        maximum_preparation_ms: 30000,
        maximum_execution_lease_ms: 3600000,
        maximum_observation_ms: 2000,
    };
    let mut value: serde_json::Value = serde_json::from_slice(include_bytes!(
        "../../../aq-session-host/tests/fixtures/manifest.json"
    ))
    .unwrap();
    value["harness"]["harness"] = "codex".into();
    value["harness"]["cli_version"] = aq_codex_mapper::CODEX_CLI_VERSION.into();
    value["harness"]["adapter"]["id"] = "aq.codex-docker-result-local-adapter".into();
    value["harness"]["required_capabilities"] = serde_json::json!([
        {"id": "aq.harness.startup-context", "version": 1},
        {"id": aq_session_protocol::CONTAINER_CONFINEMENT_CAPABILITY, "version": 1},
        {"id": "aq.harness.stop", "version": 1}
    ]);
    value["terminal"]["input_enabled"] = false.into();
    let admit = |value: &serde_json::Value| {
        let manifest: LaunchManifest = serde_json::from_value(value.clone()).unwrap();
        policy.validate_for_manifest(&manifest)
    };
    admit(&value).unwrap();
    let mut input = value.clone();
    input["terminal"]["input_enabled"] = true.into();
    assert!(admit(&input).is_err());
    let mut version = value.clone();
    for rejected in ["0.166.0", "0.167.0"] {
        version["harness"]["cli_version"] = rejected.into();
        assert!(admit(&version).is_err());
    }
    let mut claude = value.clone();
    claude["harness"]["adapter"]["id"] = "aq.claude-result-local-adapter".into();
    assert!(admit(&claude).is_err());
}

/// The image recipe the server's vendored admission rows pin: with `provider_records` the
/// worker runs the catalog's version 2 recipe in its place (spec 0022 §3).
fn image_recipe(compiled: &ArtifactRef) -> String {
    let catalog = &aq_harness_catalog::catalog().harnesses;
    let harness = catalog.iter().find(|h| h.recipe.id == compiled.id.as_str());
    let harness = harness.unwrap();
    if cfg!(feature = "provider_records") {
        assert_eq!(harness.bundle_recipe.digest, compiled.digest.as_str());
        harness.recipe.digest.clone()
    } else {
        compiled.digest.as_str().to_owned()
    }
}

#[test]
fn antigravity_result_profile_and_long_phase_admit_the_same_headless_manifest() {
    use aq_admission::{DOCKER_LOCAL_PROFILES, preparation_refresh_v1::PhasePolicy};
    use aq_antigravity_mapper::{ANTIGRAVITY_CLI_VERSION, docker_local};

    let mut adapter = definition();
    adapter.profile = ResultAdapterKind::Antigravity1525DockerLocalV1;
    adapter.recipe = adapter.recipe_artifact();
    let mut offered = manifest(true);
    adapter.environment = offered.harness.environment.clone();
    let selected = adapter.artifact().unwrap();
    offered.harness.adapter = selected.clone();
    offered.harness.harness = Text::new("antigravity").unwrap();
    offered.harness.cli_version = Text::new(ANTIGRAVITY_CLI_VERSION).unwrap();
    offered.model.provider = Text::new("google").unwrap();
    offered.model.model = Text::new("gemini-3.8-flash-medium").unwrap();
    let row = DOCKER_LOCAL_PROFILES
        .iter()
        .find(|row| row.harness == "antigravity")
        .unwrap();
    assert_eq!(row.cli_version, ANTIGRAVITY_CLI_VERSION);
    assert_eq!(row.adapter, selected.id.as_str());
    assert_eq!(row.profile, docker_local::PROFILE);
    assert_eq!(row.recipe_id, adapter.recipe.id.as_str());
    assert_eq!(
        row.recipe_digest,
        Some(image_recipe(&adapter.recipe).as_str())
    );
    let loaded = ResultAdapterDefinition::decode(&adapter.encode().unwrap()).unwrap();
    assert!(loaded.is_antigravity_docker());
    let policy = PhasePolicy {
        schema_version: 3,
        maximum_preparation_ms: 30000,
        maximum_execution_lease_ms: 3600000,
        maximum_observation_ms: 2000,
    };
    loaded.validate_manifest(&offered).unwrap();
    policy.validate_for_manifest(&offered).unwrap();
    let argv = docker_local::launch_arguments(&loaded.recipe, &offered, true).unwrap();
    assert!(!argv.iter().any(|a| a == "--prompt-interactive"));
    assert!(argv.iter().any(|a| a == "stream-json"));
    #[cfg(feature = "provider_records")]
    {
        let mut v3 = loaded.clone();
        v3.recipe = docker_local::native_recipe_artifact();
        let mut native = offered.clone();
        native.harness.adapter = v3.artifact().unwrap();
        v3.validate_manifest(&native).unwrap();
        policy.validate_for_manifest(&native).unwrap();
        assert!(v3.validate_manifest(&offered).is_err());
        assert!(loaded.validate_manifest(&native).is_err());
        let argv = docker_local::launch_arguments(&v3.recipe, &native, true).unwrap();
        assert!(argv.iter().any(|a| a == "--prompt-interactive"));
        assert!(!argv.iter().any(|a| a == "stream-json"));
        assert!(docker_local::launch_arguments(&v3.recipe, &native, false).is_err());
        let mut drift = v3.recipe.clone();
        drift.digest = loaded.recipe.digest.clone();
        assert!(docker_local::launch_arguments(&drift, &native, true).is_err());
        native.terminal.input_enabled = true;
        assert!(v3.validate_manifest(&native).is_err());
        assert!(policy.validate_for_manifest(&native).is_err());
    }
    offered.terminal.input_enabled = true;
    assert!(loaded.validate_manifest(&offered).is_err());
    assert!(policy.validate_for_manifest(&offered).is_err());
}

#[test]
fn opencode_result_profile_and_long_phase_admit_the_same_headless_manifest() {
    use aq_admission::{OPENCODE_DOCKER_LOCAL_PROFILE as row, preparation_refresh_v1::PhasePolicy};
    use aq_worker::native::adapter::opencode::OPENCODE_CLI_VERSION;

    let mut adapter = definition();
    adapter.profile = ResultAdapterKind::OpenCode11835DockerLocalV1;
    adapter.recipe = adapter.recipe_artifact();
    let mut offered = manifest(true);
    adapter.environment = offered.harness.environment.clone();
    offered.harness.adapter = adapter.artifact().unwrap();
    offered.harness.harness = Text::new("opencode").unwrap();
    offered.harness.cli_version = Text::new(OPENCODE_CLI_VERSION).unwrap();
    offered.model.provider = Text::new("openai").unwrap();
    offered.model.model = Text::new("gpt-5.5").unwrap();
    assert_eq!(row.cli_version, OPENCODE_CLI_VERSION);
    assert_eq!(row.adapter, offered.harness.adapter.id.as_str());
    assert_eq!(serde_json::to_value(&adapter.profile).unwrap(), row.profile);
    assert_eq!(row.recipe_id, adapter.recipe.id.as_str());
    assert_eq!(
        row.recipe_digest,
        Some(image_recipe(&adapter.recipe).as_str())
    );

    let loaded = ResultAdapterDefinition::decode(&adapter.encode().unwrap()).unwrap();
    let policy = PhasePolicy {
        schema_version: 3,
        maximum_preparation_ms: 30000,
        maximum_execution_lease_ms: 3600000,
        maximum_observation_ms: 2000,
    };
    loaded.validate_manifest(&offered).unwrap();
    policy.validate_for_manifest(&offered).unwrap();
    let mut ollama = offered.clone();
    ollama.model.provider = Text::new("ollama").unwrap();
    assert!(loaded.validate_manifest(&ollama).is_err());
    offered.terminal.input_enabled = true;
    assert!(loaded.validate_manifest(&offered).is_err());
    assert!(policy.validate_for_manifest(&offered).is_err());
}

/// Each row uses the real mapper constant, recipe hash and compiled adapter id.
/// A change to any of those must be released with the shared catalog.
#[test]
fn compiled_harnesses_match_shared_catalog() {
    use aq_worker::native::adapter::{antigravity, claude, codex, opencode};
    for (name, version, profile) in [
        (
            "claude",
            claude::CLAUDE_CLI_VERSION,
            ResultAdapterKind::Claude2318DockerLocalV1,
        ),
        (
            "codex",
            codex::CODEX_CLI_VERSION,
            ResultAdapterKind::Codex0166DockerLocalV1,
        ),
        (
            "opencode",
            opencode::OPENCODE_CLI_VERSION,
            ResultAdapterKind::OpenCode11835DockerLocalV1,
        ),
        (
            "antigravity",
            antigravity::ANTIGRAVITY_CLI_VERSION,
            ResultAdapterKind::Antigravity1525DockerLocalV1,
        ),
    ] {
        let harness = aq_harness_catalog::catalog().harness(name).unwrap();
        let mut adapter = definition();
        adapter.profile = profile;
        adapter.recipe = adapter.recipe_artifact();
        assert_eq!(harness.cli_version, version, "{name} version");
        assert_eq!(
            harness.adapter_id,
            adapter.artifact().unwrap().id.as_str(),
            "{name} adapter"
        );
        assert_eq!(
            serde_json::to_value(&adapter.profile).unwrap(),
            harness.result_profile,
            "{name} profile"
        );
        // Spec 0022 §3: with `provider_records` a node launches from its bundles, under the
        // catalog's version 2 recipe.
        let recipe = if cfg!(feature = "provider_records") {
            &harness.bundle_recipe
        } else {
            &harness.recipe
        };
        assert_eq!(recipe.id, adapter.recipe.id.as_str(), "{name} recipe id");
        assert_eq!(
            recipe.version,
            adapter.recipe.version.as_str(),
            "{name} recipe version"
        );
        assert_eq!(
            recipe.digest,
            adapter.recipe.digest.as_str(),
            "{name} recipe digest"
        );
    }
}

#[test]
fn catalog_observation_parsers_match_compiled_sources() {
    use aq_observation::{
        Format, Source,
        lifecycle::{Binding, SessionIdentity},
    };
    for (name, format) in [
        ("claude", Format::ClaudeV1Jsonl9a9b8e8),
        ("codex", Format::CodexRollout67f0994),
        ("opencode", Format::OpenCodeSessionDto6c24ec9),
        ("antigravity", Format::AntigravityStreamJson1525),
    ] {
        for observation in &aq_harness_catalog::catalog()
            .harness(name)
            .unwrap()
            .observations
        {
            let id = uuid::Uuid::from_u128(1);
            let source = Source {
                binding: Binding {
                    project_id: id,
                    task_id: id,
                    lineage_id: id,
                    attempt_id: id,
                    attempt_generation: 1,
                    session: SessionIdentity::Central {
                        authority_id: id,
                        session_id: id,
                        generation: 1,
                    },
                },
                source_id: id,
                generation: 1,
                native_session_key: Text::new("catalog-test").unwrap(),
                format: format.clone(),
                provider: Text::new(&observation.provider).unwrap(),
                account_reference: Text::new("catalog-test").unwrap(),
                registered_session_key: None,
            };
            assert_eq!(
                serde_json::to_value(&format).unwrap(),
                observation.source,
                "{name} source"
            );
            assert_eq!(
                serde_json::to_value(source.parser()).unwrap(),
                serde_json::to_value(&observation.parser).unwrap(),
                "{name} parser"
            );
        }
    }
}

#[test]
fn ms1_definitions_retains_the_compiled_recipe_bytes() {
    let output = std::process::Command::new(env!("CARGO_BIN_EXE_aq-worker"))
        .arg("ms1-definitions")
        .output()
        .unwrap();
    assert!(output.status.success());
    assert!(output.stderr.is_empty());
    let actual: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    use aq_worker::native::adapter::{claude, opencode};
    let mut expected = serde_json::json!({
        "contract": aq_agent_result_local::artifact(),
        "startup": aq_agent_result_local::startup_artifact(),
    });
    for (key, recipe, body) in [
        (
            "recipe",
            claude::docker_local_recipe_artifact(),
            claude::docker_local_recipe_body(),
        ),
        (
            "codex_recipe",
            aq_codex_mapper::docker_local::recipe_artifact(),
            aq_codex_mapper::docker_local::recipe_body(),
        ),
        (
            "opencode_recipe",
            opencode::docker_local_recipe_artifact(),
            opencode::docker_local_recipe_body(),
        ),
        (
            "antigravity_recipe",
            aq_antigravity_mapper::docker_local::recipe_artifact(),
            aq_antigravity_mapper::docker_local::recipe_body(),
        ),
    ] {
        expected[key] = serde_json::json!({"id": recipe.id, "version": recipe.version, "digest": recipe.digest, "body": body});
    }
    #[cfg(feature = "provider_records")]
    {
        use aq_antigravity_mapper::docker_local;
        let native = docker_local::native_recipe_artifact();
        expected["antigravity_native_recipe"] = serde_json::json!({
            "id":native.id, "version":native.version, "digest":native.digest,
            "body":docker_local::native_recipe_body()
        });
    }
    assert_eq!(actual, expected);
    assert_eq!(output.stdout, format!("{expected}\n").as_bytes());
}

#[test]
fn version_bearing_profile_ids_have_no_compatibility_aliases() {
    for (harness, version) in [
        ("codex", "0.166"),
        ("claude", "2.1.318"),
        ("opencode", "1.18.35"),
        ("antigravity", "1.5.25"),
    ] {
        let old = format!("{harness}-{version}-docker-local-result-local-v1");
        assert!(serde_json::from_value::<ResultAdapterKind>(serde_json::json!(old)).is_err());
    }
}

#[test]
fn antigravity_native_terminal_requires_an_exact_opt_in_and_preserves_headless_recipes() {
    use aq_antigravity_mapper::docker_local;
    let ag = aq_harness_catalog::catalog()
        .harness("antigravity")
        .unwrap();
    let native = ag.native_terminal_recipe.as_ref().unwrap();
    let artifact = |r: &aq_harness_catalog::ArtifactRef| -> ArtifactRef {
        serde_json::from_value(serde_json::to_value(r).unwrap()).unwrap()
    };
    let mut selected = definition();
    selected.profile = ResultAdapterKind::Antigravity1525DockerLocalV1;
    let load = |adapter: &ResultAdapterDefinition| {
        ResultAdapterDefinition::decode(&adapter.encode().unwrap())
    };
    for (recipe, accepted) in [
        (&ag.recipe, true),
        (&ag.bundle_recipe, cfg!(feature = "provider_records")),
        (native, cfg!(feature = "provider_records")),
    ] {
        selected.recipe = artifact(recipe);
        assert_eq!(load(&selected).is_ok(), accepted, "{}", recipe.version);
    }
    for other in [&ag.recipe, &ag.bundle_recipe] {
        selected.recipe = ArtifactRef {
            digest: artifact(other).digest,
            ..artifact(native)
        };
        assert!(load(&selected).is_err());
        selected.recipe = ArtifactRef {
            version: artifact(other).version,
            ..artifact(native)
        };
        assert!(load(&selected).is_err());
    }
    selected.recipe = artifact(native);
    selected.profile = ResultAdapterKind::Claude2318DockerLocalV1;
    assert!(load(&selected).is_err());
    let body = |s: String| serde_json::from_str::<serde_json::Value>(&s).unwrap();
    assert_eq!(
        body(docker_local::recipe_body())["terminal"],
        "headless_stream_json_v1"
    );
    #[cfg(feature = "provider_records")]
    {
        assert_eq!(artifact(native), docker_local::native_recipe_artifact());
        let launch = body(docker_local::native_recipe_body());
        assert_eq!(launch["terminal"], "native_prompt_interactive_tmux_v1");
        assert_eq!(launch["harness_bundle"], aq_harness_catalog::BUNDLE_LAUNCH);
    }
}
