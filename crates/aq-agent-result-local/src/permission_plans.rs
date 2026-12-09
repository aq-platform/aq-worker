//! The closed result adapter profiles.
use serde::{Deserialize, Serialize};
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ResultAdapterKind {
    #[serde(rename = "codex-0.166-trusted-node-named-readonly-result-local-v1")]
    Codex0166TrustedNodeNamedReadonlyLocalV1,
    #[serde(rename = "codex-0.166-chatgpt-interactive-result-local-v1")]
    Codex0166ChatgptInteractiveLocalV1,
    /// MS1: Claude Code in a docker-local sandbox driven from the node.
    #[serde(rename = "claude-2.1.318-docker-local-result-local-v1")]
    Claude2318DockerLocalV1,
    /// Codex CLI 0.166 in the same docker-local sandbox, driven from the node.
    #[serde(rename = "codex-0.166-docker-local-result-local-v1")]
    Codex0166DockerLocalV1,
    #[serde(rename = "antigravity-1.5.25-docker-local-result-local-v1")]
    Antigravity1525DockerLocalV1,
    #[serde(rename = "opencode-1.18.35-docker-local-result-local-v1")]
    OpenCode11835DockerLocalV1,
}
