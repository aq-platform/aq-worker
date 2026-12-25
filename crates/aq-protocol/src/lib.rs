//! Wire types shared by the Agent Q server and worker.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub const PROTOCOL_VERSION: u32 = 1;

/// Inclusive (min, max) worker protocol versions the server accepts.
pub const SUPPORTED_WORKER_PROTOCOLS: (u32, u32) = (1, 1);

pub const UNSUPPORTED_PROTOCOL: &str = "unsupported_protocol";
pub const INVALID_CREDENTIAL: &str = "invalid_credential";
pub const CREDENTIAL_REVOKED: &str = "credential_revoked";
pub const ENROLLMENT_INVALID: &str = "enrollment_invalid";
pub const FORBIDDEN: &str = "forbidden";
pub const UNAUTHENTICATED: &str = "unauthenticated";
pub const CSRF_REJECTED: &str = "csrf_rejected";
pub const IDENTITY_UNAVAILABLE: &str = "identity_unavailable";
pub const NOT_FOUND: &str = "not_found";
pub const BAD_REQUEST: &str = "bad_request";
pub const CONFLICT: &str = "conflict";
pub const INTERNAL: &str = "internal";
pub const UPDATE_IN_PROGRESS: &str = "update_in_progress";
pub const MAINTENANCE: &str = "maintenance";
pub const UPDATES_UNAVAILABLE: &str = "updates_unavailable";
pub const INVALID_VERSION: &str = "invalid_version";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VersionInfo {
    pub server_version: String,
    pub source_revision: String,
    pub protocol_min: u32,
    pub protocol_max: u32,
    pub state_format_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ApiError {
    pub error: String,
    pub message: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollRequest {
    pub code: String,
    pub name: String,
    pub worker_version: String,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnrollResponse {
    pub node_id: Uuid,
    pub credential: String,
    pub heartbeat_interval_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatRequest {
    pub worker_version: String,
    pub protocol_version: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeartbeatResponse {
    pub server_version: String,
    pub heartbeat_interval_secs: u64,
}

/// `nonce` is at most 64 characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeRequest {
    pub nonce: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProbeResponse {
    pub nonce: String,
    pub server_time: DateTime<Utc>,
}

/// Body of a 426 response. `error` is always `UNSUPPORTED_PROTOCOL`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompatibilityError {
    pub error: String,
    pub message: String,
    pub supported_min: u32,
    pub supported_max: u32,
}

pub const MAX_MACHINE_SLOTS: u32 = 8;
pub const MACHINE_SCHEMA_VERSION: u32 = 1;
/// `ControlRequest.schema_version` of a worker that runs several agents on one node (spec
/// 0015). The reply to it carries the node's slot count. A server that does not know it
/// answers 400 `bad_request`; the worker then asks with `MACHINE_SCHEMA_VERSION` and runs
/// one slot.
pub const NODE_SLOTS_SCHEMA_VERSION: u32 = 2;
/// A format bound on a node's slot count, not a limit: the limit is the server's Setting.
pub const MAX_NODE_SLOTS: u32 = 1024;
/// `ControlRequest.schema_version` of a worker built with provider records (spec 0022 §3). The
/// reply to it may carry the node's desired harness set (`ControlResponse.harnesses`) and the
/// request may carry the node's bundle report (`ControlRequest.harnesses`). A server that does
/// not know it answers 400 `bad_request`; the worker then asks with `NODE_SLOTS_SCHEMA_VERSION`
/// (and after that `MACHINE_SCHEMA_VERSION`) and runs its harnesses from the image.
pub const NODE_HARNESSES_SCHEMA_VERSION: u32 = 3;
/// A format bound on the desired harness set and the bundle report.
pub const MAX_DESIRED_HARNESSES: usize = 32;

/// The worker-machine/v1 `machine.key` rule: 1-63 characters of [a-z0-9-], not starting with '-'.
pub fn valid_machine_key(key: &str) -> bool {
    (1..=63).contains(&key.len())
        && key
            .bytes()
            .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
        && !key.starts_with('-')
}

/// POST /v1/worker/slots, under the bearer of the machine's slot-1 node.
/// Claims `machine_key` for the caller (slot 1) and mints the missing slots 2..=slots.
/// `slots` is the total wanted, 1..=8.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotsRequest {
    pub schema_version: u32,
    pub machine_key: String,
    pub slots: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotsResponse {
    pub schema_version: u32,
    pub machine_key: String,
    pub slots: Vec<SlotEnrollment>,
}

/// `slot` is 2..=8 (slot 1 is the caller). `credential` is `Some` only in the
/// response that minted it.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SlotEnrollment {
    pub slot: u32,
    pub node_id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential: Option<String>,
}

impl std::fmt::Debug for SlotEnrollment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SlotEnrollment")
            .field("slot", &self.slot)
            .field("node_id", &self.node_id)
            .field(
                "credential",
                &self.credential.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DesiredState {
    Running,
    Draining,
    Stopped,
}

/// POST /v1/worker/control, under the node's bearer. `schema_version` is
/// `MACHINE_SCHEMA_VERSION`, `NODE_SLOTS_SCHEMA_VERSION` to be told the node's slot count, or
/// `NODE_HARNESSES_SCHEMA_VERSION` to be told its desired harness set as well.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlRequest {
    pub schema_version: u32,
    /// Spec 0022: the node's harness bundles after its last reconcile, sent only with
    /// `NODE_HARNESSES_SCHEMA_VERSION`. Empty (and absent) before the first one.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub harnesses: Vec<HarnessBundleStatus>,
}

/// `generation` is >= 1. `handoff` lists attempts on this machine to hand off now.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlResponse {
    pub schema_version: u32,
    pub machine_key: String,
    pub desired: DesiredState,
    pub generation: u64,
    pub handoff: Vec<Uuid>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub qualification: Option<QualificationPin>,
    /// Spec 0015: how many agents this node may run at once, queued attempts and
    /// hand-started sessions together (the server's Setting for the node, `0..=MAX_NODE_SLOTS`;
    /// 0 admits nothing new). Sent only in the reply to a `NODE_SLOTS_SCHEMA_VERSION` request,
    /// with that `schema_version`. Absent (an older server): one slot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub slots: Option<u32>,
    /// The node's limits (the server's Settings value `node-limits`), sent with `slots`. A node
    /// that has none admits no sandbox.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub limits: Option<NodeLimits>,
    /// Spec 0022: the harness bundles this node should hold, derived from the providers enabled
    /// for its machine. Sent only in the reply to a `NODE_HARNESSES_SCHEMA_VERSION` request.
    /// Absent: the node keeps what it has and runs its harnesses from the image.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub harnesses: Option<DesiredHarnessSet>,
}
/// The node's desired harness set (spec 0022 §3). The server sends no download location: the
/// worker installs only a bundle its own compiled catalog lists at that exact version and digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesiredHarnessSet {
    pub harnesses: Vec<DesiredHarness>,
    /// The server's Setting: the most one bundle download may take, in milliseconds (>= 1).
    pub fetch_timeout_ms: u64,
    /// The server's Setting: the most bytes one bundle archive, or the executable extracted
    /// from it, may have (>= 1).
    pub max_bundle_bytes: u64,
}
/// One harness the node should hold. `bundle_digest` is the bundle archive's SHA-256 (64
/// lowercase hex), the catalog's `bundle.archive_sha256`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DesiredHarness {
    pub name: String,
    pub version: String,
    pub bundle_digest: String,
}
impl DesiredHarnessSet {
    /// Format checks only: bounded, unique names, digest shape, nonzero Settings.
    pub fn validate(&self) -> Result<(), &'static str> {
        let short = |v: &str| (1..=128).contains(&v.len()) && !v.chars().any(char::is_control);
        let names_unique = self
            .harnesses
            .iter()
            .enumerate()
            .all(|(i, h)| !self.harnesses[..i].iter().any(|o| o.name == h.name));
        (self.harnesses.len() <= MAX_DESIRED_HARNESSES
            && names_unique
            && self.fetch_timeout_ms > 0
            && self.max_bundle_bytes > 0
            && self.harnesses.iter().all(|h| {
                short(&h.name)
                    && short(&h.version)
                    && h.bundle_digest.len() == 64
                    && h.bundle_digest
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
            }))
        .then_some(())
        .ok_or("invalid desired harness set")
    }
}
/// One desired harness as the node holds it: installed, or the reason it is waiting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HarnessBundleStatus {
    /// Exhaustive runnable model list, or None for provider-selected models.
    /// Missing on old workers: servers must treat capability as unknown.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runnable_models: Option<Vec<String>>,
    /// Known models this CLI cannot run. Empty only when model capabilities are reported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub unsupported_models: Option<Vec<String>>,
    pub name: String,
    pub version: String,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waiting: Option<HarnessBundleWaiting>,
    /// The installed bundle archive's SHA-256 (64 lowercase hex), as the node verified it: the
    /// catalog's `bundle.archive_sha256`, comparable with `DesiredHarness::bundle_digest`.
    /// Present only for an installed bundle; absent while waiting and from older workers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bundle_digest: Option<String>,
}
/// Why a desired harness bundle is not installed. The machine is the reporting node's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "code", rename_all = "snake_case", deny_unknown_fields)]
pub enum HarnessBundleWaiting {
    /// The worker's compiled catalog does not list the wanted version and digest; nothing was
    /// installed. `catalog_version` is None when the catalog has no such CLI.
    HarnessBundleCatalogMismatch {
        cli: String,
        server_version: String,
        catalog_version: Option<String>,
    },
    /// Fetching, verifying or installing the catalog's bundle failed; nothing was installed.
    HarnessBundleFetchFailed {
        cli: String,
        version: String,
        reason: String,
    },
}
impl HarnessBundleWaiting {
    pub fn code(&self) -> &'static str {
        match self {
            Self::HarnessBundleCatalogMismatch { .. } => "harness_bundle_catalog_mismatch",
            Self::HarnessBundleFetchFailed { .. } => "harness_bundle_fetch_failed",
        }
    }
}
impl std::fmt::Display for HarnessBundleWaiting {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HarnessBundleCatalogMismatch {
                cli,
                server_version,
                catalog_version,
            } => write!(
                f,
                "{}: {cli}: the server wants {server_version}, the worker catalog has {}{}",
                self.code(),
                catalog_version.as_deref().unwrap_or("none"),
                if catalog_version.as_deref() == Some(server_version) {
                    " with another bundle digest"
                } else {
                    ""
                }
            ),
            Self::HarnessBundleFetchFailed {
                cli,
                version,
                reason,
            } => write!(f, "{}: {cli} {version}: {reason}", self.code()),
        }
    }
}
/// Limits a node applies itself, from the server's Settings; read at every use.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NodeLimits {
    /// Free sandbox storage the node needs before it requests or accepts work.
    pub sandbox_headroom_bytes: u64,
    /// Build-cache toolchain keys kept per project; older idle ones are deleted.
    pub build_cache_keys_kept: u32,
    /// Failed recovery passes before a slot's state is archived and the slot freed; 0 never
    /// archives for the count. Absent (an older server): the node's own `[retry].recovery_pass_limit`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recovery_pass_limit: Option<u32>,
}
impl NodeLimits {
    /// The pass limit in force: the server's, else `configured`. The node needs at least two
    /// passes (source retention gives up one pass earlier).
    pub fn recovery_pass_limit(limits: Option<&Self>, configured: u32) -> u32 {
        match limits.and_then(|limits| limits.recovery_pass_limit) {
            None => configured,
            Some(0) => u32::MAX,
            Some(limit) => limit.max(2),
        }
    }
}
impl ControlResponse {
    /// The node's slot count; one when the server names none.
    pub fn node_slots(&self) -> u32 {
        self.slots.unwrap_or(1).min(MAX_NODE_SLOTS)
    }
}

/// `digest` is 64 lowercase hex characters.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactPin {
    pub id: String,
    pub version: String,
    pub digest: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct QualificationPin {
    pub renderer: ArtifactPin,
    pub effective_at_ms: u64,
    pub expires_at_ms: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HandoffReason {
    OwnerStop,
    ServiceStop,
    Restart,
}

/// POST /v1/worker/handoffs (node announces a handoff it is performing).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct HandoffNotice {
    pub schema_version: u32,
    pub attempt_id: Uuid,
    pub reason: HandoffReason,
}

/// POST /v2/worker/launch-failure: the node holding an offered or preparing attempt will not launch
/// it. `stage` is at most 64 bytes, `error` at most 1024 (see [`WorkerDecline::new`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerDecline {
    pub attempt_id: Uuid,
    pub stage: String,
    pub error: String,
}
impl WorkerDecline {
    pub const MAX_STAGE_BYTES: usize = 64;
    pub const MAX_ERROR_BYTES: usize = 1024;
    /// Bounds both texts on a char boundary; an empty one becomes "unknown".
    pub fn new(attempt_id: Uuid, stage: &str, error: &str) -> Self {
        let bounded = |text: &str, max: usize| {
            let text = text.trim();
            let mut end = text.len().min(max);
            while !text.is_char_boundary(end) {
                end -= 1;
            }
            match &text[..end] {
                "" => "unknown".to_owned(),
                text => text.to_owned(),
            }
        };
        Self {
            attempt_id,
            stage: bounded(stage, Self::MAX_STAGE_BYTES),
            error: bounded(error, Self::MAX_ERROR_BYTES),
        }
    }
}

/// POST /v1/worker/qualifications. `result` is the Claude stream-json `result` event, verbatim.
/// The response body is `QualificationPin`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasuredCall {
    pub call: String,
    pub prompt_utf8_bytes: u64,
    pub prompt_sha256: String,
    pub result: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct MeasurementSubmission {
    pub schema_version: u32,
    pub calls: Vec<MeasuredCall>,
}

/// How a stopped host's stop is proven when its guardian could not prove it itself (swarm
/// phase 1, D2 ruling). Absent (or `guardian`) means the guardian's own kernel evidence. The
/// other kinds carry only the outside facts that prove every process of the lost guardian is
/// dead; a stopped observation proven by one carries no guardian evidence (no ECHILD flag,
/// reap count or root status).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "proof_kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum StopProof {
    /// The guardian's own kernel evidence (the default when absent).
    Guardian,
    /// The machine rebooted after the launch: the guardian's boot (`old_boot_id`) is not the
    /// boot that recorded the proof (`new_boot_id`).
    BootChanged {
        old_boot_id: Uuid,
        new_boot_id: Uuid,
    },
    /// No process of the guardian is left in the service's systemd unit: invocation
    /// `invocation_id` of `unit` found the guardian's own process gone and its cgroup holding
    /// only the service, live guardians and their descendants, on the guardian's boot.
    CgroupTeardown { invocation_id: String, unit: String },
}
impl StopProof {
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Guardian => "guardian",
            Self::BootChanged { .. } => "boot_changed",
            Self::CgroupTeardown { .. } => "cgroup_teardown",
        }
    }
    pub fn is_guardian(&self) -> bool {
        matches!(self, Self::Guardian)
    }
    /// The facts' shape: a reboot names the guardian's boot and a different one; a teardown
    /// names a systemd invocation id (32 lowercase hex) and a `.service` unit.
    pub fn validate(&self, guardian_boot_id: &str) -> Result<(), &'static str> {
        match self {
            Self::Guardian => Ok(()),
            Self::BootChanged {
                old_boot_id,
                new_boot_id,
            } => {
                let named = Uuid::parse_str(guardian_boot_id).ok() == Some(*old_boot_id);
                (named && old_boot_id != new_boot_id && !new_boot_id.is_nil())
                    .then_some(())
                    .ok_or("boot_changed proof must name the guardian's boot and another")
            }
            Self::CgroupTeardown {
                invocation_id,
                unit,
            } => (is_invocation_id(invocation_id) && is_service_unit(unit))
                .then_some(())
                .ok_or("cgroup_teardown proof needs a systemd invocation id and unit"),
        }
    }
}

fn is_invocation_id(id: &str) -> bool {
    id.len() == 32
        && id
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn is_service_unit(unit: &str) -> bool {
    unit.len() <= 256
        && unit.ends_with(".service")
        && unit.len() > ".service".len()
        && !unit.contains('/')
        && !unit.chars().any(char::is_control)
}

/// POST /v1/worker/lost-attempts (swarm phase 1, D2 ruling C). A restarted node asks the
/// server to release the hold on one of its attempts whose host was lost (its guardian cannot
/// prove the stop) and to retry the task. `proof` is the outside fact that every process of the
/// lost host is dead: `boot_changed` or `cgroup_teardown`, never `guardian`. The node has
/// pushed the attempt's work to its task branch before it asks; its preserved sandbox stays
/// for the operator.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LostAttemptRelease {
    pub schema_version: u32,
    pub attempt_id: Uuid,
    pub proof: StopProof,
}
/// Why a lost attempt failed: its host was lost with the machine (a reboot, not charged to the
/// lineage budgets) or with the service (a crash, charged).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LostReason {
    LostAfterReboot,
    LostAfterCrash,
}
impl LostReason {
    /// `boot_changed` is a reboot; `cgroup_teardown` a crash; a guardian proof is no loss.
    pub fn of(proof: &StopProof) -> Option<Self> {
        match proof {
            StopProof::Guardian => None,
            StopProof::BootChanged { .. } => Some(Self::LostAfterReboot),
            StopProof::CgroupTeardown { .. } => Some(Self::LostAfterCrash),
        }
    }
}
/// The answer to `LostAttemptRelease`: the attempt failed for `reason`; `released` when its
/// task claim was released for a retry, else `held` names what still blocks the retry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LostAttemptReleased {
    pub schema_version: u32,
    pub attempt_id: Uuid,
    pub reason: LostReason,
    pub charged: bool,
    pub released: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub held: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stop_proof_kinds_round_trip_and_validate() {
        let old = Uuid::from_u128(1);
        let boot = StopProof::BootChanged {
            old_boot_id: old,
            new_boot_id: Uuid::from_u128(2),
        };
        let json = serde_json::to_value(&boot).unwrap();
        assert_eq!(json["proof_kind"], "boot_changed");
        assert_eq!(serde_json::from_value::<StopProof>(json).unwrap(), boot);
        assert_eq!(boot.validate(&old.to_string()), Ok(()));
        assert!(boot.validate(&Uuid::from_u128(3).to_string()).is_err());
        let same = StopProof::BootChanged {
            old_boot_id: old,
            new_boot_id: old,
        };
        assert!(same.validate(&old.to_string()).is_err());
        let teardown = StopProof::CgroupTeardown {
            invocation_id: "0123456789abcdef0123456789abcdef".into(),
            unit: "aq-node@ms1.service".into(),
        };
        assert_eq!(teardown.kind(), "cgroup_teardown");
        assert_eq!(teardown.validate("any"), Ok(()));
        let bad = StopProof::CgroupTeardown {
            invocation_id: "x".into(),
            unit: "../aq-node@ms1.service".into(),
        };
        assert!(bad.validate("any").is_err());
        let guardian: StopProof = serde_json::from_str(r#"{"proof_kind":"guardian"}"#).unwrap();
        assert!(guardian.is_guardian());
        assert!(serde_json::from_str::<StopProof>(r#"{"proof_kind":"boot_changed"}"#).is_err());
        let release = LostAttemptRelease {
            schema_version: 1,
            attempt_id: Uuid::from_u128(5),
            proof: teardown.clone(),
        };
        let json = serde_json::to_value(&release).unwrap();
        assert_eq!(json["proof"]["proof_kind"], "cgroup_teardown");
        assert_eq!(
            serde_json::from_value::<LostAttemptRelease>(json).unwrap(),
            release
        );
        assert_eq!(LostReason::of(&boot), Some(LostReason::LostAfterReboot));
        assert_eq!(LostReason::of(&teardown), Some(LostReason::LostAfterCrash));
        assert_eq!(LostReason::of(&StopProof::Guardian), None);
        assert_eq!(
            serde_json::to_value(LostReason::LostAfterCrash).unwrap(),
            "lost_after_crash"
        );
    }

    #[test]
    fn api_error_round_trips() {
        let e = ApiError {
            error: FORBIDDEN.into(),
            message: "no".into(),
        };
        let json = serde_json::to_string(&e).unwrap();
        assert_eq!(json, r#"{"error":"forbidden","message":"no"}"#);
        assert_eq!(serde_json::from_str::<ApiError>(&json).unwrap(), e);
    }

    #[test]
    fn the_server_pass_limit_replaces_the_configured_one() {
        let limits = |extra: &str| -> NodeLimits {
            serde_json::from_str(&format!(
                r#"{{"sandbox_headroom_bytes":1,"build_cache_keys_kept":2{extra}}}"#
            ))
            .unwrap()
        };
        let limit = |limits: &NodeLimits| NodeLimits::recovery_pass_limit(Some(limits), 6);
        assert_eq!(NodeLimits::recovery_pass_limit(None, 6), 6);
        assert_eq!(limit(&limits("")), 6, "an older server sends none");
        assert_eq!(limit(&limits(r#","recovery_pass_limit":9"#)), 9);
        assert_eq!(limit(&limits(r#","recovery_pass_limit":1"#)), 2);
        assert_eq!(limit(&limits(r#","recovery_pass_limit":0"#)), u32::MAX);
        let json = serde_json::to_string(&limits("")).unwrap();
        assert!(!json.contains("recovery_pass_limit"), "{json}");
    }
    #[test]
    fn machine_fixture_round_trips() {
        fn rt<T: Serialize + serde::de::DeserializeOwned>(v: &serde_json::Value) {
            let t: T = serde_json::from_value(v.clone()).unwrap();
            assert_eq!(&serde_json::to_value(&t).unwrap(), v);
        }
        let f: serde_json::Value =
            serde_json::from_str(include_str!("../fixtures/machine-v1.json")).unwrap();
        let o = f.as_object().unwrap();
        assert_eq!(o.len(), 12);
        rt::<ControlResponse>(&o["control_response_slots"]);
        let old: ControlResponse = serde_json::from_value(o["control_response"].clone()).unwrap();
        assert_eq!((old.slots, old.node_slots()), (None, 1));
        let new: ControlResponse =
            serde_json::from_value(o["control_response_slots"].clone()).unwrap();
        assert_eq!((new.schema_version, new.node_slots()), (2, 8));
        rt::<SlotsRequest>(&o["slots_request"]);
        rt::<SlotsResponse>(&o["slots_response"]);
        rt::<ControlRequest>(&o["control_request"]);
        rt::<ControlRequest>(&o["control_request_harnesses"]);
        rt::<ControlRequest>(&o["control_request_harness_digests"]);
        rt::<ControlRequest>(&o["control_request_harness_models"]);
        let models: ControlRequest =
            serde_json::from_value(o["control_request_harness_models"].clone()).unwrap();
        assert_eq!(
            models.harnesses[0].runnable_models.as_deref(),
            Some(["gemini-4-neon-high".into()].as_slice())
        );
        assert_eq!(
            models.harnesses[1].unsupported_models.as_deref(),
            Some(["gpt-6.3-astra".into()].as_slice())
        );
        assert!(models.harnesses[2].runnable_models.is_none());
        assert_eq!(models.harnesses[2].unsupported_models, Some(vec![]));

        rt::<ControlResponse>(&o["control_response_harnesses"]);
        let wanted: ControlResponse =
            serde_json::from_value(o["control_response_harnesses"].clone()).unwrap();
        let set = wanted.harnesses.as_ref().unwrap();
        assert_eq!(wanted.schema_version, NODE_HARNESSES_SCHEMA_VERSION);
        assert_eq!(set.validate(), Ok(()));
        assert_eq!(set.harnesses[0].name, "antigravity");
        // An installed bundle reports the digest it was verified as: the desired one.
        let digests: ControlRequest =
            serde_json::from_value(o["control_request_harness_digests"].clone()).unwrap();
        assert_eq!(
            (
                digests.schema_version,
                digests.harnesses[0].bundle_digest.as_deref()
            ),
            (
                NODE_HARNESSES_SCHEMA_VERSION,
                set.harnesses[0].bundle_digest.as_str().into()
            )
        );
        assert_eq!(digests.harnesses[1].bundle_digest, None);
        // Older replies carry no desired set: the node runs its harnesses from the image.
        assert_eq!((old.harnesses, new.harnesses), (None, None));
        let report: ControlRequest =
            serde_json::from_value(o["control_request_harnesses"].clone()).unwrap();
        assert_eq!(
            report.harnesses[1].waiting.as_ref().unwrap().to_string(),
            "harness_bundle_catalog_mismatch: codex: the server wants 0.167.0, the worker catalog has 0.166.0"
        );
        rt::<ControlResponse>(&o["control_response"]);
        rt::<HandoffNotice>(&o["handoff_notice"]);
        rt::<MeasurementSubmission>(&o["measurement_submission"]);
        rt::<QualificationPin>(&o["qualification_pin"]);
    }

    #[test]
    fn worker_decline_bounds_texts_on_char_boundaries() {
        let d = WorkerDecline::new(Uuid::nil(), &"s".repeat(70), &"é".repeat(600));
        assert_eq!(d.stage.len(), 64);
        assert_eq!(d.error.len(), 1024);
        assert_eq!(WorkerDecline::new(Uuid::nil(), " ", "").error, "unknown");
        let wire = serde_json::to_value(&d).unwrap();
        let mut keys: Vec<_> = wire.as_object().unwrap().keys().collect();
        keys.sort();
        assert_eq!(keys, ["attempt_id", "error", "stage"]);
    }

    #[test]
    fn slot_enrollment_debug_redacts_credential() {
        let s = format!(
            "{:?}",
            SlotEnrollment {
                slot: 2,
                node_id: Uuid::nil(),
                credential: Some("aqn_secret".into())
            }
        );
        assert!(s.contains("<redacted>"));
        assert!(!s.contains("aqn_secret"));
    }

    #[test]
    fn desired_state_is_snake_case() {
        assert_eq!(
            serde_json::to_string(&DesiredState::Draining).unwrap(),
            "\"draining\""
        );
        assert_eq!(
            serde_json::to_string(&HandoffReason::ServiceStop).unwrap(),
            "\"service_stop\""
        );
    }

    #[test]
    fn desired_harness_set_format_is_checked() {
        let harness = |name: &str| DesiredHarness {
            name: name.into(),
            version: "1.5.25".into(),
            bundle_digest: "a".repeat(64),
        };
        let set = |harnesses| DesiredHarnessSet {
            harnesses,
            fetch_timeout_ms: 1,
            max_bundle_bytes: 1,
        };
        assert_eq!(set(vec![harness("antigravity")]).validate(), Ok(()));
        assert!(set(vec![harness("a"), harness("a")]).validate().is_err());
        let mut upper = harness("a");
        upper.bundle_digest = "A".repeat(64);
        assert!(set(vec![upper]).validate().is_err());
        assert!(set(vec![harness("")]).validate().is_err());
        let mut zero = set(vec![]);
        zero.max_bundle_bytes = 0;
        assert!(zero.validate().is_err());
        let failed = HarnessBundleWaiting::HarnessBundleFetchFailed {
            cli: "antigravity".into(),
            version: "1.5.25".into(),
            reason: "archive digest mismatch".into(),
        };
        let json = serde_json::to_value(&failed).unwrap();
        assert_eq!(json["code"], "harness_bundle_fetch_failed");
        assert_eq!(
            failed.to_string(),
            "harness_bundle_fetch_failed: antigravity 1.5.25: archive digest mismatch"
        );
        let same = HarnessBundleWaiting::HarnessBundleCatalogMismatch {
            cli: "antigravity".into(),
            server_version: "1.5.25".into(),
            catalog_version: Some("1.5.25".into()),
        };
        assert!(
            same.to_string()
                .ends_with("1.5.25 with another bundle digest")
        );
    }

    #[test]
    fn unknown_fields_are_refused() {
        assert!(serde_json::from_str::<ControlRequest>(r#"{"schema_version":1,"x":1}"#).is_err());
    }

    #[test]
    fn machine_key_rule_matches_worker_machine_v1() {
        for ok in ["desktop", "a", "desk-1", "0a", &"a".repeat(63)] {
            assert!(valid_machine_key(ok), "{ok}");
        }
        for bad in ["", "-a", "Desk", "a_b", "a b", &"a".repeat(64)] {
            assert!(!valid_machine_key(bad), "{bad}");
        }
    }
}
