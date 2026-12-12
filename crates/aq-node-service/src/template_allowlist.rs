//! C4 contract: sandbox registration advertises templates resolved from the
//! C3b template allowlist, so each `TemplateAdvertisement.digest` is the exact
//! `InstalledHarness.environment.digest` (64 lowercase hex, no `sha256:`
//! prefix). Explicit harness versions pin the CLIs in the image; missing or
//! empty harness versions inherit the node-advertised desired harness set.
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
use serde::Deserialize;
use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
};

const MAX_ALLOWLIST_BYTES: u64 = 16 * 1024 * 1024;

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

/// Resolve advertisements from allowlist bytes. Pure, for tests and loading.
pub fn advertisements(
    allowlist: &[u8],
    advertise: &[AdvertisedEnvironment],
    opencode: bool,
    antigravity: bool,
) -> Result<Vec<TemplateAdvertisement>> {
    advertisements_for_node(allowlist, advertise, opencode, antigravity, None)
}

/// Resolve harness-free templates from the node's desired set in the server control reply.
/// Before that reply, leave their harnesses empty to advertise node-level inheritance.
/// Explicit template pins retain the image-based validation and opt-in filtering.
pub fn advertisements_for_node(
    allowlist: &[u8],
    advertise: &[AdvertisedEnvironment],
    opencode: bool,
    antigravity: bool,
    desired: Option<&aq_protocol::DesiredHarnessSet>,
) -> Result<Vec<TemplateAdvertisement>> {
    if let Some(desired) = desired {
        desired.validate().map_err(anyhow::Error::msg)?;
    }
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
            let inherited = entry.harness_versions.is_empty();
            let mut harnesses = if inherited {
                desired
                    .into_iter()
                    .flat_map(|set| &set.harnesses)
                    .map(|h| (h.name.clone(), h.version.clone()))
                    .collect()
            } else {
                entry.harness_versions.clone()
            };
            if !inherited {
                harnesses.retain(|harness, _| match harness.as_str() {
                    "opencode" => opencode,
                    "antigravity" => antigravity,
                    _ => true,
                });
            }
            ensure!(
                inherited || !harnesses.is_empty(),
                "allowlisted environment {:?} lists no harness versions",
                selection.environment
            );
            for (harness, version) in &harnesses {
                ensure!(
                    (inherited || harness != "opencode" || version == OPENCODE_CLI_VERSION)
                        && (inherited
                            || harness != "antigravity"
                            || version == ANTIGRAVITY_CLI_VERSION)
                        && !version.is_empty()
                        && version != "latest"
                        && !version.contains(['*', '^', '~', '>', '<', '='])
                        && !version.chars().any(char::is_whitespace),
                    "allowlisted {harness} version {version:?} is not exact or not pinned"
                );
            }
            Ok(TemplateAdvertisement {
                digest: environment_digest(&entry.image_digest)?,
                harnesses: harnesses
                    .into_iter()
                    .map(|(harness, version)| HarnessVersion { harness, version })
                    .collect(),
                estimated_cold_start_ms: selection.estimated_cold_start_ms,
                estimated_cold_start_cost: selection.estimated_cold_start_cost.clone(),
            })
        })
        .collect()
}

pub fn load(
    config: &TemplateAllowlistConfig,
    config_path: &Path,
) -> Result<Vec<TemplateAdvertisement>> {
    load_for_node(config, config_path, None)
}

/// Load template advertisements with the desired harness set from node control.
pub fn load_for_node(
    config: &TemplateAllowlistConfig,
    config_path: &Path,
    desired: Option<&aq_protocol::DesiredHarnessSet>,
) -> Result<Vec<TemplateAdvertisement>> {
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
    advertisements_for_node(
        &bytes,
        &config.advertise,
        config.opencode,
        config.antigravity,
        desired,
    )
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
                                "harness_versions": {"codex": "0.166.0"},
                                "builder_identity": "desktop-1"},
                 "harness_versions": {"codex": "0.166.0"},
                 "materializations": {}},
                {"name": "multi", "version": "1",
                 "image_digest": format!("sha256:{OTHER_DIGEST}"),
                 "harness_versions": {"codex": "0.166.0", "claude": "2.1.3"}},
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
        assert_eq!(versions(&ads[0]), [("codex".into(), "0.166.0".into())]);
        assert_eq!(ads[1].digest.as_str(), OTHER_DIGEST);
        assert_eq!(
            versions(&ads[1]),
            [
                ("claude".into(), "2.1.3".into()),
                ("codex".into(), "0.166.0".into())
            ]
        );
        assert_eq!(ads[1].estimated_cold_start_ms, 1500);
    }

    #[test]
    fn harness_free_templates_inherit_node_desired_versions() {
        let desired = aq_protocol::DesiredHarnessSet {
            harnesses: vec![
                aq_protocol::DesiredHarness {
                    name: "codex".into(),
                    version: "0.167.0".into(),
                    bundle_digest: OTHER_DIGEST.into(),
                },
                aq_protocol::DesiredHarness {
                    name: "opencode".into(),
                    version: "9.0.0".into(),
                    bundle_digest: CODEX_DIGEST.into(),
                },
            ],
            fetch_timeout_ms: 1000,
            max_bundle_bytes: 1024,
        };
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
            let ads =
                advertisements_for_node(&bytes, &selection, false, false, Some(&desired)).unwrap();
            assert_eq!(ads[0].harnesses.len(), 2);
            assert_eq!(ads[0].harnesses[0].harness, "codex");
            assert_eq!(ads[0].harnesses[0].version, "0.167.0");
            assert_eq!(ads[0].harnesses[1].harness, "opencode");
            assert_eq!(ads[0].harnesses[1].version, "9.0.0");
            assert_eq!(ads[0].digest.as_str(), CODEX_DIGEST);
            let empty = aq_protocol::DesiredHarnessSet {
                harnesses: vec![],
                ..desired.clone()
            };
            let ads =
                advertisements_for_node(&bytes, &selection, false, false, Some(&empty)).unwrap();
            assert!(ads[0].harnesses.is_empty());
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("allowlist.json"), &bytes).unwrap();
            let config = TemplateAllowlistConfig {
                path: "allowlist.json".into(),
                advertise: selection.to_vec(),
                opencode: false,
                antigravity: false,
            };
            let ads =
                load_for_node(&config, &dir.path().join("config.json"), Some(&desired)).unwrap();
            assert_eq!(ads[0].harnesses[0].version, "0.167.0");
        }
        let ads = advertisements_for_node(
            &allowlist(),
            &[select("codex-tools")],
            false,
            false,
            Some(&desired),
        )
        .unwrap();
        assert_eq!(ads[0].harnesses[0].version, "0.166.0");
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
                 "harness_versions": {"codex": "0.166.0"}}]});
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
