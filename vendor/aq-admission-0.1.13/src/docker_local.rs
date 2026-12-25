//! The docker-local sandbox executors: a harness the node always runs inside a
//! node-owned container, driven without terminal input in the long phase. One
//! table names each exact adapter, result profile and recipe, so manifest
//! admission and the server's result startup cannot disagree.

/// One docker-local executor. Matching is by exact value, never by prefix.
pub struct DockerLocalProfile {
    pub harness: &'static str,
    pub cli_version: &'static str,
    /// The result adapter's artifact id (not the interactive Codex adapter).
    pub adapter: &'static str,
    /// The result-local profile its adapter definition names.
    pub profile: &'static str,
    pub recipe_id: &'static str,
    /// Exact recipe digest. `None` pins the recipe by id and version only.
    pub recipe_digest: Option<&'static str>,
}

pub const OPENCODE_DOCKER_LOCAL_PROFILE: DockerLocalProfile = DockerLocalProfile {
    harness: "opencode",
    cli_version: aq_harness_catalog::OPENCODE_CLI_VERSION,
    adapter: "aq.opencode-result-local-adapter",
    profile: "opencode-docker-local-result-local-v1",
    recipe_id: "aq.opencode-docker-local-result-local-recipe",
    recipe_digest: Some("2a8c0a3ea607043f7620bbd3b84bc285abef8d640a52469387a70e5eeb71d845"),
};

pub const DOCKER_LOCAL_PROFILES: [DockerLocalProfile; 4] = [
    // MS1: aq-worker `docker_local_recipe_artifact()` (`aq-worker ms1-definitions`).
    DockerLocalProfile {
        harness: "claude",
        cli_version: aq_harness_catalog::CLAUDE_CLI_VERSION,
        adapter: "aq.claude-result-local-adapter",
        profile: "claude-docker-local-result-local-v1",
        recipe_id: "aq.claude-docker-local-result-local-recipe",
        recipe_digest: Some("972038fd5b294628a3667d0c67c8aa431e899a03547db9972519f33c6e5b96ae"),
    },
    // aq-worker W1: `aq_codex_mapper::docker_local::recipe_artifact()`
    // (`codex_recipe` in `aq-worker ms1-definitions`).
    DockerLocalProfile {
        harness: "codex",
        cli_version: aq_harness_catalog::CODEX_CLI_VERSION,
        adapter: "aq.codex-docker-result-local-adapter",
        profile: "codex-docker-local-result-local-v1",
        recipe_id: "aq.codex-docker-local-result-local-recipe",
        recipe_digest: Some("05bbccef4776ce81fa09bd79c38f8df0d43c61ce67abe7811923f192cd4ce197"),
    },
    // aq-worker Antigravity mapper (`antigravity_recipe` in `aq-worker ms1-definitions`).
    DockerLocalProfile {
        harness: "antigravity",
        cli_version: aq_harness_catalog::ANTIGRAVITY_CLI_VERSION,
        adapter: "aq.antigravity-docker-result-local-adapter",
        profile: "antigravity-docker-local-result-local-v1",
        recipe_id: "aq.antigravity-docker-local-result-local-recipe",
        recipe_digest: Some("22f29d392bd899e3e20c47410601e967f63851ce6a5e65b2a387cdb8546c3279"),
    },
    OPENCODE_DOCKER_LOCAL_PROFILE,
];
