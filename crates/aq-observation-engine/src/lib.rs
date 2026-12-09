//! Candidate storage-neutral normalization over bounded indexed reads and
//! tentative deltas. Wire claims never confer authority or invoice truth.
pub use aq_lifecycle_protocol as lifecycle;
mod capabilities;
mod formats;
pub use capabilities::*;
pub use formats::antigravity::{AgyError, AntigravityExit};
pub const ANTIGRAVITY_TRANSCRIPT_FILE: &str = "run.jsonl";
pub mod framing;
mod json;
mod normalize;
pub mod rows;
pub use normalize::*;
