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
    cli_version: "1.18.35",
    adapter: "aq.opencode-result-local-adapter",
    profile: "opencode-1.18.35-docker-local-result-local-v1",
    recipe_id: "aq.opencode-docker-local-result-local-recipe",
    recipe_digest: Some("e6f3c5a36377a0402d2ef48b8a535c298b06911953ef4741bc281e0fc8cb1a93"),
};

pub const DOCKER_LOCAL_PROFILES: [DockerLocalProfile; 4] = [
    // MS1: aq-worker `docker_local_recipe_artifact()` (`aq-worker ms1-definitions`).
    DockerLocalProfile {
        harness: "claude",
        cli_version: "2.1.318",
        adapter: "aq.claude-result-local-adapter",
        profile: "claude-2.1.318-docker-local-result-local-v1",
        recipe_id: "aq.claude-docker-local-result-local-recipe",
        recipe_digest: Some("16f60ca10678169804096f15c0c98f0e935f6ba53784d3086fc7bcf55f633524"),
    },
    // aq-worker W1: `aq_codex_mapper::docker_local::recipe_artifact()`
    // (`codex_recipe` in `aq-worker ms1-definitions`).
    DockerLocalProfile {
        harness: "codex",
        cli_version: aq_harness_catalog::CODEX_CLI_VERSION,
        adapter: "aq.codex-docker-result-local-adapter",
        profile: "codex-0.166-docker-local-result-local-v1",
        recipe_id: "aq.codex-docker-local-result-local-recipe",
        recipe_digest: Some("78a73f84885dc2831af173eca344c269e8191025055b89c00c3d352d4d19564c"),
    },
    // aq-worker Antigravity mapper (`antigravity_recipe` in `aq-worker ms1-definitions`).
    DockerLocalProfile {
        harness: "antigravity",
        cli_version: "1.5.25",
        adapter: "aq.antigravity-docker-result-local-adapter",
        profile: "antigravity-1.5.25-docker-local-result-local-v1",
        recipe_id: "aq.antigravity-docker-local-result-local-recipe",
        recipe_digest: Some("0acc4454c29ef147888de8f57b85f435cb2525d3bb7655df39f5ecb9b9710453"),
    },
    OPENCODE_DOCKER_LOCAL_PROFILE,
];
