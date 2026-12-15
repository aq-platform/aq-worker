//! Enrolled receipt inventory and original terminal publication.
use super::*;
use aq_node_service::{LinkError, ServerLink};
use aq_worker::native::http::NativeClient;
use base64::{Engine, engine::general_purpose::STANDARD};
use tokio::sync::OnceCell;

pub(in crate::service) const CONTRACT: &str = "receipt-inventory-v2";

#[derive(Serialize)]
struct InventoryRequest<'a> {
    contract: &'static str,
    machine_id: &'a str,
    node_id: Uuid,
    boot_id: Uuid,
    items: [InventoryQuery<'a>; 1],
}

#[derive(Serialize)]
struct InventoryQuery<'a> {
    attempt_id: Uuid,
    generation: u64,
    slot: u32,
    stopped_digest: Digest,
    result: ResultQuery<'a>,
    outbox: [OutboxQuery; 3],
}

#[derive(Serialize)]
struct ResultQuery<'a> {
    report_id: Uuid,
    body_digest: Digest,
    pushed_ref: Option<&'a str>,
    pushed_head: Option<&'a str>,
}

#[derive(Serialize)]
struct OutboxQuery {
    local_seq: u64,
    kind: OutboxKind,
    digest: Digest,
}

#[derive(Serialize)]
#[serde(rename_all = "snake_case")]
enum OutboxKind {
    Started,
    Stopped,
    Result,
}

#[derive(Deserialize)]
struct InventoryReply {
    contract: String,
    items: Vec<InventoryItem>,
}

#[derive(Deserialize)]
struct InventoryItem {
    attempt_id: Uuid,
    generation: u64,
    status: InventoryStatus,
    missing: Option<MissingReceipts>,
    refusal: Option<WireRefusal>,
    started: Option<TerminalEvidence>,
    stopped: Option<TerminalEvidence>,
    release: Option<Release>,
    handoff: Option<Handoff>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum InventoryStatus {
    Complete,
    Missing,
    Refused,
}

#[derive(Deserialize)]
struct MissingReceipts {
    stopped: bool,
    result: bool,
    outbox_local_seqs: Vec<u64>,
}

#[derive(Deserialize)]
struct TerminalEvidence {
    request_digest: Digest,
    ack_digest: Option<Digest>,
    ack_body_b64: Option<String>,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct Release {
    pub state: ReleaseState,
    pub at_ms: Option<u64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum ReleaseState {
    Held,
    Released,
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
pub(super) struct Handoff {
    pub state: HandoffState,
    pub report_id: Option<Uuid>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum HandoffState {
    Pending,
    Delivered,
    None,
}

#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum WireRefusal {
    UnknownAttempt,
    GenerationMismatch,
    BootMismatch,
    SlotReassigned,
    NodeScopeMismatch,
    DigestMismatch,
    OutboxEntryUnknown,
    AmbiguousMatch,
}

impl std::fmt::Display for WireRefusal {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.reason())
    }
}

impl std::error::Error for WireRefusal {}

impl WireRefusal {
    pub(super) fn reason(self) -> &'static str {
        match self {
            Self::UnknownAttempt => "server_evidence_missing",
            Self::GenerationMismatch | Self::BootMismatch | Self::NodeScopeMismatch => {
                "server_identity_conflict"
            }
            Self::SlotReassigned => "server_slot_reassigned",
            Self::DigestMismatch => "server_receipt_conflict",
            Self::OutboxEntryUnknown => "server_outbox_entry_unknown",
            Self::AmbiguousMatch => "server_evidence_ambiguous",
        }
    }
}

pub(super) struct ServerReceipts {
    pub missing: Vec<Kind>,
    pub stopped: Option<VerifiedStop>,
    pub release: Release,
    pub handoff: Handoff,
}

fn inventory_digest(bytes: &[u8]) -> Digest {
    // The server re-encodes its typed documents with serde_json::to_vec.
    // The archive planner uses that same encoding and checks the saved result bytes.
    Digest::of(bytes)
}

fn inventory_request(plan: &Plan) -> Result<InventoryRequest<'_>> {
    let binding = &plan.binding;
    let [stopped, result] = plan.outboxes.as_slice() else {
        return Err(refuse("result_outbox_missing"));
    };
    if stopped.kind != Kind::Stopped
        || result.kind != Kind::Result
        || !(0 < plan.started_sequence
            && plan.started_sequence < stopped.sequence
            && stopped.sequence < result.sequence)
    {
        return Err(refuse("local_terminal_lineage_conflict"));
    }
    if plan
        .outboxes
        .iter()
        .any(|o| Digest::of(&o.bytes) != o.digest)
    {
        return Err(refuse("outbox_changed"));
    }
    let report = aq_admission::result_record::decode_report(&result.bytes)?;
    let header = |name| {
        result
            .headers
            .iter()
            .find(|(key, _)| *key == name)
            .map(|(_, value)| value.as_str())
    };
    let pushed_ref = header(aq_node_git::transport::PUSHED_REF_HEADER);
    let pushed_head = header(aq_node_git::transport::PUSHED_HEAD_HEADER);
    if pushed_ref.is_some() != pushed_head.is_some() {
        return Err(refuse("result_evidence_conflict"));
    }
    let stopped_digest = inventory_digest(&stopped.bytes);
    let result_digest = inventory_digest(&result.bytes);
    Ok(InventoryRequest {
        contract: CONTRACT,
        machine_id: &binding.machine_key,
        node_id: binding.node_id,
        boot_id: binding.boot_id,
        items: [InventoryQuery {
            attempt_id: binding.attempt_id,
            generation: binding.generation,
            slot: binding.slot,
            stopped_digest: stopped_digest.clone(),
            result: ResultQuery {
                report_id: report.report_id,
                body_digest: result_digest.clone(),
                pushed_ref,
                pushed_head,
            },
            outbox: [
                OutboxQuery {
                    local_seq: plan.started_sequence,
                    kind: OutboxKind::Started,
                    digest: inventory_digest(&plan.started_request),
                },
                OutboxQuery {
                    local_seq: stopped.sequence,
                    kind: OutboxKind::Stopped,
                    digest: stopped_digest,
                },
                OutboxQuery {
                    local_seq: result.sequence,
                    kind: OutboxKind::Result,
                    digest: result_digest,
                },
            ],
        }],
    })
}

fn inventory_reply(bytes: &[u8], plan: &Plan, report_id: Uuid) -> Result<ServerReceipts> {
    let response: InventoryReply =
        serde_json::from_slice(bytes).map_err(|_| refuse("receipt_inventory_invalid_response"))?;
    if response.contract != CONTRACT {
        return Err(refuse("receipt_inventory_unsupported"));
    }
    let item = match response.items.as_slice() {
        [] => return Err(refuse("server_evidence_missing")),
        [item] => item,
        _ => return Err(refuse("server_evidence_ambiguous")),
    };
    if item.attempt_id != plan.binding.attempt_id || item.generation != plan.binding.generation {
        return Err(refuse("server_identity_conflict"));
    }
    let invalid = || refuse("receipt_inventory_invalid_response");
    if matches!(item.status, InventoryStatus::Refused) {
        return Err(item.refusal.ok_or_else(invalid)?.into());
    }
    if item.refusal.is_some() {
        return Err(invalid());
    }
    let missing = item.missing.as_ref().ok_or_else(invalid)?;
    if missing.outbox_local_seqs.contains(&plan.started_sequence) {
        return Err(refuse("started_lineage_unverified"));
    }
    let (kinds, mut expected_seqs): (Vec<_>, Vec<_>) = plan
        .outboxes
        .iter()
        .filter(|o| match o.kind {
            Kind::Stopped => missing.stopped,
            Kind::Result => missing.result,
        })
        .map(|o| (o.kind, o.sequence))
        .unzip();
    expected_seqs.sort_unstable();
    let mut reported_seqs = missing.outbox_local_seqs.clone();
    reported_seqs.sort_unstable();
    if reported_seqs != expected_seqs
        || kinds.is_empty() != matches!(item.status, InventoryStatus::Complete)
    {
        return Err(invalid());
    }
    if missing.stopped && !missing.result {
        return Err(refuse("central_terminal_lineage_conflict"));
    }
    let started = item
        .started
        .as_ref()
        .ok_or_else(|| refuse("started_lineage_unverified"))?;
    if started.request_digest != inventory_digest(&plan.started_request) {
        return Err(refuse("started_lineage_mismatch"));
    }
    let (Some(ack_digest), Some(ack)) = (&started.ack_digest, &started.ack_body_b64) else {
        return Err(refuse("started_lineage_unverified"));
    };
    if *ack_digest != inventory_digest(&plan.started_receipt)
        || STANDARD.decode(ack).map_err(|_| invalid())? != plan.started_receipt
    {
        return Err(refuse("started_lineage_mismatch"));
    }
    let stopped = if let Some(evidence) = &item.stopped {
        let conflict = || refuse("central_terminal_lineage_conflict");
        let ack = STANDARD
            .decode(evidence.ack_body_b64.as_deref().ok_or_else(conflict)?)
            .map_err(|_| conflict())?;
        if missing.stopped
            || evidence.request_digest != plan.outboxes[0].digest
            || evidence.ack_digest.as_ref() != Some(&inventory_digest(&ack))
        {
            return Err(conflict());
        }
        Some(VerifiedStop::new(plan, ack).map_err(|_| conflict())?)
    } else {
        None
    };
    let release = item.release.as_ref().ok_or_else(invalid)?;
    let handoff = item.handoff.as_ref().ok_or_else(invalid)?;
    if handoff.report_id.is_some_and(|id| id != report_id)
        || (handoff.state == HandoffState::Delivered && handoff.report_id.is_none())
    {
        return Err(refuse("handoff_report_conflict"));
    }
    Ok(ServerReceipts {
        missing: kinds,
        stopped,
        release: *release,
        handoff: *handoff,
    })
}

fn inventory_http_error(error: anyhow::Error) -> anyhow::Error {
    refuse(match error.downcast_ref::<LinkError>().map(|e| e.status) {
        Some(400) => "receipt_inventory_invalid_request",
        Some(401 | 403) => "receipt_inventory_auth",
        Some(404) => "receipt_inventory_unsupported",
        Some(503) => "receipt_inventory_backoff",
        _ => "receipt_inventory_transport",
    })
}

#[async_trait::async_trait]
pub(super) trait ReceiptClient {
    async fn inventory(&self, plan: &Plan) -> Result<ServerReceipts>;
    async fn replay(
        &self,
        plan: &Plan,
        outbox: &Outbox,
        stopped: Option<&VerifiedStop>,
    ) -> Result<Vec<u8>>;
}

pub(super) struct EnrolledClient {
    link: ServerLink,
    native: NativeClient,
    supported: OnceCell<bool>,
}

impl EnrolledClient {
    pub(super) fn new(worker: &WorkerConfig) -> Result<Self> {
        Ok(Self {
            native: NativeClient::from_config(worker)?,
            link: ServerLink::new(
                &worker.server_url,
                &worker.credential,
                worker
                    .cf_client_id
                    .as_deref()
                    .zip(worker.cf_client_secret.as_deref()),
            )?,
            supported: OnceCell::new(),
        })
    }
}

#[async_trait::async_trait]
impl ReceiptClient for EnrolledClient {
    async fn inventory(&self, plan: &Plan) -> Result<ServerReceipts> {
        let request = inventory_request(plan)?;
        if !*self
            .supported
            .get_or_try_init(|| async {
                self.link
                    .receipt_inventory_supported()
                    .await
                    .map_err(inventory_http_error)
            })
            .await?
        {
            return Err(refuse("receipt_inventory_unsupported"));
        }
        let report_id = request.items[0].result.report_id;
        let bytes = serde_json::to_vec(&request)?;
        let response = self
            .link
            .receipt_inventory(bytes)
            .await
            .map_err(inventory_http_error)?;
        inventory_reply(&response, plan, report_id)
    }
    async fn replay(
        &self,
        plan: &Plan,
        outbox: &Outbox,
        stopped: Option<&VerifiedStop>,
    ) -> Result<Vec<u8>> {
        use aq_phase_terminal_protocol as frozen;
        use frozen::refresh_v1 as refresh;
        // Deserializing and reserializing is allowed only when byte-identical.
        // Existing normal client methods preserve protocol headers and validation.
        match outbox.kind {
            Kind::Stopped => {
                if let Ok(q) = serde_json::from_slice::<frozen::StoppedRequest>(&outbox.bytes)
                    && q.validate().is_ok()
                    && serde_json::to_vec(&q)? == outbox.bytes
                {
                    return Ok(serde_json::to_vec(
                        &self.native.phase_terminal_stopped(&q).await?,
                    )?);
                }
                let q: refresh::StoppedRequest = serde_json::from_slice(&outbox.bytes)?;
                ensure!(
                    serde_json::to_vec(&q)? == outbox.bytes,
                    "stopped bytes changed"
                );
                Ok(serde_json::to_vec(
                    &self.native.refresh_terminal_stopped(&q).await?,
                )?)
            }
            Kind::Result => {
                let q = aq_admission::result_record::decode_report(&outbox.bytes)?;
                ensure!(
                    serde_json::to_vec(&q)? == outbox.bytes,
                    "result bytes changed"
                );
                let expected: aq_admission::result_record::Receipt =
                    serde_json::from_slice(&outbox.receipt)?;
                ensure!(
                    q.binding.attempt_id == plan.binding.attempt_id,
                    "result identity changed"
                );
                Ok(serde_json::to_vec(
                    &self
                        .native
                        .report(
                            &q,
                            &expected.expected_outcome,
                            stopped.map_or(&expected.stopped_receipt, |s| &s.reference),
                            outbox.headers.clone(),
                        )
                        .await?,
                )?)
            }
        }
    }
}
