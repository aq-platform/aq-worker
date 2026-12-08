//! Server inventory wire contract is coordinated by aq-server task feed834b.
//! Keep it behind this port until the published contract lands; never infer absence
//! from a 404 or a failed query. Terminal publication uses the normal enrolled client.
use super::*;
use aq_worker::native::http::NativeClient;

#[derive(Clone)]
pub(super) struct CentralReceipt {
    pub sequence: u64,
    pub digest: Digest,
    pub receipt: Vec<u8>,
}

#[derive(Clone)]
pub(super) struct ServerReceipts {
    pub binding: Binding,
    pub started_sequence: u64,
    pub started_request: Vec<u8>,
    pub started_receipt: Vec<u8>,
    pub receipts: BTreeMap<Kind, CentralReceipt>,
    pub compute_released: bool,
    pub delivery_handoff: bool,
}

#[async_trait::async_trait]
pub(super) trait ReceiptClient {
    async fn inventory(&self, plan: &Plan) -> Result<ServerReceipts>;
    async fn replay(&self, plan: &Plan, outbox: &Outbox) -> Result<Vec<u8>>;
}

pub(super) struct EnrolledClient(pub NativeClient);
#[async_trait::async_trait]
impl ReceiptClient for EnrolledClient {
    async fn inventory(&self, _plan: &Plan) -> Result<ServerReceipts> {
        Err(refuse("server_receipt_inventory_contract_pending"))
    }
    async fn replay(&self, plan: &Plan, outbox: &Outbox) -> Result<Vec<u8>> {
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
                        &self.0.phase_terminal_stopped(&q).await?,
                    )?);
                }
                let q: refresh::StoppedRequest = serde_json::from_slice(&outbox.bytes)?;
                ensure!(
                    serde_json::to_vec(&q)? == outbox.bytes,
                    "stopped bytes changed"
                );
                Ok(serde_json::to_vec(
                    &self.0.refresh_terminal_stopped(&q).await?,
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
                        .0
                        .report(
                            &q,
                            &expected.expected_outcome,
                            &expected.stopped_receipt,
                            outbox.headers.clone(),
                        )
                        .await?,
                )?)
            }
        }
    }
}

/// Semantic refusals for the server adapter. Wire variants are intentionally not
/// declared here until the server contract is published.
#[derive(Clone, Copy, Debug)]
#[allow(dead_code)]
pub(super) enum ServerRefusal {
    EvidenceMissing,
    EvidenceChanged,
    EvidenceAmbiguous,
    IdentityConflict,
    StartedLineageConflict,
    ReceiptConflict,
    SealMismatch,
    OwnerGate,
}
impl ServerRefusal {
    pub fn reason(self) -> &'static str {
        match self {
            Self::EvidenceMissing => "server_evidence_missing",
            Self::EvidenceChanged => "server_evidence_changed",
            Self::EvidenceAmbiguous => "server_evidence_ambiguous",
            Self::IdentityConflict => "server_identity_conflict",
            Self::StartedLineageConflict => "server_started_lineage_conflict",
            Self::ReceiptConflict => "server_receipt_conflict",
            Self::SealMismatch => "server_seal_mismatch",
            Self::OwnerGate => "server_owner_gate",
        }
    }
}
impl std::fmt::Display for ServerRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.reason())
    }
}
impl std::error::Error for ServerRefusal {}
