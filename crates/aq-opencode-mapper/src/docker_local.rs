//! OpenCode installation settings and recipe for the docker-local worker.
use crate::{
    FORBIDDEN_ENVIRONMENT, OPENCODE_CLI_VERSION, OpenCodePaths, OpenCodeRecipe, OpenCodeRoute,
    magnitude,
    ollama::{Endpoints, OllamaEndpoint, Target},
};
use anyhow::{Context, Result, ensure};
use aq_session_protocol::{ArtifactRef, Digest, HarnessSettings, ModelSettings};
use serde::{Deserialize, Serialize};
use std::path::{Component, Path, PathBuf};
use zeroize::Zeroizing;
/// In-sandbox private home of an OpenCode attempt (`HOME`, every `XDG_*` beneath).
pub const OPENCODE_HOME: &str = "/aq/home/opencode";

/// The sandbox workspace of every docker-local attempt.
pub const WORKSPACE: &str = "/aq/work";

/// Headless OpenCode in the same docker-local sandbox template (I3 recipe).
/// Each model route is enabled separately; an absent one is refused.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenCodeDockerHost {
    /// OpenCode CLI inside the template image.
    pub executable: PathBuf,
    /// Provider `ollama`: the node's Ollama endpoint ([`crate::ollama`]).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ollama: Option<OllamaEndpoint>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub magnitude: Option<magnitude::Endpoint>,
    /// Provider `openai`: a leased ChatGPT subscription login.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub subscription: bool,
}
#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct OpenCodeDockerSettings {
    pub adapter: ArtifactRef,
    pub environment: ArtifactRef,
    /// The adapter's canonical Definition bytes in a private file.
    pub composite_definition: PathBuf,
    pub executable: PathBuf,
    /// The node's Ollama endpoint, `"<ipv4>:<port>"` (loopback or link-local).
    #[serde(default)]
    pub ollama: Option<OllamaEndpoint>,
    /// Optional local Magnitude inference endpoint for magnitude/hf:magnitudedev models.
    #[serde(default)]
    pub magnitude: Option<magnitude::Endpoint>,
    /// The ChatGPT subscription route; off unless set.
    #[serde(default)]
    pub subscription: bool,
}

impl OpenCodeDockerSettings {
    pub fn endpoints(&self) -> Option<Endpoints> {
        Some(Endpoints {
            ollama: self.ollama?,
            magnitude: self.magnitude,
        })
    }
    /// The host profile; at least one route must be enabled.
    pub fn host(&self) -> Result<OpenCodeDockerHost> {
        if let Some(magnitude) = self.magnitude {
            ensure!(
                self.ollama
                    .is_some_and(|addr| std::net::SocketAddrV4::from(addr) != magnitude.into()),
                "Magnitude requires a distinct configured Ollama endpoint"
            );
        }
        ensure!(
            self.ollama.is_some() || self.subscription,
            "OpenCode settings enable no model route (set ollama or subscription)"
        );
        Ok(OpenCodeDockerHost {
            executable: self.executable.clone(),
            ollama: self.ollama,
            magnitude: self.magnitude,
            subscription: self.subscription,
        })
    }
}

impl OpenCodeDockerHost {
    /// The node endpoint for an offer's provider: `Some` for Ollama, `None` for
    /// the subscription route. A route this node did not enable is refused.
    pub fn route(&self, provider: &str) -> Result<Option<OllamaEndpoint>> {
        match provider {
            crate::ollama::PROVIDER => self.ollama.map(Some).context(
                "this node names no Ollama endpoint: OpenCode with provider ollama is not enabled",
            ),
            "openai" if self.subscription => Ok(None),
            "openai" => anyhow::bail!(
                "OpenCode with provider openai (ChatGPT subscription) is not enabled on this node"
            ),
            other => anyhow::bail!("OpenCode provider {other:?} is not supported"),
        }
    }

    /// [`launch_recipe`] on the route of the offer's provider, refused unless this
    /// node enabled it; also answers the node endpoint of an Ollama route.
    pub fn launch(
        &self,
        logins: Vec<Zeroizing<Vec<u8>>>,
        harness: &HarnessSettings,
        model: &ModelSettings,
        container: bool,
    ) -> Result<(OpenCodeRecipe, Zeroizing<Vec<u8>>, Option<Target>)> {
        let local = self.route(model.provider.as_str())?;
        let target = match magnitude::selected(model.model.as_str())? {
            Some(raw) => {
                let endpoint = self.magnitude.context("Magnitude endpoint disabled")?;
                let ollama = local.context("Magnitude requires the local OpenCode route")?;
                ensure!(
                    std::net::SocketAddrV4::from(ollama) != endpoint.into(),
                    "Magnitude endpoint conflict"
                );
                Some(Target::Magnitude {
                    endpoint,
                    model: raw.to_owned(),
                })
            }
            None => local.map(Target::Ollama),
        };
        let exe = &self.executable;
        let (recipe, material) =
            launch_recipe(logins, harness, model, container, exe, target.is_some())?;
        Ok((recipe, material, target))
    }
}

/// The route an offer's provider selects, checked before the node's settings
/// are consulted: provider `ollama` carries no credential requirement.
pub fn manifest_route(model: &ModelSettings, credentials: usize) -> Result<OpenCodeRoute> {
    if model.provider.as_str() != crate::ollama::PROVIDER {
        return Ok(OpenCodeRoute::Subscription);
    }
    ensure!(credentials == 0, "OpenCode on Ollama takes no credential");
    Ok(crate::ollama::SANDBOX_ROUTE)
}

/// The private material the driver hands the runner: the leased ChatGPT login,
/// or exactly [`crate::ollama::MATERIAL`] on the Ollama route.
pub fn validate_material(material: &[u8], ollama: bool) -> Result<()> {
    if ollama {
        ensure!(
            material == crate::ollama::MATERIAL,
            "OpenCode on Ollama carries no login"
        );
        return Ok(());
    }
    crate::validate_chatgpt_auth_json(material).map(drop)
}

/// The recipe version: [`aq_harness_catalog::BUNDLE_RECIPE_VERSION`] with `provider_records`.
#[cfg(not(feature = "provider_records"))]
pub const RECIPE_VERSION: &str = "1";
#[cfg(feature = "provider_records")]
pub const RECIPE_VERSION: &str = aq_harness_catalog::BUNDLE_RECIPE_VERSION;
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
    #[cfg(feature = "provider_records")]
    aq_harness_catalog::bundle_recipe_body(&mut value);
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
/// The OpenCode recipe of a docker-local attempt and the private material for
/// its runner. Subscription route: exactly one ChatGPT subscription login, at the
/// stock endpoint. Ollama route: no login at all, and [`crate::ollama::MATERIAL`].
/// Both run in container confinement with a private home disjoint from the workspace.
pub fn launch_recipe(
    logins: Vec<Zeroizing<Vec<u8>>>,
    harness: &HarnessSettings,
    model: &ModelSettings,
    container: bool,
    executable: &Path,
    ollama: bool,
) -> Result<(OpenCodeRecipe, Zeroizing<Vec<u8>>)> {
    let (route, material) = if ollama {
        ensure!(
            logins.is_empty(),
            "OpenCode on Ollama takes no login material"
        );
        let material = Zeroizing::new(crate::ollama::MATERIAL.to_vec());
        (crate::ollama::SANDBOX_ROUTE, material)
    } else {
        let Ok([auth]) = <[_; 1]>::try_from(logins) else {
            anyhow::bail!("OpenCode docker-local requires one exact OpenAI ChatGPT login material");
        };
        crate::validate_chatgpt_auth_json(&auth)?;
        (OpenCodeRoute::Subscription, auth)
    };
    ensure!(
        container,
        "OpenCode docker-local runs in container confinement only"
    );
    let paths = OpenCodePaths {
        executable,
        workspace: Path::new(WORKSPACE),
        private_home: Path::new(OPENCODE_HOME),
    };
    let recipe = map(harness, model, paths, container, route)?;
    ensure!(
        !(recipe.environment.keys()).any(|k| FORBIDDEN_ENVIRONMENT.contains(&k.as_str())),
        "OpenCode environment refused"
    );
    Ok((recipe, material))
}
