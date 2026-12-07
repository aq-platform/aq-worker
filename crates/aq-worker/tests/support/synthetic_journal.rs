//! Recovery tests' synthetic stopped attempts: no live launch made them, so `State::validate`
//! skips the journals registered here (by boot ID). Every result history check still runs.
use super::*;
use std::sync::Mutex;

static SYNTHETIC: Mutex<BTreeSet<Uuid>> = Mutex::new(BTreeSet::new());
pub(super) fn validate(state: &State) -> Option<Result<()>> {
    SYNTHETIC
        .lock()
        .unwrap()
        .contains(&state.identity.boot_id)
        .then(|| {
            state
                .attempts
                .values()
                .filter_map(|attempt| attempt.result.as_ref())
                .try_for_each(|history| history.validate())
        })
}
impl Journal {
    /// Publishes `attempts` at `revision`; this journal's whole-state checks are skipped from now on.
    pub(crate) fn insert_synthetic(
        &mut self,
        revision: u64,
        attempts: Vec<(Uuid, Attempt)>,
    ) -> Result<()> {
        SYNTHETIC
            .lock()
            .unwrap()
            .insert(self.state.identity.boot_id);
        let mut next = self.next()?;
        next.revision = revision;
        next.attempts.extend(attempts);
        self.persist(next)
    }
}
