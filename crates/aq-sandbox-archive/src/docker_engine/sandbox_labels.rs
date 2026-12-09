//! Docker-local request identity and sandbox inventory labels.
use super::encode;
use crate::placement_api::{
    BackendError, BackendKind, CreateRequest, InventoryEntry, Ownership, SandboxIdentity,
    SandboxState, TemplateDigest, UnconfirmedReason,
};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use uuid::Uuid;

pub const LABEL_MANAGED_BY: &str = "aq.managed-by";
pub const MANAGED_BY: &str = "aq-worker";
pub const LABEL_BACKEND: &str = "aq.backend";
pub const BACKEND: &str = "docker-local";
pub const LABEL_NODE: &str = "aq.node";
pub const LABEL_BOOT: &str = "aq.boot";
pub const LABEL_ATTEMPT: &str = "aq.attempt";
pub const LABEL_DIGEST: &str = "aq.template-digest";
pub const LABEL_DEADLINE: &str = "aq.hard-deadline-ms";
pub const LABEL_REQUEST: &str = "aq.request-sha256";
/// SBX20 limit; written only when the reservation carries disk bytes, so
/// labels of pre-SBX20 requests are unchanged.
pub const LABEL_DISK_LIMIT: &str = "aq.disk-limit-bytes";

/// Hex sha256 of the canonical request encoding; binds a name to one request.
pub fn request_hash(request: &CreateRequest) -> String {
    let encoded = serde_json::to_vec(request).expect("CreateRequest serializes");
    Sha256::digest(&encoded)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub fn labels(request: &CreateRequest) -> BTreeMap<String, String> {
    let owner = &request.owner;
    let mut labels = BTreeMap::from([
        (LABEL_MANAGED_BY.into(), MANAGED_BY.into()),
        (LABEL_BACKEND.into(), BACKEND.into()),
        (LABEL_NODE.into(), owner.node_id.hyphenated().to_string()),
        (LABEL_BOOT.into(), owner.boot_id.hyphenated().to_string()),
        (
            LABEL_ATTEMPT.into(),
            owner.attempt_id.hyphenated().to_string(),
        ),
        (LABEL_DIGEST.into(), request.template_digest.as_str().into()),
        (LABEL_DEADLINE.into(), request.hard_deadline_ms.to_string()),
        (LABEL_REQUEST.into(), request_hash(request)),
    ]);
    if let Some(disk) = request.resources.and_then(|resources| resources.disk_bytes) {
        labels.insert(LABEL_DISK_LIMIT.into(), disk.to_string());
    }
    labels
}

/// Label filter selecting every sandbox this worker owns on `node`, any boot.
pub fn node_filter(node: Uuid) -> String {
    let filter = json!({
        "label": [
            format!("{LABEL_MANAGED_BY}={MANAGED_BY}"),
            format!("{LABEL_BACKEND}={BACKEND}"),
            format!("{LABEL_NODE}={}", node.hyphenated()),
        ]
    });
    encode(&filter.to_string())
}

/// Rebuilds an inventory entry from labels written at create. Missing,
/// malformed or foreign-managed labels are uncertainty, never absence.
pub fn entry_from_labels(
    name: &str,
    labels: &Value,
    state: SandboxState,
    running_processes: Option<u64>,
    disk_present: bool,
) -> Result<InventoryEntry, BackendError> {
    let unknown = BackendError::Uncertain(UnconfirmedReason::UnknownState);
    let label = |key: &str| {
        labels
            .get(key)
            .and_then(Value::as_str)
            .ok_or(unknown.clone())
    };
    let uuid = |key: &str| {
        label(key).and_then(|value| Uuid::parse_str(value).map_err(|_| unknown.clone()))
    };
    if label(LABEL_MANAGED_BY)? != MANAGED_BY || label(LABEL_BACKEND)? != BACKEND {
        return Err(unknown);
    }
    let owner = Ownership {
        node_id: uuid(LABEL_NODE)?,
        boot_id: uuid(LABEL_BOOT)?,
        attempt_id: uuid(LABEL_ATTEMPT)?,
    };
    let hash = label(LABEL_REQUEST)?;
    if name != owner.deterministic_name()
        || hash.len() != 64
        || !hash.bytes().all(|b| b.is_ascii_hexdigit())
    {
        return Err(unknown);
    }
    let template_digest =
        TemplateDigest::parse(label(LABEL_DIGEST)?).map_err(|_| unknown.clone())?;
    let hard_deadline_ms = label(LABEL_DEADLINE)?
        .parse()
        .map_err(|_| unknown.clone())?;
    Ok(InventoryEntry {
        sandbox: SandboxIdentity {
            kind: BackendKind::DockerLocal,
            backend_id: name.to_string(),
            owner,
        },
        name: name.to_string(),
        template_digest,
        hard_deadline_ms,
        state,
        running_processes,
        disk_present,
    })
}

/// True when `labels` carries every expected label with the expected value.
pub fn labels_match(labels: &Value, expected: &BTreeMap<String, String>) -> bool {
    expected
        .iter()
        .all(|(key, value)| labels.get(key).and_then(Value::as_str) == Some(value))
}
