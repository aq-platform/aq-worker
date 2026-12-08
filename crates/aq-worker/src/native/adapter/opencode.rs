//! Worker adapter for the OpenCode invocation mapper.
use super::recipe;
use crate::native::runner::sandbox::confinement::ConfinementMode;
use anyhow::{Result, ensure};
pub use aq_opencode_mapper::{
    AUTH_FILE, CONFIG_FILE, FORBIDDEN_ENVIRONMENT, MAX_AUTH_BYTES, OPENCODE_CLI_VERSION,
    OpenCodePaths, OpenCodeRecipe, OpenCodeRoute, validate_chatgpt_auth_json,
};
use aq_session_protocol::{HarnessSettings, ModelSettings};

/// Public only for tests/native_cli/opencode_adapter.rs. It maps metadata and
/// launches nothing; launches reach it only through `OpenCodeAgentHome::install`,
/// which requires an `AuthorizedConfinement`.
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
