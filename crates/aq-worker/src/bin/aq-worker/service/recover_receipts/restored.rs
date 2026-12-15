//! A server restoring a missing terminal operation can issue a new acknowledgment.
//! Keep both requests and archived receipts immutable. Only the server's recording
//! metadata can differ, and only with a validated acknowledgment read from inventory.
use super::*;
use aq_admission::{ArtifactRef, result_record};
use aq_phase_terminal_protocol::{self as frozen, refresh_v1 as refresh};

#[derive(PartialEq)]
pub(super) struct VerifiedStop {
    bytes: Vec<u8>,
    pub(super) reference: ArtifactRef,
}

impl VerifiedStop {
    pub(super) fn new(plan: &Plan, bytes: Vec<u8>) -> Result<Self> {
        let [stop, result] = plan.outboxes.as_slice() else {
            return Err(refuse("result_outbox_missing"));
        };
        let report = result_record::decode_report(&result.bytes)?;
        let archived = result_record::decode_receipt(&result.receipt, &report)?;
        macro_rules! validate {
            ($profile:ident, $q:expr) => {{
                let request = $q;
                let mut expected = $profile::decode_stopped_receipt(&stop.receipt, &request)?;
                let actual = $profile::decode_stopped_receipt(&bytes, &request)?;
                ensure!(
                    serde_json::to_vec(&request)? == stop.bytes
                        && serde_json::to_vec(&expected)? == stop.receipt
                        && serde_json::to_vec(&request.original.evidence)?
                            == serde_json::to_vec(&report.stop)?
                        && expected.original.artifact()? == archived.stopped_receipt,
                    "archived stop differs from acknowledged result"
                );
                expected.original.recorded_at_ms = actual.original.recorded_at_ms;
                expected.original.authority_revision_at_record =
                    actual.original.authority_revision_at_record;
                ensure!(
                    serde_json::to_vec(&expected)? == bytes,
                    "different central stop"
                );
                actual.original.artifact()?
            }};
        }
        let reference = match frozen::decode_stopped_request(&stop.bytes) {
            Ok(request) => validate!(frozen, request),
            Err(_) => validate!(refresh, refresh::decode_stopped_request(&stop.bytes)?),
        };
        Ok(Self { bytes, reference })
    }
}

// Once inventory supplies a receipt it must remain identical for this recovery.
pub(super) fn observe(
    prev: &mut Option<VerifiedStop>,
    current: Option<VerifiedStop>,
) -> Result<()> {
    if prev.is_some() && *prev != current {
        return Err(refuse("central_terminal_lineage_conflict"));
    }
    *prev = current;
    Ok(())
}

pub(super) fn verify(outbox: &Outbox, bytes: &[u8], stopped: Option<&VerifiedStop>) -> Result<()> {
    let conflict = || refuse("replayed_receipt_conflict");
    let matches = match (stopped, outbox.kind) {
        // Older servers do not supply evidence of a replacement recording.
        (None, _) => bytes == outbox.receipt,
        (Some(stop), Kind::Stopped) => bytes == stop.bytes,
        (Some(stop), Kind::Result) => {
            let report = result_record::decode_report(&outbox.bytes)?;
            let mut expected = result_record::decode_receipt(&outbox.receipt, &report)?;
            let actual = result_record::decode_receipt(bytes, &report).map_err(|_| conflict())?;
            expected.recorded_at_ms = actual.recorded_at_ms;
            expected.stopped_receipt = stop.reference.clone();
            serde_json::to_vec(&expected)? == bytes
        }
    };
    if !matches {
        return Err(conflict());
    }
    Ok(())
}
