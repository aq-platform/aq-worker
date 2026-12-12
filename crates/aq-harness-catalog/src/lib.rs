//! Pinned public metadata shared by the worker and the server.
//! No executor, filesystem access, credentials or worker dependencies.
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::OnceLock};

// Accepted harness versions, generated from the single catalog entry at build time.
include!(concat!(env!("OUT_DIR"), "/codex_version.rs"));

pub const CATALOG_JSON: &str = include_str!("../harness-catalog.json");
/// Spec 0022 §3: how a recipe's runner gets its CLI on a node with harness bundles. The installed
/// bundle is bound read-only at `/opt/aq/harnesses/<name>` and the sandbox checks the executable
/// against the catalog's `binary_sha256` before it reads any credential; a node without the
/// bundle runs the image's CLI.
pub const BUNDLE_LAUNCH: &str = "node_bundle_read_only_mount_sha256_checked_else_image_v1";
/// The version of every recipe that carries [`BUNDLE_LAUNCH`].
pub const BUNDLE_RECIPE_VERSION: &str = "2";
/// Makes an image recipe body (a JSON object) the bundle recipe's body.
pub fn bundle_recipe_body(body: &mut serde_json::Value) {
    body["harness_bundle"] = BUNDLE_LAUNCH.into();
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Catalog {
    pub schema_version: u32,
    pub harnesses: Vec<Harness>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Harness {
    pub name: String,
    pub cli_version: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub release_feed: Option<ReleaseFeed>,
    pub bundle: Bundle,
    pub runtime_dependency: Option<RuntimeDependency>,
    pub adapter_id: String,
    pub result_profile: String,
    pub recipe: ArtifactRef,
    /// The recipe a node runs with `provider_records` (spec 0022 §3): the image recipe with
    /// [`BUNDLE_LAUNCH`], at [`BUNDLE_RECIPE_VERSION`].
    pub bundle_recipe: ArtifactRef,
    pub routes: Vec<Route>,
    pub model_constraints: ModelConstraints,
    pub reasoning_levels: Vec<String>,
    pub required_capabilities: Vec<Capability>,
    pub observations: Vec<Observation>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReleaseFeed {
    pub kind: String,
    pub url: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tag_prefix: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asset: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Bundle {
    pub platform: String,
    pub url: String,
    /// Lowercase hex SHA-256 of the downloaded archive.
    pub archive_sha256: String,
    pub member: String,
    /// Lowercase hex SHA-256 of the extracted executable.
    pub binary_sha256: String,
    /// Exact executable length in bytes, without archive overhead.
    pub installed_size_bytes: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeDependency {
    pub name: String,
    pub version: String,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactRef {
    pub id: String,
    pub version: String,
    pub digest: String,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Capability {
    pub id: String,
    pub version: u32,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub provider: String,
    /// `none` means no credential; the endpoint is supplied per machine.
    pub credential_kind: String,
    pub transport: Transport,
    pub local_endpoint: Option<LocalEndpoint>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocalEndpoint {
    /// Host and port are per-machine configuration, never a shared fixed URL.
    pub url_template: String,
    pub address_scope: String,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    AnthropicSubscription,
    OpenaiSubscription,
    LocalOpenaiCompatible,
    GeminiApiProxy,
    GoogleLoginEgress,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelConstraints {
    /// `None` leaves model selection to the provider; `Some` is a fixed list.
    pub allowed_models: Option<Vec<String>>,
    /// Exact model IDs requiring a minimum stable CLI. Missing entries have no known floor.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub minimum_cli_versions: BTreeMap<String, String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Observation {
    pub provider: String,
    /// Serialized aq-observation Format, scoped by provider and harness.
    pub source: String,
    pub parser: ArtifactRef,
}

pub fn catalog() -> &'static Catalog {
    static CATALOG: OnceLock<Catalog> = OnceLock::new();
    CATALOG.get_or_init(|| serde_json::from_str(CATALOG_JSON).expect("checked-in harness catalog"))
}

impl Catalog {
    pub fn harness(&self, name: &str) -> Option<&Harness> {
        self.harnesses.iter().find(|harness| harness.name == name)
    }
}

impl Harness {
    /// Conservative for malformed or prerelease versions; only numeric stable triples qualify.
    pub fn supports_model(&self, installed_version: &str, model: &str) -> bool {
        if self
            .model_constraints
            .allowed_models
            .as_ref()
            .is_some_and(|models| !models.iter().any(|m| m == model))
        {
            return false;
        }
        self.model_constraints
            .minimum_cli_versions
            .get(model)
            .is_none_or(|minimum| {
                fn stable(value: &str) -> Option<[u64; 3]> {
                    let parts: Vec<_> = value
                        .split('.')
                        .map(str::parse::<u64>)
                        .collect::<Result<_, _>>()
                        .ok()?;
                    parts.try_into().ok()
                }
                stable(installed_version)
                    .zip(stable(minimum))
                    .is_some_and(|(actual, floor)| actual >= floor)
            })
    }
    /// None means provider-selected models; an explicit list is exhaustive.
    pub fn runnable_models(&self, installed_version: &str) -> Option<Vec<String>> {
        self.model_constraints
            .allowed_models
            .as_ref()
            .map(|models| {
                models
                    .iter()
                    .filter(|model| self.supports_model(installed_version, model))
                    .cloned()
                    .collect()
            })
    }
    /// Floors that this installed CLI does not meet, including provider-selected models.
    pub fn unsupported_models(&self, installed_version: &str) -> Vec<String> {
        self.model_constraints
            .minimum_cli_versions
            .keys()
            .filter(|model| !self.supports_model(installed_version, model))
            .cloned()
            .collect()
    }

    pub fn route(&self, provider: &str, credential_kind: &str) -> Option<&Route> {
        self.routes
            .iter()
            .find(|route| route.provider == provider && route.credential_kind == credential_kind)
    }

    pub fn observation(&self, provider: &str) -> Option<&Observation> {
        self.observations
            .iter()
            .find(|observation| observation.provider == provider)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn catalog_is_complete_and_unambiguous() {
        let catalog = catalog();
        assert_eq!(catalog.schema_version, 1);
        assert_eq!(catalog.harnesses.len(), 4);
        let names: BTreeSet<_> = catalog.harnesses.iter().map(|h| h.name.as_str()).collect();
        assert_eq!(
            names,
            BTreeSet::from(["claude", "codex", "opencode", "antigravity"])
        );
        for h in &catalog.harnesses {
            assert!(h.runtime_dependency.is_none());
            assert_eq!(h.bundle.platform, "linux/amd64");
            assert!(h.bundle.url.starts_with("https://"));
            assert!(!h.bundle.member.is_empty());
            assert!(h.bundle.installed_size_bytes > 0);
            assert!(!h.cli_version.is_empty() && !h.adapter_id.is_empty());
            assert!(!h.result_profile.is_empty() && !h.recipe.id.is_empty());
            assert!(!h.recipe.version.is_empty() && !h.reasoning_levels.is_empty());
            assert_eq!(h.bundle_recipe.id, h.recipe.id);
            assert_eq!(h.bundle_recipe.version, BUNDLE_RECIPE_VERSION);
            assert_ne!(h.bundle_recipe.digest, h.recipe.digest);
            for digest in [
                &h.bundle.archive_sha256,
                &h.bundle.binary_sha256,
                &h.recipe.digest,
                &h.bundle_recipe.digest,
            ] {
                assert_digest(digest);
            }
            assert!(
                h.required_capabilities
                    .iter()
                    .any(|c| c.id == "aq.harness.container-confinement" && c.version == 1)
            );
            assert!(!h.routes.is_empty());
            let mut routes = BTreeSet::new();
            for route in &h.routes {
                assert!(routes.insert((&route.provider, &route.credential_kind)));
                assert!(h.observation(&route.provider).is_some());
            }
            let mut providers = BTreeSet::new();
            for observation in &h.observations {
                assert!(providers.insert(&observation.provider));
                assert!(h.routes.iter().any(|r| r.provider == observation.provider));
                assert!(!observation.source.is_empty() && !observation.parser.id.is_empty());
                assert!(!observation.parser.version.is_empty());
                assert_digest(&observation.parser.digest);
            }
        }
        assert!(catalog.harness("gemini").is_none());
        let opencode = catalog.harness("opencode").unwrap();
        assert_eq!(
            opencode.route("ollama", "none").unwrap().transport,
            Transport::LocalOpenaiCompatible
        );
        let endpoint = opencode
            .route("ollama", "none")
            .unwrap()
            .local_endpoint
            .as_ref()
            .unwrap();
        assert_eq!(endpoint.url_template, "http://{host}:{port}/v1");
        assert_eq!(endpoint.address_scope, "loopback_or_link_local");
        assert!(opencode.route("ollama", "api_key").is_none());
        let models = catalog
            .harness("antigravity")
            .unwrap()
            .model_constraints
            .allowed_models
            .as_ref()
            .unwrap();
        assert_eq!(models.len(), 25);
        assert!(models.iter().any(|m| m == "gemini-3.8-flash-medium"));
        assert!(models.iter().all(|m| {
            m.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
        }));
        assert_eq!(models.iter().collect::<BTreeSet<_>>().len(), models.len());
    }

    #[test]
    fn model_minimum_cli_versions_are_numeric_and_enforced() {
        let codex = catalog().harness("codex").unwrap();
        assert!(!codex.supports_model("0.166.0", "gpt-6.3-astra"));
        assert!(codex.supports_model(CODEX_CLI_VERSION, "gpt-6.3-astra"));
        assert!(codex.supports_model("0.178.0", "gpt-6.3-astra"));
        assert!(!codex.supports_model("0.177.3-beta", "gpt-6.3-astra"));
        assert!(codex.runnable_models(CODEX_CLI_VERSION).is_none());
        assert_eq!(codex.unsupported_models("0.166.0"), ["gpt-6.3-astra"]);
        let agy = catalog().harness("antigravity").unwrap();
        assert!(!agy.supports_model(&agy.cli_version, "unknown-model"));
        for h in &catalog().harnesses {
            for id in [&h.result_profile, &h.recipe.id, &h.bundle_recipe.id] {
                assert!(!id.split('-').any(|part| part.contains('.')
                    && part.chars().next().is_some_and(|c| c.is_ascii_digit())));
            }
        }
    }

    fn assert_digest(value: &str) {
        assert_eq!(value.len(), 64);
        assert!(
            value
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
        );
    }
}
