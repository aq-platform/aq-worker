//! Immutable selected installation metadata. Data alone is not permission to launch.
use anyhow::{Result, ensure};
use aq_session_protocol::{ArtifactRef, Digest, Validate};
use serde::{Deserialize, Serialize};
/// Native scope construction must authenticate these against the actual retained
/// composite adapter/runtime qualification selected before the execution grant.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ResultInstallationPins {
    pub adapter: ArtifactRef,
    pub contract: ArtifactRef,
    pub client_manifest: ArtifactRef,
    pub client_executable: ArtifactRef,
    pub environment: ArtifactRef,
    pub recipe: ArtifactRef,
    /// The attempt's offered permission plan digest, not an installed pin: any valid plan launches.
    pub permission_digest: Digest,
    pub reserved_client_bytes: u64,
}
impl ResultInstallationPins {
    /// The pins a result adapter Definition selects for `adapter`, its digest.
    pub fn of(
        adapter: &ArtifactRef,
        d: &crate::native::adapter::result_profile::ResultAdapterDefinition,
        permission_digest: Digest,
    ) -> Self {
        Self {
            adapter: adapter.clone(),
            contract: d.contract.clone(),
            client_manifest: d.client_manifest.clone(),
            client_executable: d.client_executable.clone(),
            environment: d.environment.clone(),
            recipe: d.recipe.clone(),
            permission_digest,
            reserved_client_bytes: d.reserved_client_bytes,
        }
    }
    pub fn validate(&self) -> Result<()> {
        self.check(None)
    }
    pub(super) fn check(&self, acknowledged_runtime: Option<&ArtifactRef>) -> Result<()> {
        for value in [
            &self.adapter,
            &self.contract,
            &self.client_manifest,
            &self.client_executable,
            &self.environment,
            &self.recipe,
        ] {
            value.id.validate()?;
            value.version.validate()?;
        }
        ensure!(
            self.contract == aq_agent_result_local::artifact(),
            "result local contract differs from installed definition"
        );
        ensure!(
            self.reserved_client_bytes == 64 * 1024 * 1024,
            "result client reservation differs from the closed installation profile"
        );
        ensure!(
            self.recipe == aq_codex_mapper::result_local_recipe_artifact()
                || self.recipe == aq_codex_mapper::interactive_result_local_recipe_artifact()
                || aq_node_service::template_allowlist::supports_docker_recipe(&self.recipe)
                || acknowledged_runtime.is_some_and(|r| self.historical(r)),
            "result recipe identity"
        );
        Ok(())
    }
    // Immutable public references from the retired adapter Definition. This
    // exception never applies to a launch or a report still awaiting its receipt.
    fn historical(&self, runtime: &ArtifactRef) -> bool {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Installation {
            adapter: ArtifactRef,
            recipe: ArtifactRef,
            runtime: ArtifactRef,
            environment: ArtifactRef,
            client_manifest: ArtifactRef,
            client_executable: ArtifactRef,
        }
        let bytes = include_bytes!("acknowledged-installations.json");
        serde_json::from_slice::<Vec<Installation>>(bytes).is_ok_and(|pins| {
            pins.iter().any(|p| {
                p.recipe == self.recipe
                    && p.adapter == self.adapter
                    && &p.runtime == runtime
                    && p.environment == self.environment
                    && p.client_manifest == self.client_manifest
                    && p.client_executable == self.client_executable
            })
        })
    }
}
