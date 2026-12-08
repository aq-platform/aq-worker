//! Worker adapter for the container-confined Antigravity invocation mapper.
use crate::native::runner::sandbox::confinement::ConfinementMode;
use anyhow::Result;
pub use aq_antigravity_mapper::{
    ANTIGRAVITY_CLI_VERSION, AntigravityPaths, AntigravityRecipe, AntigravityRoute,
    FORBIDDEN_ENVIRONMENT, SETTINGS_FILE, SETTINGS_JSON,
};
use aq_session_protocol::{HarnessSettings, ModelSettings};

pub fn map(
    harness: &HarnessSettings,
    model: &ModelSettings,
    paths: AntigravityPaths<'_>,
    mode: ConfinementMode,
    route: AntigravityRoute<'_>,
) -> Result<AntigravityRecipe> {
    aq_antigravity_mapper::map(
        harness,
        model,
        paths,
        mode == ConfinementMode::Container,
        route,
    )
}
