//! The local OpenCode route also supports Magnitude inference. Keep the model
//! namespace on the wire and remove it only for the OpenAI-compatible API.
use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize};
use std::net::SocketAddrV4;

pub const QUALIFICATION: &str = "opencode-magnitude";
pub const PREFIX: &str = "magnitude/";
const OWNER: &str = "hf:magnitudedev/";

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SocketAddrV4", into = "SocketAddrV4")]
pub struct Endpoint(SocketAddrV4);

impl TryFrom<SocketAddrV4> for Endpoint {
    type Error = anyhow::Error;
    fn try_from(address: SocketAddrV4) -> Result<Self> {
        ensure!(
            address.port() != 0 && address.ip().is_loopback(),
            "Magnitude requires an IPv4 loopback address with a port"
        );
        Ok(Self(address))
    }
}
impl From<Endpoint> for SocketAddrV4 {
    fn from(value: Endpoint) -> Self {
        value.0
    }
}

/// A reserved name must never fall through to Ollama, including older aliases.
pub fn selected(wire: &str) -> Result<Option<&str>> {
    let lower = wire.to_ascii_lowercase();
    let name = lower.trim_start_matches("ollama/");
    if !name.starts_with(PREFIX) && !name.starts_with(OWNER) {
        return Ok(None);
    }
    let raw = wire.strip_prefix(PREFIX).unwrap_or_default();
    ensure!(valid_model(raw), "invalid Magnitude model id");
    Ok(Some(raw))
}

pub fn valid_model(raw: &str) -> bool {
    raw.len() + PREFIX.len() <= 256
        && raw.strip_prefix(OWNER).is_some_and(|suffix| {
            suffix.split('/').all(|part| {
                !matches!(part, "" | "." | "..")
                    && part
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.'))
            })
        })
}

pub(crate) mod relay;
