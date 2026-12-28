//! Provider-specific bare interactive startup inside the existing sandbox boundary.
use super::{TreeEntry, file};
use anyhow::{Context, Result, ensure};
pub(super) use aq_manual_session::provider::validate_material;
use aq_manual_session::provider::{CLAUDE, CODEX, codex_config, validated_model};
use aq_node_service::config::ServiceConfig;
use aq_worker::native::runner::ClaudeDockerSettings;
use serde_json::Value;
use std::path::PathBuf;
pub(super) struct Plan {
    pub entries: Vec<TreeEntry>,
    /// The node's Claude token file. None for Codex: its login is leased from the
    /// server's login store for this session.
    pub secret: Option<PathBuf>,
}
pub(super) fn available(config: &ServiceConfig) -> Vec<&'static str> {
    let mut out = Vec::new();
    if config.manual.as_ref().is_some_and(|m| {
        aq_manual_session::provider::read_claude_token(&m.claude_token_file, 65536).is_ok()
    }) {
        out.push("anthropic");
    }
    // Codex needs no file here: a session leases its login from the server, which
    // refuses with its reason when it has none to give.
    if config.manual.as_ref().is_some_and(|m| m.codex.is_some()) {
        out.push("openai");
    }
    out
}
/// Spec 0022 §3: the node's installed bundle of the session's CLI, at the compiled catalog's
/// version, held for the session. `None` runs the image's CLI.
#[cfg(feature = "provider_records")]
pub(super) fn bundle(
    docker: &aq_worker::backend::docker_local::DockerLocalConfig,
    spec: &Value,
    session: uuid::Uuid,
) -> Option<aq_node_service::harness_bundles::BundleMount> {
    let name = match spec["provider"].as_str()? {
        "anthropic" => "claude",
        "openai" => "codex",
        _ => return None,
    };
    let version = &aq_harness_catalog::catalog().harness(name)?.cli_version;
    docker.harness_bundles.launch(session, name, version)
}
/// `executable` replaces the configured CLI (a bundle's).
pub(super) fn plan(
    config: &ServiceConfig,
    settings: &ClaudeDockerSettings,
    spec: &Value,
    executable: Option<PathBuf>,
) -> Result<Plan> {
    let model = validated_model(spec)?;
    let effort = spec["reasoning"].as_str().unwrap_or("default");
    let (exe, secret, script) = match spec["provider"].as_str() {
        Some("anthropic") => {
            ensure!(
                ["default", "off", "low", "medium", "high", "xhigh", "max"].contains(&effort),
                "unsupported Claude effort"
            );
            (
                settings.host.claude_executable.clone(),
                Some(
                    config
                        .manual
                        .as_ref()
                        .map(|m| m.claude_token_file.clone())
                        .context("Claude subscription file")?,
                ),
                CLAUDE,
            )
        }
        Some("openai") => {
            ensure!(
                [
                    "none", "minimal", "low", "medium", "high", "xhigh", "max", "ultra"
                ]
                .contains(&effort),
                "unsupported Codex effort"
            );
            let c = config
                .manual
                .as_ref()
                .and_then(|m| m.codex.as_ref())
                .context("Codex is not installed for manual launch")?;
            (c.executable.clone(), None, CODEX)
        }
        _ => anyhow::bail!("interactive provider is not installed"),
    };
    let exe = executable.unwrap_or(exe);
    let mut entries = vec![
        file("model", model.as_bytes()),
        file("effort", effort.as_bytes()),
        file("executable", exe.to_string_lossy().as_bytes()),
        file("agent.sh", script),
    ];
    if spec["provider"] == "openai" {
        entries.push(file("codex-config", codex_config(spec)?));
        if let Some(bundle) = config
            .manual
            .as_ref()
            .and_then(|m| m.codex.as_ref())
            .and_then(|c| c.runtime_bundle.as_ref())
        {
            entries.extend(aq_sandbox_archive::codex_runtime::bundle(bundle)?);
        }
    }
    Ok(Plan { entries, secret })
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn codex_config_retains_model_effort_without_host_configuration_or_prompt() {
        let spec = serde_json::json!({"model":"gpt-test","reasoning":"high","options":{"service_tier":"fast","model_provider":"hostile"}});
        let config = codex_config(&spec).unwrap();
        let value: toml::Value = toml::from_str(&config).unwrap();
        assert_eq!(value["model"].as_str(), Some("gpt-test"));
        assert_eq!(value["model_reasoning_effort"].as_str(), Some("high"));
        assert_eq!(value["service_tier"].as_str(), Some("fast"));
        assert_eq!(value["forced_login_method"].as_str(), Some("chatgpt"));
        assert!(value.get("model_provider").is_none());
        for script in [CODEX, CLAUDE] {
            assert!(
                std::process::Command::new("bash")
                    .args(["-n", "-c", script])
                    .status()
                    .unwrap()
                    .success()
            );
        }
        assert!(CODEX.contains("--no-daemon --no-alt-screen"));
        assert!(!CODEX.contains("exec \"$exe\" exec"));
    }
    /// Manual Claude sessions log in with `[manual] claude_token_file`: Claude is offered
    /// exactly while that file is a readable private file, and never without `[manual]`.
    #[test]
    fn claude_is_available_from_the_manual_claude_token_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let token = dir.path().join("claude-token");
        let base = "schema_version = 1\nprofile = \"local\"\nmachine_key = \"desk\"\nslots = 1\nnative_template = \"/n.json\"\nstate_root = \"/s\"\nruntime_root = \"/run/user/1000/aq/local\"\n[aq_git]\nbinary = \"/g\"\ngit_executable = \"/usr/bin/git\"\n";
        let manual = format!(
            "{base}[manual]\npodman_executable = \"/usr/bin/podman\"\nmax_slots = 1\nclaude_token_file = {:?}\n",
            token.to_str().unwrap()
        );
        let config = ServiceConfig::parse(&manual).unwrap();
        config.validate().unwrap();
        assert!(available(&config).is_empty(), "no token file yet");
        std::fs::write(&token, b"synthetic-subscription-token").unwrap();
        std::fs::set_permissions(&token, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(available(&config), ["anthropic"]);
        // Codex is offered once it is installed: no login file is configured on the
        // node, and the removed `auth_file` key is refused like any unknown key.
        let codex = format!("{manual}[manual.codex]\nexecutable = \"/opt/aq/bin/codex\"\n");
        let config = ServiceConfig::parse(&codex).unwrap();
        config.validate().unwrap();
        assert_eq!(available(&config), ["anthropic", "openai"]);
        let old = format!("{codex}auth_file = \"/home/owner/.codex/auth.json\"\n");
        let refused = ServiceConfig::parse(&old).unwrap_err().to_string();
        assert!(refused.contains("unknown field `auth_file`"), "{refused}");
        let without_manual = ServiceConfig::parse(base).unwrap();
        assert!(available(&without_manual).is_empty());
    }
    #[test]
    fn runtime_bundle_refuses_unpinned_helper_bytes() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("codex-code-mode-host"), b"wrong helper").unwrap();
        assert!(aq_sandbox_archive::codex_runtime::bundle(root.path()).is_err());
    }
    #[test]
    fn rejects_api_key_material_and_unsupported_provider_options() {
        assert!(
            validate_material(
                &serde_json::json!({"provider":"openai"}),
                br#"{"auth_mode":"apikey","OPENAI_API_KEY":"fake"}"#
            )
            .is_err()
        );
        assert!(codex_config(&serde_json::json!({"model":"test","reasoning":"high","options":{"service_tier":"\"\nprovider=evil"}})).is_err());
    }
}
