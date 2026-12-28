use super::*;
use aq_worker::native::runner::LostWork;
use recovery::{SourceFailure, bounded_cause};

/// A record that the service must keep the sandbox. Retain the `lost-<attempt>.json`
/// path so a running older service also preserves a quarantined sandbox.
pub(super) fn preserved_sandbox_record(state_dir: &Path, attempt: Uuid) -> PathBuf {
    state_dir.join(format!("lost-{attempt}.json"))
}
/// The proof first sent for a lost attempt (`lost-proof-<attempt>.json`), written before the
/// first post and reused by every retry and restart: the server accepts one proof per attempt.
fn sent_proof(
    state_dir: &Path,
    attempt: Uuid,
    found: aq_protocol::StopProof,
) -> Result<aq_protocol::StopProof> {
    let path = state_dir.join(format!("lost-proof-{attempt}.json"));
    match std::fs::read(&path) {
        Ok(bytes) => serde_json::from_slice(&bytes).context("stored lost-attempt proof"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            write_private(&path, &serde_json::to_vec(&found)?)?;
            Ok(found)
        }
        Err(e) => Err(e).context("read the stored lost-attempt proof"),
    }
}

pub(super) struct LostAttempt<'a> {
    pub(super) attempt: Uuid,
    pub(super) proof: aq_protocol::StopProof,
    pub(super) claim_unreported: bool,
    pub(super) why: &'a str,
    /// How many failed pushes of its work, other than transient ones, come before its release.
    pub(super) push_limit: u32,
}
/// D2 ruling C: a lost attempt with an outside stop proof. Its sandboxes are stopped (kept),
/// its work is pushed to its task branch (`save`, R15), the proof is stored, then the server
/// is asked to fail it and retry its task (`LostAttemptRelease`). `lost-<attempt>.json` in
/// `state_dir` then records what became of its work and marks its sandbox as kept. The slot is
/// freed (`Lost`) once the server released the task for its retry (or had released it with an
/// earlier proof); while the server holds the task (an exhausted budget) or refuses, the slot
/// is held.
pub(super) async fn release_lost(
    stop: impl AsyncFnOnce() -> Result<()>,
    save: impl AsyncFnOnce() -> Result<LostWork>,
    post: impl AsyncFnOnce(aq_protocol::LostAttemptRelease) -> Result<aq_protocol::LostAttemptReleased>,
    state_dir: &Path,
    loss: LostAttempt<'_>,
) -> RecoverOutcome {
    let LostAttempt {
        attempt,
        proof,
        claim_unreported,
        why,
        push_limit,
    } = loss;
    let held = RecoverOutcome::Held;
    if let Err(e) = stop().await {
        return held(format!(
            "the lost attempt's sandbox could not be stopped: {e:#}; {why}"
        ));
    }
    let work = match saved_work(save().await, state_dir, attempt, push_limit, why) {
        Ok(work) => work,
        Err(held) => return held,
    };
    let proof = match sent_proof(state_dir, attempt, proof) {
        Ok(proof) => proof,
        Err(e) => return held(format!("{e:#}; {why}")),
    };
    let request = aq_protocol::LostAttemptRelease {
        schema_version: 1,
        attempt_id: attempt,
        proof: proof.clone(),
    };
    let mut record = loss_record(attempt, &proof, claim_unreported);
    (record["salvaged"], record["work"]) = (work["pushed"].clone(), work);
    let outcome = server_outcome(post(request).await, &mut record, why);
    // Written on every outcome: the record also marks the sandbox as kept, so without it the
    // slot is held (settle would otherwise release, and destroy, a claimed attempt's sandbox).
    let path = preserved_sandbox_record(state_dir, attempt);
    if let Err(e) = write_private(&path, record.to_string().as_bytes()) {
        return held(format!(
            "the lost-attempt record was not written: {e:#}; {why}"
        ));
    }
    if outcome == RecoverOutcome::Lost {
        tracing::warn!(%attempt, %record,
            "lost attempt released; its sandbox is kept for release-sandbox");
    }
    outcome
}

/// What became of the lost attempt's work, for its record, once it may be released. Until
/// then, the hold and its reason: a push that failed is tried again on the next recovery pass.
/// A transient failure is an ordinary hold and no failed pass, so a server that is slower to
/// come back than this machine does not use up the pass limit; any other failure is counted
/// and tried `limit` times. After that the attempt is released without it: its commit stays in the worktree for the slot's owed push to keep.
fn saved_work(
    saved: Result<LostWork>,
    state_dir: &Path,
    attempt: Uuid,
    limit: u32,
    lost: &str,
) -> Result<serde_json::Value, RecoverOutcome> {
    use serde_json::json;
    let e = match saved {
        Ok(LostWork::None) => return Ok(json!({"pushed": false})),
        Ok(LostWork::Pushed { commit, copied }) => {
            return Ok(json!({"pushed": true, "commit": commit, "sandbox_copied": copied}));
        }
        Ok(LostWork::Refused { copied }) => {
            let why = "the attempt no longer holds its task; the commit stays in the worktree";
            return Ok(json!({"pushed": false, "sandbox_copied": copied, "refused": why}));
        }
        Err(e) => bounded_cause(&format!("{e:#}")),
    };
    let transient = SourceFailure::classify(&e) == SourceFailure::Transient;
    if !transient {
        let file = state_dir.join(format!("lost-work-{attempt}.failures"));
        let failed = (std::fs::read_to_string(&file).ok())
            .and_then(|n| n.trim().parse::<u32>().ok())
            .unwrap_or(0)
            .saturating_add(1);
        if let Err(error) = write_private(&file, failed.to_string().as_bytes()) {
            tracing::warn!(%attempt, "failed push of a lost attempt's work not counted: {error:#}");
        }
        if failed >= limit {
            tracing::error!(%attempt, failed, "lost attempt released without its work on its branch: {e}");
            return Ok(json!({"pushed": false, "failed_pushes": failed, "error": e}));
        }
    }
    let why = format!(
        "{}: its work is not on its task branch yet, the push is tried again: {e}; {lost}",
        held_attempt("lost_attempt_work_unpushed", attempt)
    );
    Err(match transient {
        true => RecoverOutcome::Held(why),
        false => RecoverOutcome::RetryHeld(why),
    })
}

fn loss_record(
    attempt: Uuid,
    proof: &aq_protocol::StopProof,
    claim_unreported: bool,
) -> serde_json::Value {
    let mut record = serde_json::json!({"schema_version": 1, "attempt_id": attempt, "proof": proof,
        "salvaged": false, "claim_unreported": claim_unreported,
        "sandbox": "stopped and kept; release it with `aq-worker service release-sandbox`"});
    if claim_unreported {
        record["note"] =
            "a result claim was recorded but never reported: its work is in the archived worktree"
                .into();
    }
    record
}

fn server_outcome(
    response: Result<aq_protocol::LostAttemptReleased>,
    record: &mut serde_json::Value,
    why: &str,
) -> RecoverOutcome {
    match response {
        Ok(r) => {
            (record["reason"], record["charged"]) = (json_of(&r.reason), r.charged.into());
            (record["released"], record["held"]) = (r.released.into(), json_of(&r.held));
            match (r.released, &r.held) {
                (true, _) => RecoverOutcome::Lost,
                (false, held) => RecoverOutcome::Held(format!(
                    "the server failed the lost attempt but holds its task: {}",
                    held.as_deref().unwrap_or("unknown")
                )),
            }
        }
        Err(e) if format!("{e:#}").contains("lost_attempt_released_with_another_proof") => {
            record["released"] = "earlier, with another proof".into();
            RecoverOutcome::Lost
        }
        Err(e) => RecoverOutcome::Held(format!(
            "the server refused the lost-attempt release: {e:#}; {why}"
        )),
    }
}
fn json_of<T: serde::Serialize>(v: &T) -> serde_json::Value {
    serde_json::to_value(v).unwrap_or_default()
}
/// The claimed attempts whose sandboxes the service may destroy: not those that went through
/// the lost path (their sandboxes are kept for the operator).
pub(super) fn destroyable(state_dir: &Path, claimed: Vec<Uuid>) -> Vec<Uuid> {
    claimed
        .into_iter()
        .filter(|a| !preserved_sandbox_record(state_dir, *a).exists())
        .collect()
}
