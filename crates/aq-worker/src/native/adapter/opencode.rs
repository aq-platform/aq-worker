//! Worker adapter for the OpenCode invocation mapper.
use super::recipe;
use crate::native::runner::sandbox::confinement::ConfinementMode;
use anyhow::{Result, ensure};
use aq_admission::OPENCODE_DOCKER_LOCAL_PROFILE;
pub use aq_opencode_mapper::{
    AUTH_FILE, CONFIG_FILE, FORBIDDEN_ENVIRONMENT, MAX_AUTH_BYTES, OPENCODE_CLI_VERSION,
    OpenCodePaths, OpenCodeRecipe, OpenCodeRoute, validate_chatgpt_auth_json,
};
use aq_session_protocol::{
    ArtifactRef, Digest, HarnessSettings, LaunchManifest, ModelSettings, Text,
};

/// Canonical public Definition emitted by `aq-worker ms1-definitions`.
pub fn docker_local_recipe_body() -> String {
    let mut value = serde_json::json!({
        "schema_version": 1,
        "profile": OPENCODE_DOCKER_LOCAL_PROFILE.profile,
        "cli_version": OPENCODE_CLI_VERSION,
        "confinement": "container",
        "runner_digest": Digest::of(crate::sandbox_driver::OPENCODE_RUNNER.as_bytes()),
        "login_delivery": "opencode_chatgpt_auth_v1",
        "result_claim": "node_driver_stream_json_final_message_v1",
        "terminal": "headless_stream_json_v1",
        "workspace": "copy_in_copy_out_v1",
    });
    value.sort_all_objects();
    value.to_string()
}

pub fn docker_local_recipe_artifact() -> ArtifactRef {
    ArtifactRef {
        id: Text::new(OPENCODE_DOCKER_LOCAL_PROFILE.recipe_id).expect("static id"),
        version: Text::new("1").expect("static version"),
        digest: Digest::of(docker_local_recipe_body().as_bytes()),
    }
}

pub fn validate_docker_local_manifest(manifest: &LaunchManifest) -> Result<()> {
    ensure!(
        !manifest.terminal.input_enabled,
        "OpenCode docker-local requires headless terminal policy"
    );
    let mode = ConfinementMode::declared(manifest)?;
    aq_opencode_mapper::validate_settings(
        &manifest.harness,
        &manifest.model,
        mode == ConfinementMode::Container,
        OpenCodeRoute::Subscription,
    )
    .map(drop)
}

/// Render invocation metadata for the private home installer and docker-local launcher.
pub fn map(
    harness: &HarnessSettings,
    model: &ModelSettings,
    paths: OpenCodePaths<'_>,
    mode: ConfinementMode,
    route: OpenCodeRoute,
) -> Result<OpenCodeRecipe> {
    let effort = aq_opencode_mapper::validate_settings(
        harness,
        model,
        mode == ConfinementMode::Container,
        route,
    )?;
    let OpenCodePaths {
        executable,
        workspace,
        private_home,
    } = paths;
    for path in [executable, workspace, private_home] {
        ensure!(
            recipe::normalized(path),
            "OpenCode recipe requires absolute normalized paths"
        );
    }
    ensure!(
        recipe::disjoint(private_home, workspace),
        "OpenCode private home must be disjoint from the workspace"
    );
    aq_opencode_mapper::render(model, paths, route, effort)
}
