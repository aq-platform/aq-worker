//! The agent's claim: read from its channel, journaled once, then acknowledged. A live attempt
//! and one re-adopted after a service restart share every step.
use super::*;
use crate::native::journal::Journal;

pub(super) struct Claim {
    bytes: Vec<u8>,
    submission_digest: Digest,
}
impl Claim {
    pub(super) fn read(
        storage: &ChannelStorage,
        binding: &wire::Binding,
        presence: &wire::Presence,
    ) -> Result<Option<Self>> {
        let Some(bytes) = storage.read_submission()? else {
            return Ok(None);
        };
        storage.verify_control(binding, presence)?;
        let submission: wire::Submission = wire::decode(&bytes)?;
        ensure!(
            &submission.binding == binding && wire::encode(&submission)? == bytes,
            "changed/noncanonical result submission"
        );
        Ok(Some(Self {
            submission_digest: submission.digest()?,
            bytes,
        }))
    }
    /// `current` proves the attempt may still claim; a repeat of the recorded claim needs none.
    pub(super) fn record(
        self,
        journal: &mut Journal,
        id: Uuid,
        current: impl FnOnce(&Journal) -> Result<()>,
    ) -> Result<ResultHistory> {
        let Self {
            bytes,
            submission_digest,
        } = self;
        let bytes_digest = Digest::of(&bytes);
        let old = journal.state().result_history(id)?;
        if let Some(claim) = &old.claim {
            ensure!(
                claim.bytes == bytes
                    && claim.bytes_digest == bytes_digest
                    && claim.submission_digest == submission_digest,
                "result claim conflict"
            );
            return Ok(old.clone());
        }
        ensure!(!old.intake_closed, "result intake closed");
        current(journal)?;
        let digest = old.digest()?;
        journal.update_result(id, &digest, |h, revision| {
            h.claim = Some(ClaimRecord {
                bytes,
                bytes_digest,
                submission_digest,
                recorded_revision: revision,
            });
            h.intake_closed = true;
            Ok(())
        })
    }
}
pub(super) fn project_acknowledgment(
    storage: &ChannelStorage,
    id: Uuid,
    history: &ResultHistory,
) -> Result<()> {
    if let Some(ack) = history.acknowledgment()?
        && storage.write_ack(&ack).is_err()
    {
        tracing::warn!(attempt_id=%id,"durable result retained; local acknowledgement projection unavailable");
    }
    Ok(())
}

/// The result intake of an agent that outlived the worker which launched it. The journal stays
/// closed between claims: recovery and inspections of the slot open it too.
pub(in crate::native) struct ReadoptedIntake {
    id: Uuid,
    storage: ChannelStorage,
    binding: wire::Binding,
    presence: wire::Presence,
}
impl ReadoptedIntake {
    pub(in crate::native) fn open(id: Uuid, scope: &ScopeRecord) -> Result<Self> {
        let StorageStage::Ready { pins, .. } = &scope.storage else {
            anyhow::bail!("result storage was never ready");
        };
        let presence = scope.presence()?;
        Ok(Self {
            id,
            storage: ChannelStorage::reopen(&scope.root, pins, &scope.binding, &presence)?,
            binding: scope.binding.clone(),
            presence,
        })
    }
    /// Whether the agent's claim is recorded. The caller has just seen its host running, within
    /// the original deadlines.
    pub(in crate::native) fn poll(
        &self,
        journal: impl FnOnce() -> Result<(aq_node_service::owner_lock::OwnerLock, Journal)>,
    ) -> Result<bool> {
        let Some(claim) = Claim::read(&self.storage, &self.binding, &self.presence)? else {
            return Ok(false);
        };
        let (_held, mut journal) = journal()?;
        let history = claim.record(&mut journal, self.id, |_| {
            ensure!(self.storage.intake_open()?, "result intake owner absent");
            Ok(())
        })?;
        self.storage.close_intake();
        project_acknowledgment(&self.storage, self.id, &history)?;
        Ok(true)
    }
}
