//! The v1 custody operation and its outbox, under the slot's recovery lock.
use anyhow::{Context, Result, bail, ensure};
use aq_admission::{ArtifactRef, Digest, LaunchBinding, SessionIdentity};
use aq_node_service::{LinkError, ServerLink, session::check_state_root, write_private};
use aq_session_protocol::Validate as _;
use aq_worker::native::journal::{Attempt, launch::NativeHostHistory};
use serde::{Deserialize, Serialize};
use std::{
    fs::{File, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};
use uuid::Uuid;

const MAX_BYTES: usize = 8192;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Owner {
    reservation_id: Uuid,
    guardian_id: Uuid,
    launch_id: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Retention {
    SourceExport {
        artifact_id: Uuid,
        manifest_digest: Digest,
        checkpoint: String,
    },
    Retained {
        receipt: ArtifactRef,
    },
    QuarantinedSandbox {
        checkpoint: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    schema_version: u32,
    operation_id: Uuid,
    binding: LaunchBinding,
    owner: Owner,
    grant_id: Uuid,
    stopped_receipt: ArtifactRef,
    retention: Retention,
}

pub(super) fn valid_checkpoint(head: &str) -> bool {
    matches!(head.len(), 40 | 64) && head.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

fn encode<T: Serialize>(value: &T) -> Result<Vec<u8>> {
    let mut json = serde_json::to_value(value)?;
    json.sort_all_objects();
    let bytes = serde_json::to_vec(&json)?;
    ensure!(bytes.len() <= MAX_BYTES, "terminal retention document size");
    Ok(bytes)
}

impl Request {
    fn node_id(&self) -> Result<Uuid> {
        self.binding.validate()?;
        let SessionIdentity::Remote { node_id, .. } = self.binding.session else {
            bail!("terminal retention requires the original remote launch binding");
        };
        Ok(node_id)
    }

    fn validate(&self) -> Result<()> {
        self.node_id()?;
        ensure!(
            self.schema_version == 1
                && [
                    self.operation_id,
                    self.grant_id,
                    self.owner.reservation_id,
                    self.owner.guardian_id,
                    self.owner.launch_id,
                ]
                .iter()
                .all(|id| !id.is_nil())
                && self.stopped_receipt.id.as_str()
                    == format!("aq.native-stopped/{}", self.binding.attempt_id)
                && self.stopped_receipt.version.as_str() == "1",
            "invalid terminal retention owner or stopped receipt identity"
        );
        match &self.retention {
            Retention::SourceExport {
                artifact_id,
                checkpoint,
                ..
            } => ensure!(
                !artifact_id.is_nil() && valid_checkpoint(checkpoint),
                "invalid admitted source export identity"
            ),
            Retention::Retained { .. } => {}
            Retention::QuarantinedSandbox { .. } => {
                bail!("keep the quarantined sandbox; use the admitted source export")
            }
        }
        Ok(())
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Receipt {
    schema_version: u32,
    operation_id: Uuid,
    request_digest: Digest,
    node_id: Uuid,
    attempt_id: Uuid,
    task_id: Uuid,
    disposition: Disposition,
    owner: Owner,
    grant_id: Uuid,
    stopped_receipt: ArtifactRef,
    retention_identity: Retention,
    retention: ArtifactRef,
    recorded_at_ms: u64,
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Disposition {
    TerminalRetentionConfirmed,
}

impl Receipt {
    fn validate_for(&self, request: &Request, task_id: Uuid, bytes: &[u8]) -> Result<()> {
        ensure!(
            self.schema_version == request.schema_version
                && self.operation_id == request.operation_id
                && self.request_digest == Digest::of(bytes)
                && self.node_id == request.node_id()?
                && self.attempt_id == request.binding.attempt_id
                && self.task_id == task_id
                && self.owner == request.owner
                && self.grant_id == request.grant_id
                && self.stopped_receipt == request.stopped_receipt
                && self.retention_identity == request.retention
                && self.recorded_at_ms > 0,
            "terminal retention receipt does not match the stored request and task"
        );
        let same_reference = match &request.retention {
            Retention::SourceExport { artifact_id, .. } => {
                // The server assigns the reference digest. The exact export digest and
                // checkpoint are echoed independently in retention_identity.
                self.retention.id.as_str() == format!("aq.source-export/{artifact_id}")
                    && self.retention.version.as_str() == "1"
            }
            Retention::Retained { receipt } => &self.retention == receipt,
            Retention::QuarantinedSandbox { .. } => false,
        };
        ensure!(
            same_reference,
            "terminal retention receipt names a different artifact"
        );
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Refusal {
    schema_version: u32,
    operation_id: Uuid,
    attempt_id: Uuid,
    code: RefusalCode,
    action: String,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "snake_case")]
enum RefusalCode {
    UnknownAttempt,
    OperationConflict,
    BindingMismatch,
    OwnerMismatch,
    RetentionQuarantined,
    StopNotRecorded,
    StoppedReceiptMismatch,
    RetentionUnknown,
    RetentionIdentityMismatch,
}

impl RefusalCode {
    fn disposition(&self) -> (&'static str, &'static str) {
        match self {
            Self::UnknownAttempt => (
                "unknown_attempt",
                "escalate the original attempt and node identity to the AQ owner",
            ),
            Self::OperationConflict => (
                "operation_conflict",
                "escalate with the stored request so the AQ owner can locate the original operation",
            ),
            Self::BindingMismatch => (
                "binding_mismatch",
                "compare the original journal binding with the AQ owner's record",
            ),
            Self::OwnerMismatch => (
                "owner_mismatch",
                "ask the AQ owner to reconcile the original stopped owner and grant",
            ),
            Self::RetentionQuarantined => (
                "retention_quarantined",
                "keep the quarantined material and ask the AQ owner to verify the admitted export",
            ),
            Self::StopNotRecorded => (
                "stop_not_recorded",
                "reconcile the guardian stop with the AQ owner and retry",
            ),
            Self::StoppedReceiptMismatch => (
                "stopped_receipt_mismatch",
                "ask the AQ owner to reconcile the journal's stopped receipt",
            ),
            Self::RetentionUnknown => (
                "retention_unknown",
                "ask the AQ owner to locate the verified admitted export",
            ),
            Self::RetentionIdentityMismatch => (
                "retention_identity_mismatch",
                "escalate the exact recorded retention identity to the AQ owner",
            ),
        }
    }
}

#[derive(Deserialize)]
#[serde(tag = "outcome", rename_all = "snake_case", deny_unknown_fields)]
enum Reply {
    Confirmed { receipt: Box<Receipt> },
    Refused { refusal: Refusal },
}

pub(super) struct Identity {
    request: Request,
    task_id: Uuid,
}

impl Identity {
    pub(super) fn scope(&self) -> (&LaunchBinding, Uuid) {
        (&self.request.binding, self.task_id)
    }

    /// Journal::open has already checked the stop outbox, original owner and input manifest.
    pub(super) fn from_attempt(a: &Attempt, node: Uuid, head: &str) -> Result<Self> {
        let offered = &a.reservation.offer.offered.offer;
        let h = a
            .native_host
            .as_ref()
            .context("native host history absent")?;
        ensure!(h.stopped.is_some(), "physical stop proof missing");
        let stop = stopped_receipt(h)
        .context("original guardian stop receipt absent; reconcile the guardian stop with the AQ owner, then retry")?;
        let m = a
            .source
            .as_ref()
            .and_then(|s| s.manifest.as_ref())
            .context("admitted export absent from the journal; escalate to the AQ owner")?;
        ensure!(
            m.checkpoint.hex == head
                && a.result.as_ref().is_none_or(|h| {
                    h.source
                        .checkpoint
                        .as_ref()
                        .is_none_or(|c| c.source == m.checkpoint)
                }),
            "stopped output differs from the admitted export; recover the original output transfer or escalate to the AQ owner"
        );
        ensure!(
            stop.binding == offered.binding && stop.grant_id == h.intent.grant_id,
            "stopped authority differs from the original launch; escalate to the AQ owner"
        );
        let request = Request {
            schema_version: 1,
            operation_id: Uuid::new_v4(),
            binding: offered.binding.clone(),
            owner: Owner {
                reservation_id: h.intent.reservation_id,
                guardian_id: h.intent.logical_guardian_id,
                launch_id: h.intent.launch_id,
            },
            grant_id: stop.grant_id,
            stopped_receipt: stop.artifact()?,
            retention: Retention::SourceExport {
                artifact_id: m.artifact_id,
                manifest_digest: serde_json::from_value(serde_json::Value::String(
                    m.manifest_digest.clone(),
                ))?,
                checkpoint: m.checkpoint.hex.clone(),
            },
        };
        let task_id = offered.manifest.bindings.task_id;
        ensure!(
            request.node_id()? == node && !task_id.is_nil(),
            "terminal retention node or task scope"
        );
        Ok(Self { request, task_id })
    }
}

pub(super) fn stopped_receipt(host: &NativeHostHistory) -> Option<&aq_admission::stopped::Receipt> {
    let frozen = host.terminal.as_ref().and_then(|t| t.stopped.as_ref());
    let refresh = host
        .refresh_terminal
        .as_ref()
        .and_then(|t| t.stopped.as_ref());
    match (frozen, refresh) {
        (Some(s), None) => s.receipt.as_ref().map(|r| &r.original),
        (None, Some(s)) => s.receipt.as_ref().map(|r| &r.original),
        _ => None,
    }
}

fn path(root: &Path, attempt: Uuid, kind: &str) -> PathBuf {
    root.join(format!("terminal-retention-{attempt}.{kind}.json"))
}

/// Malformed records fence publication too. Recovery can only continue with the original bytes.
pub(super) fn started(root: &Path, attempt: Uuid) -> Result<bool> {
    for kind in ["request", "receipt"] {
        match path(root, attempt, kind).symlink_metadata() {
            Ok(_) => return Ok(true),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).context("inspect the terminal retention journal"),
        }
    }
    Ok(false)
}

/// The supervisor checks before opening the native journal, which the owner
/// can still be holding while the confirmation is in flight.
pub(in crate::service) fn journaled_attempt(root: &Path) -> Result<Option<Uuid>> {
    for entry in root.read_dir()? {
        let name = entry?.file_name();
        if let Some((id, "request.json" | "receipt.json")) = name
            .to_str()
            .and_then(|s| s.strip_prefix("terminal-retention-"))
            .and_then(|s| s.split_once('.'))
            && let Ok(id) = Uuid::parse_str(id)
        {
            return Ok(Some(id));
        }
    }
    Ok(None)
}

pub(in crate::service) fn read(path: &Path) -> Result<Option<Vec<u8>>> {
    let file = match OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
    {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).context("open the terminal retention journal"),
    };
    let meta = file.metadata()?;
    ensure!(
        meta.is_file() && meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == 0o600,
        "terminal retention journal is not a private regular file"
    );
    let mut bytes = Vec::new();
    file.take((MAX_BYTES + 1) as u64).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= MAX_BYTES, "terminal retention journal size");
    Ok(Some(bytes))
}

pub(super) struct Operation<'a> {
    root: &'a Path,
    held: &'a File,
    request: Request,
    task_id: Uuid,
    bytes: Vec<u8>,
    receipt_path: PathBuf,
}

impl<'a> Operation<'a> {
    pub(super) fn open(root: &'a Path, held: &'a File, identity: Identity) -> Result<Self> {
        check_state_root(root, held)?;
        let Identity {
            mut request,
            task_id,
        } = identity;
        let attempt = request.binding.attempt_id;
        let request_path = path(root, attempt, "request");
        let receipt_path = path(root, attempt, "receipt");
        let bytes = match read(&request_path)? {
            Some(bytes) => {
                let recorded: Request = serde_json::from_slice(&bytes).context(
                    "invalid stored terminal retention request; escalate to the AQ owner",
                )?;
                request.operation_id = recorded.operation_id;
                ensure!(
                    recorded == request && encode(&recorded)? == bytes,
                    "stored terminal retention request differs from the verified attempt; escalate to the AQ owner with the original bytes"
                );
                request.validate()?;
                bytes
            }
            None => {
                ensure!(
                    read(&receipt_path)?.is_none(),
                    "terminal retention receipt has no original request; escalate to the AQ owner"
                );
                request.validate()?;
                let bytes = encode(&request)?;
                write_private(&request_path, &bytes)?;
                bytes
            }
        };
        // write_private syncs the file before rename. Make the name durable before any POST.
        held.sync_all()
            .context("sync terminal retention request directory")?;
        Ok(Self {
            root,
            held,
            request,
            task_id,
            bytes,
            receipt_path,
        })
    }

    async fn exchange(&self, link: &ServerLink) -> Result<Receipt> {
        let bytes = link
            .confirm_terminal_retention(self.bytes.clone())
            .await
            .map_err(|e| {
                let action = match e.downcast_ref::<LinkError>().map(|e| e.status) {
                    Some(404 | 405 | 501) => {
                        "server does not support terminal retention; escalate to the AQ owner"
                    }
                    Some(401 | 403) => "verify this node's enrollment with the AQ owner",
                    Some(400) => "escalate the stored request to the AQ owner",
                    _ => "retry the stored operation when the server is available",
                };
                e.context(action)
            })?;
        let reply: Reply =
            serde_json::from_slice(&bytes).context("invalid terminal retention reply")?;
        match reply {
            Reply::Confirmed { receipt } => {
                receipt.validate_for(&self.request, self.task_id, &self.bytes)?;
                Ok(*receipt)
            }
            Reply::Refused { refusal } => {
                ensure!(
                    refusal.schema_version == self.request.schema_version
                        && refusal.operation_id == self.request.operation_id
                        && refusal.attempt_id == self.request.binding.attempt_id
                        && !refusal.action.trim().is_empty(),
                    "terminal retention refusal does not match the stored operation"
                );
                let (code, action) = refusal.code.disposition();
                bail!("{code}: {action}");
            }
        }
    }

    pub(super) async fn acknowledge(&self, link: &ServerLink) -> Result<Uuid> {
        let receipt = if let Some(bytes) = read(&self.receipt_path)? {
            let receipt: Receipt = serde_json::from_slice(&bytes)
                .context("invalid stored terminal retention receipt")?;
            receipt.validate_for(&self.request, self.task_id, &self.bytes)?;
            receipt
        } else {
            let receipt = self.exchange(link).await?;
            check_state_root(self.root, self.held)?;
            write_private(&self.receipt_path, &encode(&receipt)?)?;
            receipt
        };
        self.held
            .sync_all()
            .context("sync terminal retention receipt directory")?;
        Ok(receipt.operation_id)
    }
}

#[cfg(test)]
mod tests;
