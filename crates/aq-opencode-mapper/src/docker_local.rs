//! OpenCode installation settings and recipe for the docker-local worker.
use crate::{
    FORBIDDEN_ENVIRONMENT, OPENCODE_CLI_VERSION, OpenCodePaths, OpenCodeRecipe, OpenCodeRoute,
};
use anyhow::{Result, ensure};
use aq_session_protocol::{ArtifactRef, Digest, HarnessSettings, ModelSettings};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
/// In-sandbox private home of an OpenCode attempt (`HOME`, every `XDG_*` beneath).
pub const OPENCODE_HOME: &str = "/aq/home/opencode";

/// Headless OpenCode in the same docker-local sandbox template (I3 recipe).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenCodeDockerHost {
    /// OpenCode CLI inside the template image.
    pub executable: PathBuf,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenCodeDockerSettings {
    pub adapter: ArtifactRef,
    pub environment: ArtifactRef,
    /// The adapter's canonical Definition bytes in a private file.
    pub composite_definition: PathBuf,
    pub executable: PathBuf,
}

/// Canonical public Definition emitted by `aq-worker ms1-definitions`.
pub fn recipe_body(profile: &str, runner: &str) -> String {
    let mut value = serde_json::json!({
        "schema_version": 1,
        "profile": profile,
        "cli_version": OPENCODE_CLI_VERSION,
        "confinement": "container",
        "runner_digest": Digest::of(runner.as_bytes()),
        "login_delivery": "opencode_chatgpt_auth_v1",
        "result_claim": "node_driver_stream_json_final_message_v1",
        "terminal": "headless_stream_json_v1",
        "workspace": "copy_in_copy_out_v1",
    });
    value.sort_all_objects();
    value.to_string()
}

fn normalized(path: &Path) -> bool {
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && !path.as_os_str().as_encoded_bytes().contains(&0)
}
/// Render invocation metadata for the private home installer and docker-local launcher.
pub fn map(
    harness: &HarnessSettings,
    model: &ModelSettings,
    paths: OpenCodePaths<'_>,
    container: bool,
    route: OpenCodeRoute,
) -> Result<OpenCodeRecipe> {
    let effort = crate::validate_settings(harness, model, container, route)?;
    let OpenCodePaths {
        executable,
        workspace,
        private_home,
    } = paths;
    for path in [executable, workspace, private_home] {
        ensure!(
            normalized(path),
            "OpenCode recipe requires absolute normalized paths"
        );
    }
    ensure!(
        !private_home.starts_with(workspace) && !workspace.starts_with(private_home),
        "OpenCode private home must be disjoint from the workspace"
    );
    crate::render(model, paths, route, effort)
}
/// The OpenCode recipe of an attempt from its OpenAI login materials: exactly one,
/// a ChatGPT subscription login, in container confinement, the stock endpoint
/// (`OpenCodeRoute::Subscription`) and a private home disjoint from the workspace.
pub fn subscription_recipe(
    logins: &[zeroize::Zeroizing<Vec<u8>>],
    harness: &aq_session_protocol::HarnessSettings,
    model: &aq_session_protocol::ModelSettings,
    container: bool,
    paths: OpenCodePaths<'_>,
) -> Result<OpenCodeRecipe> {
    let [auth] = logins else {
        anyhow::bail!("OpenCode docker-local requires one exact OpenAI ChatGPT login material");
    };
    crate::validate_chatgpt_auth_json(auth)?;
    ensure!(
        container,
        "OpenCode docker-local runs in container confinement only"
    );
    let recipe = map(
        harness,
        model,
        paths,
        container,
        OpenCodeRoute::Subscription,
    )?;
    ensure!(
        !(recipe.environment.keys()).any(|k| FORBIDDEN_ENVIRONMENT.contains(&k.as_str())),
        "OpenCode environment refused"
    );
    Ok(recipe)
}
