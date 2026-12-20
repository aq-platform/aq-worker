//! Independent Git workspace source capabilities (`lfs_v1`, `submodule_v1`,
//! `leased_branch_v1`).
//!
//! Each is registered only when [`aq_node_git::features`] proves it from the
//! actual trusted runtime at registration time; a configured claim is never
//! trusted. The shared legacy protocol keeps its closed required-capability
//! allowlist, so these records are validated separately, as the server does
//! (`aq-server` `git_grant::workspaces::extensions::validate_registration`).
//! A worker without a feature still registers for ordinary work.
use anyhow::{Context as _, Result, ensure};
use aq_admission::transport::{Register, TransportDocument};
use aq_node_git::features::{FeatureReport, LEASED_BRANCH_FEATURE};
use aq_node_git::workspaces::{LFS_FEATURE, SUBMODULE_FEATURE};
use aq_session_protocol::{Capability, Text};

pub const SOURCE_FEATURES: [&str; 3] = [LFS_FEATURE, SUBMODULE_FEATURE, LEASED_BRANCH_FEATURE];

fn is_source(c: &Capability) -> bool {
    SOURCE_FEATURES.contains(&c.id.as_str())
}

/// The capabilities the legacy protocol validates.
pub fn core(caps: &[Capability]) -> Vec<Capability> {
    caps.iter().filter(|c| !is_source(c)).cloned().collect()
}

/// Configured capabilities without any source-feature claim, followed by exactly
/// the features `report` proves, each at version 1.
pub fn advertised(configured: &[Capability], report: &FeatureReport) -> Result<Vec<Capability>> {
    let supported = report.supported();
    let mut caps = core(configured);
    for id in SOURCE_FEATURES
        .into_iter()
        .filter(|id| supported.contains(id))
    {
        caps.push(Capability {
            id: Text::new(id).context("source capability id")?,
            version: 1,
        });
    }
    Ok(caps)
}

/// Registration validation that recognizes the source features separately.
pub fn validate_register(request: &Register) -> Result<()> {
    aq_session_protocol::require_capabilities(&[], &request.capabilities)
        .context("invalid capability records")?;
    ensure!(
        request
            .capabilities
            .iter()
            .filter(|c| is_source(c))
            .all(|c| c.version == 1),
        "unsupported workspace source capability version"
    );
    let mut legacy = request.clone();
    legacy.capabilities = core(&request.capabilities);
    TransportDocument::Register(legacy).validate()?;
    Ok(())
}

/// Decode a registration reply the same way: source records are optional extensions.
pub fn decode_register(bytes: &[u8]) -> Result<Register> {
    ensure!(
        bytes.len() <= aq_admission::transport::MAX_FRAME_BYTES,
        "transport frame bound"
    );
    let TransportDocument::Register(registered) =
        serde_json::from_slice(bytes).context("transport JSON shape")?
    else {
        anyhow::bail!("expected native registration document");
    };
    validate_register(&registered)?;
    Ok(registered)
}

/// Log the evidence behind one registration's source capabilities.
pub fn record(report: &FeatureReport) {
    for feature in &report.features {
        if feature.supported {
            tracing::info!(
                feature = %feature.id,
                fingerprint = %report.runtime_fingerprint,
                "workspace source feature proven by the installed runtime"
            );
        } else {
            tracing::warn!(
                feature = %feature.id,
                fingerprint = %report.runtime_fingerprint,
                refusal = feature.refusal.as_deref().unwrap_or_default(),
                "workspace source feature not advertised"
            );
        }
    }
}

#[cfg(test)]
#[path = "git_features_tests.rs"]
mod tests;
