//! Candidate storage-neutral normalization over bounded indexed reads and
//! tentative deltas. Wire claims never confer authority or invoice truth.
pub use aq_lifecycle_protocol as lifecycle;
mod capabilities;
mod formats;
pub use capabilities::*;
pub use formats::antigravity::{AgyError, AntigravityExit};
pub const ANTIGRAVITY_TRANSCRIPT_FILE: &str = "run.jsonl";
/// Login runs keep the full transcript private until the final credential check.
pub const ANTIGRAVITY_LOGIN_OBSERVATIONS: &str = "login-observations.jsonl";
pub use formats::codex::MAX_TOOL_RECORD_BYTES as MAX_CODEX_TOOL_RECORD_BYTES;
pub mod framing;
mod json;
mod normalize;
pub mod rows;
pub use normalize::*;
