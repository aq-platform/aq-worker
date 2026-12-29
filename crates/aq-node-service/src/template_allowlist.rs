//! C4 contract: sandbox registration advertises templates resolved from the
//! C3b template allowlist, so each `TemplateAdvertisement.digest` is the exact
//! `InstalledHarness.environment.digest` (64 lowercase hex, no `sha256:`
//! prefix). Explicit harness versions pin the CLIs in the image; missing or
//! empty harness versions inherit the node's installed bundle versions.
//!
//! The allowlist is read like aq-server reads it: `{schema_version: 1,
//! entries: [{name, version, image_digest: "sha256:<hex>", harness_versions,
//! ...}]}`; extra provenance fields are ignored. Environment refs resolve as
//! `name@version` exactly, or as a bare `name` that must be unique.
use anyhow::{Context, Result, bail, ensure};
use aq_admission_sandbox::Digest;
use aq_admission_sandbox::sandbox::{HarnessVersion, Money, TemplateAdvertisement};
use aq_antigravity_mapper::ANTIGRAVITY_CLI_VERSION;
use aq_opencode_mapper::OPENCODE_CLI_VERSION;
use aq_protocol::HarnessBundleStatus;
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const MAX_ALLOWLIST_BYTES: u64 = 16 * 1024 * 1024;

/// A provider-records worker can still use installed image-recipe Definitions
/// from the same catalog. Compare the complete reference, including its digest.
pub fn supports_docker_recipe(selected: &aq_admission_sandbox::ArtifactRef) -> bool {
    let matches = |recipe: &aq_harness_catalog::ArtifactRef| {
        selected.id.as_str() == recipe.id
            && selected.version.as_str() == recipe.version
            && selected.digest.as_str() == recipe.digest
    };
    aq_harness_catalog::catalog().harnesses.iter().any(|h| {
        matches(&h.recipe)
            || cfg!(feature = "provider_records")
                && (matches(&h.bundle_recipe)
                    || h.native_terminal_recipe.as_ref().is_some_and(matches))
    })
}

/// Operator selection of allowlisted templates to advertise on this node.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TemplateAllowlistConfig {
    /// C3b allowlist file; relative paths resolve from the config file's directory.
    pub path: PathBuf,
    pub advertise: Vec<AdvertisedEnvironment>,
    /// The node runs OpenCode: only then is an allowlisted (pinned) `opencode` advertised.
    #[serde(default)]
    pub opencode: bool,
    #[serde(default)]
    pub antigravity: bool,
}

impl TemplateAllowlistConfig {
    /// Cross-check operator settings and the selected image before inventory.
    pub fn validate_qualifications(
        &self,
        ad: &TemplateAdvertisement,
        configured: &[(&str, bool)],
        endpoints: Option<aq_opencode_mapper::ollama::Endpoints>,
        base: &[aq_session_protocol::ArtifactRef],
        qualifications: &BTreeMap<String, aq_session_protocol::ArtifactRef>,
    ) -> Result<()> {
        use aq_session_protocol::Validate;
        // OpenCode on Ollama only with a named Ollama endpoint.
        use aq_opencode_mapper::{magnitude, ollama};
        let ollama = self.opencode && endpoints.is_some();
        let magnitude = self.opencode && endpoints.and_then(|e| e.magnitude).is_some();
        let advertised = [
            ("opencode", self.opencode),
            ("antigravity", self.antigravity),
            (ollama::QUALIFICATION, ollama),
            (magnitude::QUALIFICATION, magnitude),
        ];
        for (harness, enabled) in advertised {
            ensure!(
                qualifications.contains_key(harness) == enabled
                    && (!enabled
                        || matches!(harness, ollama::QUALIFICATION | magnitude::QUALIFICATION)
                        || (configured
                            .iter()
                            .any(|(name, enabled)| *name == harness && *enabled)
                            && ad.harnesses.iter().any(|h| h.harness == harness))),
                "allowlisted {harness} requires matching executor settings and qualification"
            );
        }
        ensure!(
            qualifications.len() == advertised.iter().filter(|(_, on)| *on).count(),
            "unknown template harness qualification"
        );
        if ollama {
            ensure!(
                qualifications[aq_opencode_mapper::ollama::QUALIFICATION]
                    == crate::ollama_inventory::qualification(),
                "incorrect OpenCode Ollama route qualification"
            );
        }
        if magnitude {
            ensure!(
                qualifications[magnitude::QUALIFICATION]
                    == crate::ollama_inventory::magnitude_qualification(),
                "incorrect OpenCode Magnitude route qualification"
            );
        }
        let mut seen = std::collections::BTreeSet::new();
        for qualification in base.iter().chain(qualifications.values()) {
            qualification.id.validate()?;
            qualification.version.validate()?;
            ensure!(
                seen.insert((&qualification.id, &qualification.version)),
                "duplicate inventory qualification"
            );
        }
        ensure!(seen.len() <= 16, "too many inventory qualifications");
        Ok(())
    }
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdvertisedEnvironment {
    /// `name@version`, or a bare `name` that is unique in the allowlist.
    pub environment: String,
    pub estimated_cold_start_ms: u64,
    pub estimated_cold_start_cost: Money,
}

#[derive(Deserialize)]
struct AllowlistFile {
    schema_version: u32,
    entries: Vec<AllowlistEntry>,
}

/// Unknown provenance/materialization fields are intentionally ignored.
#[derive(Deserialize)]
struct AllowlistEntry {
    name: String,
    version: String,
    image_digest: String,
    #[serde(default)]
    harness_versions: BTreeMap<String, String>,
}

/// Strict `sha256:<64 lowercase hex>` to the bare protocol digest.
fn environment_digest(image_digest: &str) -> Result<Digest> {
    let hex = image_digest
        .strip_prefix("sha256:")
        .context("allowlist image_digest must be sha256:<hex>")?;
    serde_json::from_value(serde_json::Value::String(hex.to_owned()))
        .context("allowlist image_digest must be 64 lowercase hex")
}

fn resolve<'a>(entries: &'a [AllowlistEntry], reference: &str) -> Result<&'a AllowlistEntry> {
    let matches: Vec<_> = match reference.split_once('@') {
        Some((name, version)) => entries
            .iter()
            .filter(|e| e.name == name && e.version == version)
            .collect(),
        None => entries.iter().filter(|e| e.name == reference).collect(),
    };
    match matches.as_slice() {
        [entry] => Ok(entry),
        [] => bail!("environment {reference:?} is not in the template allowlist"),
        _ => bail!("environment {reference:?} is ambiguous; use name@version"),
    }
}

/// The selected template and the image pins, if the entry supplies them.
#[derive(Debug, PartialEq)]
struct ResolvedTemplate {
    digest: Digest,
    pins: Option<BTreeMap<String, String>>,
    cold_start_ms: u64,
    cold_start_cost: (String, u64),
}

impl ResolvedTemplate {
    fn advertise(&self, installed: &[HarnessVersion]) -> TemplateAdvertisement {
        let harnesses = match &self.pins {
            Some(pins) => pins
                .iter()
                .map(|(harness, version)| HarnessVersion {
                    harness: harness.clone(),
                    version: version.clone(),
                })
                .collect(),
            None => installed.to_vec(),
        };
        TemplateAdvertisement {
            digest: self.digest.clone(),
            harnesses,
            estimated_cold_start_ms: self.cold_start_ms,
            estimated_cold_start_cost: Money {
                currency: self.cold_start_cost.0.clone(),
                micros: self.cold_start_cost.1,
            },
        }
    }
}

#[cfg(feature = "provider_records")]
fn installed_versions(report: &[HarnessBundleStatus]) -> Vec<HarnessVersion> {
    let mut harnesses: Vec<_> = report
        .iter()
        .filter(|bundle| bundle.installed)
        .map(|bundle| HarnessVersion {
            harness: bundle.name.clone(),
            version: bundle.version.clone(),
        })
        .collect();
    harnesses.sort_by(|a, b| (&a.harness, &a.version).cmp(&(&b.harness, &b.version)));
    harnesses
}

#[cfg(not(feature = "provider_records"))]
fn installed_versions(_: &[HarnessBundleStatus]) -> Vec<HarnessVersion> {
    Vec::new()
}

/// Resolve advertisements from allowlist bytes without a node bundle report.
pub fn advertisements(
    allowlist: &[u8],
    advertise: &[AdvertisedEnvironment],
    opencode: bool,
    antigravity: bool,
) -> Result<Vec<TemplateAdvertisement>> {
    advertisements_for_node(allowlist, advertise, opencode, antigravity, &[])
}

/// Inherit exact installed bundle versions when provider records are enabled.
pub fn advertisements_for_node(
    allowlist: &[u8],
    advertise: &[AdvertisedEnvironment],
    opencode: bool,
    antigravity: bool,
    report: &[HarnessBundleStatus],
) -> Result<Vec<TemplateAdvertisement>> {
    let installed = installed_versions(report);
    Ok(
        resolve_templates(allowlist, advertise, opencode, antigravity)?
            .iter()
            .map(|template| template.advertise(&installed))
            .collect(),
    )
}

fn resolve_templates(
    allowlist: &[u8],
    advertise: &[AdvertisedEnvironment],
    opencode: bool,
    antigravity: bool,
) -> Result<Vec<ResolvedTemplate>> {
    let file: AllowlistFile =
        serde_json::from_slice(allowlist).context("invalid template allowlist")?;
    ensure!(
        file.schema_version == 1,
        "unsupported template allowlist schema"
    );
    advertise
        .iter()
        .map(|selection| {
            let entry = resolve(&file.entries, &selection.environment)?;
            let pins = if entry.harness_versions.is_empty() {
                None
            } else {
                let mut pins = entry.harness_versions.clone();
                pins.retain(|harness, _| match harness.as_str() {
                    "opencode" => opencode,
                    "antigravity" => antigravity,
                    _ => true,
                });
                ensure!(
                    !pins.is_empty(),
                    "allowlisted environment {:?} lists no harness versions",
                    selection.environment
                );
                for (harness, version) in &pins {
                    ensure!(
                        !version.is_empty()
                            && version != "latest"
                            && !version.contains(['*', '^', '~', '>', '<', '='])
                            && !version.chars().any(char::is_whitespace),
                        "allowlisted {harness} version {version:?} is not exact or not pinned"
                    );
                    let expected = match harness.as_str() {
                        "opencode" => OPENCODE_CLI_VERSION,
                        "antigravity" => ANTIGRAVITY_CLI_VERSION,
                        _ => continue,
                    };
                    if version != expected {
                        let mut parts = version.split('.');
                        ensure!(parts.clone().count() == 3 && parts.all(|s| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit())),
                            "allowlisted {harness} version is not an exact release");
                        tracing::warn!(%harness, %version, expected, "Advertising template CLI version despite a different worker catalog version");
                    }
                }
                Some(pins)
            };
            Ok(ResolvedTemplate {
                digest: environment_digest(&entry.image_digest)?,
                pins,
                cold_start_ms: selection.estimated_cold_start_ms,
                cold_start_cost: (
                    selection.estimated_cold_start_cost.currency.clone(),
                    selection.estimated_cold_start_cost.micros,
                ),
            })
        })
        .collect()
}

pub fn load(
    config: &TemplateAllowlistConfig,
    config_path: &Path,
) -> Result<Vec<TemplateAdvertisement>> {
    load_for_node(config, config_path, &[])
}

/// Load template advertisements from the node's installed bundle report.
pub fn load_for_node(
    config: &TemplateAllowlistConfig,
    config_path: &Path,
    report: &[HarnessBundleStatus],
) -> Result<Vec<TemplateAdvertisement>> {
    let installed = installed_versions(report);
    Ok(load_templates(config, config_path)?
        .iter()
        .map(|template| template.advertise(&installed))
        .collect())
}

fn load_templates(
    config: &TemplateAllowlistConfig,
    config_path: &Path,
) -> Result<Vec<ResolvedTemplate>> {
    use std::io::Read;
    let path = if config.path.is_absolute() {
        config.path.clone()
    } else {
        config_path
            .parent()
            .unwrap_or(Path::new("."))
            .join(&config.path)
    };
    let mut bytes = Vec::new();
    std::fs::File::open(&path)
        .with_context(|| format!("open template allowlist {}", path.display()))?
        .take(MAX_ALLOWLIST_BYTES + 1)
        .read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_ALLOWLIST_BYTES,
        "template allowlist too large"
    );
    resolve_templates(
        &bytes,
        &config.advertise,
        config.opencode,
        config.antigravity,
    )
}

/// The native config's allowlist, optionally backed by its running node's snapshot.
pub struct Loader<'a> {
    pub config_path: &'a Path,
    #[cfg(feature = "provider_records")]
    node: Option<&'a NodeAdvertisements>,
}

impl<'a> Loader<'a> {
    pub fn new(config_path: &'a Path) -> Self {
        Self {
            config_path,
            #[cfg(feature = "provider_records")]
            node: None,
        }
    }

    #[cfg(feature = "provider_records")]
    pub(crate) fn with_node(mut self, node: &'a NodeAdvertisements) -> Self {
        self.node = Some(node);
        self
    }

    pub fn launch_template<'t>(
        &self,
        config: &TemplateAllowlistConfig,
        launch_digest: &str,
        mut configured_digests: impl Iterator<Item = &'t str>,
    ) -> Result<TemplateAdvertisement> {
        let ads = self.advertisements(config)?;
        let [ad] = <[_; 1]>::try_from(ads)
            .map_err(|_| anyhow::anyhow!("select exactly one docker-local launch template"))?;
        let digest = format!("sha256:{}", ad.digest.as_str());
        ensure!(
            launch_digest == digest && configured_digests.any(|d| d == digest),
            "allowlisted digest differs from the docker-local launch template"
        );
        Ok(ad)
    }

    fn advertisements(
        &self,
        config: &TemplateAllowlistConfig,
    ) -> Result<Vec<TemplateAdvertisement>> {
        #[cfg(feature = "provider_records")]
        if let Some(node) = self.node {
            return Ok(node.advertisements(load_templates(config, self.config_path)?));
        }
        load(config, self.config_path)
    }
}

#[cfg(feature = "provider_records")]
#[derive(Default)]
pub(crate) struct NodeAdvertisements(std::sync::Mutex<AdvertisementState>);

#[cfg(feature = "provider_records")]
#[derive(Default)]
struct AdvertisementState {
    installed: Vec<HarnessVersion>,
    templates: Vec<ResolvedTemplate>,
    advertisements: Vec<TemplateAdvertisement>,
}

#[cfg(feature = "provider_records")]
impl NodeAdvertisements {
    pub(crate) fn refresh(&self, report: impl FnOnce() -> Vec<HarnessBundleStatus>) {
        let mut state = self.0.lock().unwrap();
        // Read the report under this lock so a concurrent refresh cannot publish an older one.
        state.installed = installed_versions(&report());
        state.derive_advertisements();
    }

    fn advertisements(&self, templates: Vec<ResolvedTemplate>) -> Vec<TemplateAdvertisement> {
        let mut state = self.0.lock().unwrap();
        // Native config loads continue to pick up operator edits to the allowlist.
        if state.templates != templates {
            state.templates = templates;
            state.derive_advertisements();
        }
        state.advertisements.clone()
    }
}

#[cfg(feature = "provider_records")]
impl AdvertisementState {
    fn derive_advertisements(&mut self) {
        self.advertisements = self
            .templates
            .iter()
            .map(|template| template.advertise(&self.installed))
            .collect();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CODEX_DIGEST: &str = "1111111111111111111111111111111111111111111111111111111111111111";
    const OTHER_DIGEST: &str = "2222222222222222222222222222222222222222222222222222222222222222";

    fn allowlist() -> Vec<u8> {
        serde_json::to_vec(&serde_json::json!({
            "schema_version": 1,
            "entries": [
                {"name": "codex-tools", "version": "1",
                 "image_digest": format!("sha256:{CODEX_DIGEST}"),
                 "image_reference": format!("registry.example/aq/template@sha256:{CODEX_DIGEST}"),
                 "provenance": {"image_digest": format!("sha256:{CODEX_DIGEST}"),
                                "harness_versions": {"codex": aq_codex_mapper::CODEX_CLI_VERSION},
                                "builder_identity": "desktop-1"},
                 "harness_versions": {"codex": aq_codex_mapper::CODEX_CLI_VERSION},
                 "materializations": {}},
                {"name": "multi", "version": "1",
                 "image_digest": format!("sha256:{OTHER_DIGEST}"),
                 "harness_versions": {"codex": aq_codex_mapper::CODEX_CLI_VERSION, "claude": "2.1.3"}},
                {"name": "multi", "version": "2",
                 "image_digest": format!("sha256:{CODEX_DIGEST}"),
                 "harness_versions": {"codex": "0.167.0"}}
            ]
        }))
        .unwrap()
    }
    fn select(environment: &str) -> AdvertisedEnvironment {
        AdvertisedEnvironment {
            environment: environment.into(),
            estimated_cold_start_ms: 1500,
            estimated_cold_start_cost: Money {
                currency: "USD".into(),
                micros: 20,
            },
        }
    }

    fn refused(allowlist: &[u8], environment: &str) -> bool {
        advertisements(allowlist, &[select(environment)], false, false).is_err()
    }

    #[test]
    fn advertises_bare_hex_digest_and_exact_harness_versions() {
        let selected = [select("codex-tools"), select("multi@1")];
        let ads = advertisements(&allowlist(), &selected, false, false).unwrap();
        assert_eq!(ads[0].digest.as_str(), CODEX_DIGEST);
        assert!(!ads[0].digest.as_str().starts_with("sha256:"));
        let versions = |a: &TemplateAdvertisement| {
            a.harnesses
                .iter()
                .map(|h| (h.harness.clone(), h.version.clone()))
                .collect::<Vec<_>>()
        };
        assert_eq!(
            versions(&ads[0]),
            [("codex".into(), aq_codex_mapper::CODEX_CLI_VERSION.into())]
        );
        assert_eq!(ads[1].digest.as_str(), OTHER_DIGEST);
        assert_eq!(
            versions(&ads[1]),
            [
                ("claude".into(), "2.1.3".into()),
                ("codex".into(), aq_codex_mapper::CODEX_CLI_VERSION.into())
            ]
        );
        assert_eq!(ads[1].estimated_cold_start_ms, 1500);
    }

    #[test]
    fn harness_free_templates_inherit_only_installed_node_versions() {
        let report = [
            ("opencode", "9.0.0", true),
            ("claude", "2.1.3", false),
            ("codex", "0.167.0", true),
        ]
        .map(|(name, version, installed)| HarnessBundleStatus {
            runnable_models: None,
            unsupported_models: None,
            name: name.into(),
            version: version.into(),
            installed,
            waiting: (!installed).then(|| {
                aq_protocol::HarnessBundleWaiting::HarnessBundleCatalogMismatch {
                    cli: name.into(),
                    server_version: version.into(),
                    catalog_version: None,
                }
            }),
            bundle_digest: installed.then(|| OTHER_DIGEST.into()),
        });
        for harness_versions in [None, Some(serde_json::json!({}))] {
            let mut doc = serde_json::json!({"schema_version": 1, "entries": [
                {"name": "t", "version": "1", "image_digest": format!("sha256:{CODEX_DIGEST}")}]});
            if let Some(versions) = harness_versions {
                doc["entries"][0]["harness_versions"] = versions;
            }
            let bytes = serde_json::to_vec(&doc).unwrap();
            let selection = [select("t")];
            let pending = advertisements(&bytes, &selection, false, false).unwrap();
            assert!(pending[0].harnesses.is_empty());

            let ads = advertisements_for_node(&bytes, &selection, false, false, &report).unwrap();
            #[cfg(feature = "provider_records")]
            assert_eq!(
                ads[0]
                    .harnesses
                    .iter()
                    .map(|h| (h.harness.as_str(), h.version.as_str()))
                    .collect::<Vec<_>>(),
                [("codex", "0.167.0"), ("opencode", "9.0.0")]
            );
            #[cfg(not(feature = "provider_records"))]
            assert!(ads[0].harnesses.is_empty());
            assert_eq!(ads[0].digest.as_str(), CODEX_DIGEST);
        }
        let ads = advertisements_for_node(
            &allowlist(),
            &[select("codex-tools")],
            false,
            false,
            &report,
        )
        .unwrap();
        assert_eq!(
            ads[0].harnesses[0].version,
            aq_codex_mapper::CODEX_CLI_VERSION
        );
    }

    #[test]
    fn explicit_harness_pins_keep_opt_in_filtering() {
        for (harness, pinned, opencode, antigravity) in [
            ("opencode", OPENCODE_CLI_VERSION, true, false),
            ("antigravity", ANTIGRAVITY_CLI_VERSION, false, true),
        ] {
            let mut doc = serde_json::json!({"schema_version": 1, "entries": [
                {"name": "t", "version": "1", "image_digest": format!("sha256:{CODEX_DIGEST}"),
                 "harness_versions": {harness: pinned}}]});
            let bytes = serde_json::to_vec(&doc).unwrap();
            assert!(refused(&bytes, "t"));
            let ads = advertisements(&bytes, &[select("t")], opencode, antigravity).unwrap();
            assert_eq!(ads[0].harnesses[0].version, pinned);
            doc["entries"][0]["harness_versions"][harness] = "9.9.9".into();
            let drift = advertisements(
                &serde_json::to_vec(&doc).unwrap(),
                &[select("t")],
                opencode,
                antigravity,
            )
            .unwrap();
            assert_eq!(drift[0].harnesses[0].version, "9.9.9");
            doc["entries"][0]["harness_versions"][harness] = "unmatched-pin".into();
            assert!(
                advertisements(
                    &serde_json::to_vec(&doc).unwrap(),
                    &[select("t")],
                    opencode,
                    antigravity,
                )
                .is_err()
            );
        }
    }

    #[test]
    fn exact_name_at_version_and_unique_bare_name_only() {
        let ads = advertisements(&allowlist(), &[select("multi@2")], false, false).unwrap();
        assert_eq!(ads[0].harnesses[0].version, "0.167.0");
        for bad in ["multi", "missing", "codex-tools@2", "multi@"] {
            assert!(refused(&allowlist(), bad), "{bad}");
        }
    }

    #[test]
    fn refuses_malformed_digests_and_schema() {
        for digest in [
            CODEX_DIGEST.to_owned(),
            format!("sha256:{}", "A".repeat(64)),
            format!("sha512:{CODEX_DIGEST}"),
            "sha256:abc".to_owned(),
        ] {
            let doc = serde_json::json!({"schema_version": 1, "entries": [
                {"name": "t", "version": "1", "image_digest": digest,
                 "harness_versions": {"codex": aq_codex_mapper::CODEX_CLI_VERSION}}]});
            assert!(refused(&serde_json::to_vec(&doc).unwrap(), "t"), "{digest}");
        }
        let doc = serde_json::json!({"schema_version": 2, "entries": []});
        assert!(advertisements(&serde_json::to_vec(&doc).unwrap(), &[], false, false).is_err());
        for version in ["latest", "^0.166", ">=1", "0.166 .0", ""] {
            let doc = serde_json::json!({"schema_version": 1, "entries": [
                {"name": "t", "version": "1", "image_digest": format!("sha256:{CODEX_DIGEST}"),
                 "harness_versions": {"codex": version}}]});
            assert!(refused(&serde_json::to_vec(&doc).unwrap(), "t"), "{doc}");
        }
    }
}
