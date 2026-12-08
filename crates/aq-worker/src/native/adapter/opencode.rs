//! Pure OpenCode recipe for unattended sandbox runs (I3; 0005 §8.3).
//!
//! The recipe is metadata only: argv, environment, working directory and the
//! `opencode.json` bytes the private home must hold. It grants no execution and
//! carries no credential.
//!
//! - Headless: `opencode run --format json --pure`, prompt on stdin (read when
//!   stdin is not a TTY), events as JSON lines on stdout.
//! - Config: only `OPENCODE_CONFIG` in the private home; project config, Claude
//!   Code compatibility files, external skills, external plugins (`--pure`),
//!   autoupdate, sharing and the models.dev fetch are all disabled. OpenCode's
//!   built-in plugins are also disabled on the proxy route; the subscription
//!   route keeps them because its ChatGPT login is one. OpenCode's background
//!   `npm install` of its plugin SDK runs with `npm_config_offline`, so it
//!   fails locally (a logged warning) instead of reaching the npm registry. `HOME` and every `XDG_*` directory
//!   sit inside the private home, so the credential file
//!   (`$XDG_DATA_HOME/opencode/auth.json`) and session store stay private.
//! - Provider: one per route, and the only one enabled.
//!   [`OpenCodeRoute::ResponsesProxy`] points the `openai` provider's `baseURL`
//!   at the runner's loopback Responses proxy and the credential file holds
//!   only the proxy's attempt-local capability (SBX7).
//!   [`OpenCodeRoute::Subscription`] keeps the stock ChatGPT endpoint and the
//!   credential file is the leased ChatGPT login (C6b).
//!   [`OpenCodeRoute::Ollama`] is a local Ollama server's OpenAI-compatible
//!   chat endpoint (`ollama` provider, OpenCode's bundled
//!   `@ai-sdk/openai-compatible`), with no credential file at all.
//! - Requests: the output cap (`OPENCODE_EXPERIMENTAL_OUTPUT_TOKEN_MAX`) and,
//!   on the `openai` routes, the model's `reasoningEffort` come from
//!   [`ModelSettings`] (Ollama keeps the model's own thinking default; so do
//!   the `openai` routes for reasoning `default`, which sets no effort), and
//!   title generation (a second, temperature-bearing request) and automatic
//!   compaction are off, so every request is the selected turn the B6b
//!   policy admits.
//! - Permissions: every tool is allowed without prompting, except leaving the
//!   workspace (`external_directory`), asking the operator (`question`) and
//!   the web tools, whose egress would bypass the proxy.
//! - Confinement: OpenCode has no OS sandbox of its own, so only `container`
//!   mode is qualified; `native` is refused.
use super::recipe;
use crate::native::runner::sandbox::confinement::ConfinementMode;
use anyhow::{Result, ensure};
pub use aq_opencode_mapper::{
    AUTH_FILE, CONFIG_FILE, FORBIDDEN_ENVIRONMENT, MAX_AUTH_BYTES, OPENCODE_CLI_VERSION,
    OpenCodePaths, OpenCodeRecipe, OpenCodeRoute, validate_chatgpt_auth_json,
};
use aq_session_protocol::{
    CONTAINER_CONFINEMENT_CAPABILITY, HarnessSettings, ModelSettings, NATIVE_CONFINEMENT_CAPABILITY,
};

/// `model.reasoning` for OpenCode: `default` sets no `reasoningEffort` (the
/// model's own setting), the others are that option's value. Closed set: an
/// unknown value is refused, never passed on. These are the values the
/// loopback Responses proxy of the API-key route also admits.
fn reasoning_effort(model: &ModelSettings) -> Result<Option<&str>> {
    match model.reasoning.as_str() {
        "default" => Ok(None),
        value @ ("low" | "medium" | "high") => Ok(Some(value)),
        value => anyhow::bail!(
            "OpenCode recipe unsupported reasoning {value:?}: expected default, low, medium or high"
        ),
    }
}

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
    ensure!(
        model.max_output_tokens > 0,
        "OpenCode recipe requires an output cap"
    );
    ensure!(
        harness.harness.as_str() == "opencode"
            && harness.cli_version.as_str() == OPENCODE_CLI_VERSION
            && model.provider.as_str() == route.provider()
            && model.spending_budget.is_none(),
        "OpenCode recipe unsupported settings"
    );
    let effort = reasoning_effort(model)?;
    validate_route(harness, mode, route)?;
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

fn validate_route(
    harness: &HarnessSettings,
    mode: ConfinementMode,
    route: OpenCodeRoute,
) -> Result<()> {
    let declares = |id| recipe::declares(harness, id);
    ensure!(
        mode == ConfinementMode::Container
            && declares(CONTAINER_CONFINEMENT_CAPABILITY)
            && !declares(NATIVE_CONFINEMENT_CAPABILITY),
        "OpenCode is qualified only for declared container confinement"
    );
    match route {
        OpenCodeRoute::ResponsesProxy { port } => {
            ensure!(port > 0, "OpenCode proxy route requires a nonzero port")
        }
        OpenCodeRoute::Ollama { host, port } => ensure!(
            port > 0 && (host.is_loopback() || host.is_link_local()),
            "OpenCode Ollama route requires a loopback or link-local origin"
        ),
        OpenCodeRoute::Subscription => {}
    }
    Ok(())
}
