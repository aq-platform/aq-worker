//! Worker adapter for the OpenCode invocation mapper.
use crate::native::runner::sandbox::confinement::ConfinementMode;
use anyhow::{Result, ensure};
use aq_admission::OPENCODE_DOCKER_LOCAL_PROFILE as PROFILE;
use aq_opencode_mapper::docker_local;
pub use aq_opencode_mapper::{
    AUTH_FILE, CONFIG_FILE, FORBIDDEN_ENVIRONMENT, MAX_AUTH_BYTES, OPENCODE_CLI_VERSION,
    OpenCodePaths, OpenCodeRecipe, OpenCodeRoute, validate_chatgpt_auth_json,
};
use aq_session_protocol::{
    ArtifactRef, Digest, HarnessSettings, LaunchManifest, ModelSettings, Text,
};

/// Canonical public Definition emitted by `aq-worker ms1-definitions`.
pub fn docker_local_recipe_body() -> String {
    docker_local::recipe_body(PROFILE.profile, crate::sandbox_driver::OPENCODE_RUNNER)
}

pub fn docker_local_recipe_artifact() -> ArtifactRef {
    ArtifactRef {
        id: Text::new(PROFILE.recipe_id).expect("static id"),
        version: Text::new(docker_local::RECIPE_VERSION).expect("static version"),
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
        docker_local::manifest_route(&manifest.model, manifest.credentials.len())?,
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
    docker_local::map(
        harness,
        model,
        paths,
        mode == ConfinementMode::Container,
        route,
    )
}
