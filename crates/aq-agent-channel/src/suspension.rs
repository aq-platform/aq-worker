//! Local checkpoint exchange on an attempt's existing socket.
use crate::forward::{Failure, Forwarded};
use reqwest::Method;
use std::sync::Arc;
use uuid::Uuid;

pub const CHECKPOINT_PATH: &str = "/v1/agent/suspension/checkpoint";

/// Both callbacks belong to the same launch. The checkpoint callback receives
/// None for a read and the harness's response bytes for a submission.
pub trait SuspensionEndpoint: Send + Sync {
    fn admit(&self, operation_id: Uuid) -> anyhow::Result<()>;
    fn checkpoint(&self, submission: Option<&[u8]>) -> anyhow::Result<Vec<u8>>;
}

pub(crate) async fn exchange(
    endpoint: Arc<dyn SuspensionEndpoint>,
    method: Method,
    body: Vec<u8>,
) -> Result<Forwarded, Failure> {
    let submission = match method {
        Method::GET if body.is_empty() => None,
        Method::POST => Some(body),
        _ => return Err(Failure::Framing),
    };
    let body = tokio::task::spawn_blocking(move || endpoint.checkpoint(submission.as_deref()))
        .await
        .map_err(|_| Failure::Upstream)?
        .map_err(|_| Failure::Refused("checkpoint unavailable or submission refused"))?;
    let head = format!(
        "HTTP/1.1 200 Channel\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    Ok(Forwarded {
        response: [head.into_bytes(), body].concat(),
        status: 200,
        refused: None,
        version: None,
        foreign_version: false,
        not_applied: false,
    })
}
