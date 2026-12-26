//! Wire projection of the local snapshot. Contract: aq-server 62546762,
//! crates/aq-environments/src/worker.rs:179-278 (`Ready`, `valid_checks`).
use super::{Held, PullError, TemplateState};
use serde::Serialize;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum State {
    Pulled,
    Absent,
    Uncertain,
    Failed,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Category {
    BackendFailure,
    Other,
}

#[derive(Debug, Serialize)]
pub(crate) struct WireCheck {
    digest: String,
    state: State,
    error_category: Option<Category>,
    first_seen_ms: i64,
    last_seen_ms: i64,
    repeat_count: i64,
}

pub(super) fn state(state: &TemplateState) -> (State, Option<Category>) {
    match state {
        TemplateState::Pulled => (State::Pulled, None),
        TemplateState::NotPulled { failure } => match failure {
            PullError::Absent(_) => (State::Absent, None),
            PullError::Uncertain(_) => (State::Uncertain, Some(Category::BackendFailure)),
            PullError::Failed(_) => (State::Failed, Some(Category::Other)),
        },
    }
}

pub(super) fn epoch_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_millis()).unwrap_or(i64::MAX).max(1))
        .unwrap_or(1)
}

impl Held {
    pub(crate) fn wire_checks(&self) -> Vec<WireCheck> {
        let records = self.1.lock().unwrap();
        let mut checks = BTreeMap::new();
        for record in records.values() {
            let digest = &record.check.digest;
            // Admission is server supplied, but never let an invalid diagnostic
            // invalidate the existing ready report.
            if !digest.strip_prefix("sha256:").is_some_and(|h| {
                h.len() == 64
                    && h.bytes()
                        .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            }) {
                continue;
            }
            let (state, error_category) = state(&record.check.state);
            // Different admitted references may share a digest. A successful
            // reference is sufficient for the existing ready-set semantics.
            let check = checks.entry(digest.clone()).or_insert_with(|| WireCheck {
                digest: digest.clone(),
                state,
                error_category,
                first_seen_ms: record.first_seen_ms,
                last_seen_ms: record.last_seen_ms,
                repeat_count: record.repeat_count,
            });
            if state == State::Pulled {
                *check = WireCheck {
                    digest: digest.clone(),
                    state,
                    error_category,
                    first_seen_ms: record.first_seen_ms,
                    last_seen_ms: record.last_seen_ms,
                    repeat_count: record.repeat_count,
                };
            }
        }
        // The contract permits an incomplete diagnostic snapshot; ready stays
        // unchanged even when admission exceeds the 256-check wire bound.
        checks.into_values().take(256).collect()
    }
}
