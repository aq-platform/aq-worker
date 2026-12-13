//! Antigravity CLI invocation metadata for the container-confined Gemini API proxy route.
pub mod docker_local;
pub mod gemini_proxy;
pub mod home;
pub mod login_egress;
pub use aq_agent_channel::login::antigravity as login;

use anyhow::{Context, Result, ensure};
use aq_session_protocol::{
    CONTAINER_CONFINEMENT_CAPABILITY, HarnessSettings, ModelSettings, NATIVE_CONFINEMENT_CAPABILITY,
};
use std::{
    collections::BTreeMap,
    path::{Component, Path, PathBuf},
};

pub const ANTIGRAVITY_CLI_VERSION: &str = aq_harness_catalog::ANTIGRAVITY_CLI_VERSION;
pub const EXECUTABLE: &str = "/opt/aq/harnesses/antigravity/agy";
pub const SETTINGS_FILE: &str = "settings.json";
pub const SETTINGS_JSON: &[u8] = br#"{"modelProvider":"gemini","permissions":{"allow":["command(*)"],"deny":["write_file(/tmp)","read_url(*)","execute_url(*)","mcp(*)"]}}"#;

/// Caller-supplied credentials, overrides and telemetry exporters refused by
/// the recipe. An entry ending in `*` matches every name with that prefix.
pub const FORBIDDEN_ENVIRONMENT: &[&str] = &[
    "GEMINI_API_KEY",
    "GOOGLE_GEMINI_BASE_URL",
    "GOOGLE_API_KEY",
    "GOOGLE_VERTEX_BASE_URL",
    "GOOGLE_GENAI_USE_VERTEXAI",
    "GOOGLE_GENAI_USE_ENTERPRISE",
    "GOOGLE_CLOUD_PROJECT",
    "GOOGLE_CLOUD_LOCATION",
    "GOOGLE_CLOUD_QUOTA_PROJECT",
    "GOOGLE_APPLICATION_CREDENTIALS",
    "AGY_ADC_AUTH",
    "AGY_ACCOUNT",
    "AGY_CLI_FORCE_FILE_TOKEN_STORAGE",
    "CLOUD_CODE_URL",
    "ANTHROPIC_API_KEY",
    "OPENAI_API_KEY",
    "ANTIGRAVITY_APP_DATA_DIR",
    "ANTIGRAVITY_GEMINI_DIR",
    "ANTIGRAVITY_CONFIG_REL_DIR",
    "ANTIGRAVITY_EXECUTABLE_DATA_DIR",
    "ANTIGRAVITY_SIDECAR_APP_DATA_DIR",
    "ANTIGRAVITY_PLUGIN_SHIM_DIR",
    "JETSKI_APP_DATA_DIR",
    "XDG_CONFIG_HOME",
    "ANTIGRAVITY_LS_ADDRESS",
    "ANTIGRAVITY_CSRF_TOKEN",
    "ANTIGRAVITY_PROJECT_ID",
    "ANTIGRAVITY_CONVERSATION_ID",
    "AGY_DEV_UI_URL",
    "AGY_CLI_DISABLE_SAFETY_FILTERING",
    "ANTIGRAVITY_OTEL_*",
    "OTEL_EXPORTER_OTLP_*",
];

/// The attempt-local token shared by Gemini CLI and Antigravity through the
/// worker's Gemini API proxy.
pub const CAPABILITY_PREFIX: &str = "aq-gemini-";

/// The proxy capability ends in exactly 64 lowercase hex digits.
pub fn is_capability(value: &str) -> bool {
    value.strip_prefix(CAPABILITY_PREFIX).is_some_and(|hex| {
        hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    })
}

#[derive(Clone, Copy)]
pub struct AntigravityPaths<'a> {
    pub workspace: &'a Path,
    pub private_home: &'a Path,
    pub settings_dir: &'a Path,
}

impl AntigravityPaths<'_> {
    pub fn settings_file(self) -> PathBuf {
        self.settings_dir.join(SETTINGS_FILE)
    }

    pub fn validate(self) -> Result<()> {
        let Self {
            workspace,
            private_home,
            settings_dir,
        } = self;
        for path in [workspace, private_home, settings_dir] {
            ensure!(
                normalized(path),
                "Antigravity requires absolute normalized paths"
            );
        }
        for (first, second) in [
            (private_home, workspace),
            (settings_dir, private_home),
            (settings_dir, workspace),
        ] {
            ensure!(
                !first.starts_with(second) && !second.starts_with(first),
                "Antigravity home, workspace and settings directory must be disjoint"
            );
        }
        ensure!(
            !private_home.starts_with("/tmp"),
            "Antigravity home must be outside /tmp"
        );
        Ok(())
    }
}

fn normalized(path: &Path) -> bool {
    // Compare the underlying bytes because Path equality ignores repeated separators,
    // interior periods and trailing separators.
    path.is_absolute()
        && path
            .components()
            .all(|c| matches!(c, Component::RootDir | Component::Normal(_)))
        && path.components().collect::<PathBuf>().as_os_str() == path.as_os_str()
        && !path.as_os_str().as_encoded_bytes().contains(&0)
}

#[derive(Clone, Copy)]
pub struct AntigravityRoute<'a> {
    pub origin: &'a str,
    pub capability: &'a str,
    /// Names of environment variables supplied by the caller. The recipe
    /// constructs the subprocess environment from scratch.
    pub caller_environment: &'a [&'a str],
}

pub struct AntigravityRecipe {
    pub executable: PathBuf,
    pub arguments: Vec<String>,
    pub environment: BTreeMap<String, String>,
    pub working_directory: PathBuf,
}

pub fn map(
    harness: &HarnessSettings,
    model: &ModelSettings,
    paths: AntigravityPaths<'_>,
    container: bool,
    route: AntigravityRoute<'_>,
) -> Result<AntigravityRecipe> {
    validate_settings(harness, model, container)?;
    paths.validate()?;
    route.validate()?;
    Ok(AntigravityRecipe {
        executable: EXECUTABLE.into(),
        arguments: arguments(model, paths)?,
        environment: environment(paths.private_home, route.origin, route.capability)?,
        working_directory: paths.workspace.to_owned(),
    })
}

fn base_environment(home: &Path) -> Result<BTreeMap<String, String>> {
    Ok([
        (
            "HOME",
            home.to_str().context("Antigravity home path UTF-8")?,
        ),
        ("PATH", "/usr/local/bin:/usr/bin:/bin"),
        ("AGY_CLI_DISABLE_AUTO_UPDATE", "true"),
    ]
    .into_iter()
    .map(|(name, value)| (name.to_owned(), value.to_owned()))
    .collect())
}

fn environment(home: &Path, origin: &str, capability: &str) -> Result<BTreeMap<String, String>> {
    let mut environment = base_environment(home)?;
    environment.insert("GOOGLE_GEMINI_BASE_URL".into(), origin.into());
    environment.insert("GEMINI_API_KEY".into(), capability.into());
    Ok(environment)
}

fn arguments(model: &ModelSettings, paths: AntigravityPaths<'_>) -> Result<Vec<String>> {
    let settings_file = paths.settings_file();
    let arguments = [
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--mode",
        "accept-edits",
        "--disable-slash-commands",
        "--model",
        model.model.as_str(),
        "--settings",
        settings_file
            .to_str()
            .context("Antigravity settings path UTF-8")?,
    ]
    .map(str::to_owned)
    .into();
    Ok(arguments)
}

fn validate_settings(
    harness: &HarnessSettings,
    model: &ModelSettings,
    container: bool,
) -> Result<()> {
    ensure!(
        harness.harness.as_str() == "antigravity"
            && harness.cli_version.as_str() == ANTIGRAVITY_CLI_VERSION
            && model.provider.as_str() == "google",
        "Antigravity requires the pinned harness version and Google provider"
    );
    ensure!(
        model.reasoning.as_str() == "default",
        "Antigravity requires default reasoning"
    );
    ensure!(
        model.spending_budget.is_none(),
        "Antigravity does not support spending budgets"
    );
    let id = model.model.as_str();
    ensure!(
        !id.is_empty()
            && id
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b)),
        "invalid Antigravity model id"
    );
    let capabilities = &harness.required_capabilities;
    ensure!(
        container
            && capabilities.iter().any(|cap| {
                cap.id.as_str() == CONTAINER_CONFINEMENT_CAPABILITY && cap.version == 1
            })
            && !capabilities
                .iter()
                .any(|cap| cap.id.as_str() == NATIVE_CONFINEMENT_CAPABILITY),
        "Antigravity requires declared container confinement"
    );
    Ok(())
}

impl AntigravityRoute<'_> {
    fn validate(self) -> Result<()> {
        let port = self
            .origin
            .strip_prefix("http://127.0.0.1:")
            .and_then(|port| port.parse::<u16>().ok());
        ensure!(
            port.is_some_and(|port| port != 0 && self.origin == format!("http://127.0.0.1:{port}")),
            "Antigravity requires a numeric loopback Gemini proxy origin"
        );
        ensure!(
            is_capability(self.capability),
            "Antigravity accepts only the Gemini proxy's local capability"
        );
        docker_local::validate_environment(self.caller_environment.iter().copied())?;
        Ok(())
    }
}

#[cfg(test)]
mod tests;
