//! The closed result adapter profiles.
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ResultAdapterKind {
    #[serde(rename = "codex-trusted-node-named-readonly-result-local-v1")]
    Codex0166TrustedNodeNamedReadonlyLocalV1,
    #[serde(rename = "codex-chatgpt-interactive-result-local-v1")]
    Codex0166ChatgptInteractiveLocalV1,
    /// MS1: Claude Code in a docker-local sandbox driven from the node.
    #[serde(rename = "claude-docker-local-result-local-v1")]
    Claude2318DockerLocalV1,
    /// Codex CLI in the same docker-local sandbox, driven from the node.
    #[serde(rename = "codex-docker-local-result-local-v1")]
    Codex0166DockerLocalV1,
    #[serde(rename = "antigravity-docker-local-result-local-v1")]
    Antigravity1525DockerLocalV1,
    #[serde(rename = "opencode-docker-local-result-local-v1")]
    OpenCode11835DockerLocalV1,
}
