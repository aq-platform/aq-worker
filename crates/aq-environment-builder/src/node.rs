//! Spec 0017 §6.5: any node runs the server's admitted environments.
pub(crate) mod ready_report;

use crate::Server;
use crate::client::{Client, Refused};
use aq_session_protocol::ArtifactRef;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::watch;
use tokio::time::Instant;

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct HarnessVersion {
    pub harness: String,
    pub version: String,
}

/// One entry of `GET /v1/worker/environments`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct AdmittedEnvironment {
    pub id: String,
    pub version: String,
    pub digest: String,
    pub image: String,
    pub harnesses: Vec<HarnessVersion>,
    pub warm: Vec<String>,
    pub definition: ArtifactRef,
}

/// The admitted environments this node has pulled, shared by the poll and every launch.
#[derive(Clone, Debug, Default)]
pub struct Held(Arc<Mutex<Vec<Entry>>>, Arc<Mutex<CheckRecords>>);

/// Safe backend diagnostics: no registry response bodies or credentials.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", content = "error", rename_all = "snake_case")]
pub enum PullError {
    Absent(String),
    Uncertain(String),
    Failed(String),
}
impl std::fmt::Display for PullError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Absent(e) | Self::Uncertain(e) | Self::Failed(e) => f.write_str(e),
        }
    }
}
impl std::error::Error for PullError {}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TemplateState {
    Pulled,
    NotPulled { failure: PullError },
}

/// One admitted-template check in the worker-local node snapshot.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct TemplateCheck {
    pub digest: String,
    pub image: String,
    #[serde(flatten)]
    pub state: TemplateState,
}

type CheckRecords = BTreeMap<(String, String), CheckRecord>;

#[derive(Debug)]
struct CheckRecord {
    check: TemplateCheck,
    next_log: Instant,
    first_seen_ms: i64,
    last_seen_ms: i64,
    repeat_count: i64,
}
// One initial warning, then at most two reminders per hour for an identical failure.
const LOG_BACKOFF: Duration = Duration::from_secs(30 * 60);

impl CheckRecord {
    fn update(&mut self, check: TemplateCheck, now: Instant) -> bool {
        self.update_at(check, now, ready_report::epoch_ms())
    }

    fn update_at(&mut self, check: TemplateCheck, now: Instant, observed_ms: i64) -> bool {
        let changed = self.check != check;
        let observed_ms = observed_ms.max(1).max(self.last_seen_ms);
        let state_changed =
            ready_report::state(&self.check.state) != ready_report::state(&check.state);
        if state_changed || self.repeat_count == 0 {
            self.first_seen_ms = observed_ms;
            self.repeat_count = 0;
        }
        self.last_seen_ms = observed_ms;
        self.repeat_count = self.repeat_count.saturating_add(1);
        self.check = check;
        let warn = matches!(self.check.state, TemplateState::NotPulled { .. })
            && (changed || now >= self.next_log);
        if warn {
            self.next_log = now + LOG_BACKOFF;
        }
        warn
    }
}
// Runtime state, not configuration: any two are equal, so a config compares as before.
impl PartialEq for Held {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for Held {}

#[derive(Debug)]
struct Entry {
    environment: AdmittedEnvironment,
    admitted: bool,
    /// One clone per running attempt (its [`Lease`]).
    uses: Arc<()>,
}

/// Keeps an environment held while an attempt runs in it.
#[derive(Debug)]
pub struct Lease {
    _uses: Arc<()>,
}

impl Held {
    fn entries(&self) -> std::sync::MutexGuard<'_, Vec<Entry>> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
    /// The most recent typed checks, including failures that are not launchable.
    pub fn report(&self) -> Vec<TemplateCheck> {
        self.1
            .lock()
            .unwrap()
            .values()
            .map(|r| r.check.clone())
            .collect()
    }
    fn record(&self, environment: &AdmittedEnvironment, state: TemplateState) {
        let check = TemplateCheck {
            digest: environment.digest.clone(),
            image: environment.image.clone(),
            state,
        };
        let now = Instant::now();
        let mut records = self.1.lock().unwrap();
        let record = records
            .entry((environment.digest.clone(), environment.image.clone()))
            .or_insert_with(|| CheckRecord {
                check: check.clone(),
                next_log: now,
                first_seen_ms: 0,
                last_seen_ms: 0,
                repeat_count: 0,
            });
        if record.update(check, now)
            && let TemplateState::NotPulled { failure } = &record.check.state
        {
            tracing::warn!(digest = %environment.digest, image = %environment.image, state = "not_pulled", failure = ?failure,
                "admitted template not pulled: {failure}");
        }
    }
    /// The held environment whose definition an offer names.
    pub fn get(&self, definition: &ArtifactRef) -> Option<AdmittedEnvironment> {
        let entries = self.entries();
        let entry = entries
            .iter()
            .find(|e| e.environment.definition == *definition);
        entry.map(|e| e.environment.clone())
    }
    /// An offer runs in the node's boot environment (`None`) or in one it holds
    /// (its lease); any other is refused, never run in the boot template.
    pub fn select(
        &self,
        boot: &ArtifactRef,
        offered: &ArtifactRef,
    ) -> anyhow::Result<Option<Lease>> {
        if offered == boot {
            return Ok(None);
        }
        let entries = self.entries();
        let entry = entries
            .iter()
            .find(|e| e.environment.definition == *offered);
        let entry = entry.ok_or_else(|| {
            anyhow::anyhow!(
                "this node does not hold environment {}@{}",
                offered.id.as_str(),
                offered.version.as_str()
            )
        })?;
        Ok(Some(Lease {
            _uses: Arc::clone(&entry.uses),
        }))
    }
    /// The pulled admitted set replaces the last one. An environment that left
    /// it stays held while an attempt still runs in it; the others are returned.
    pub fn replace(&self, pulled: Vec<AdmittedEnvironment>) -> Vec<AdmittedEnvironment> {
        let mut entries = self.entries();
        let mut old = std::mem::take(&mut *entries);
        for environment in pulled {
            let kept = old.iter().position(|e| e.environment == environment);
            let uses = kept.map_or_else(Arc::default, |i| old.swap_remove(i).uses);
            entries.push(Entry {
                environment,
                admitted: true,
                uses,
            });
        }
        let mut dropped = Vec::new();
        for mut entry in old {
            if Arc::strong_count(&entry.uses) > 1 {
                entry.admitted = false;
                entries.push(entry);
            } else {
                dropped.push(entry.environment);
            }
        }
        dropped
    }
    fn holds(&self, digest: &str) -> bool {
        self.entries()
            .iter()
            .any(|e| e.environment.digest == digest)
    }
    fn ready(&self) -> Vec<String> {
        let entries = self.entries();
        entries
            .iter()
            .filter(|e| e.admitted)
            .map(|e| e.environment.digest.clone())
            .collect()
    }
}

/// What [`Templates::remove`] did with a template image.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Removal {
    /// Deleted from the daemon, or already absent.
    Removed,
    /// A container (running, stopped or preserved) still uses it: tried again next poll.
    InUse,
    /// One of the node's own templates: never removed.
    Kept,
}

/// The node's sandbox daemon, as the poll uses it.
pub trait Templates {
    /// Pulls an admitted template by digest and proves it is present.
    fn pull(
        &mut self,
        environment: &AdmittedEnvironment,
    ) -> impl Future<Output = anyhow::Result<()>> + Send;
    /// Removes a template no attempt holds, unless a container still uses it.
    fn remove(
        &mut self,
        environment: &AdmittedEnvironment,
    ) -> impl Future<Output = anyhow::Result<Removal>> + Send;
}

/// The poll's operator settings (`service.toml` `[environments]`).
#[derive(Clone, Copy, Debug)]
pub struct Poll {
    pub interval: Duration,
    /// The largest admitted list the node reads.
    pub max_list_bytes: u64,
}

/// Polls the admitted list every `poll.interval` until shutdown: pulls each
/// new digest once, reports what the node holds ready, and removes the images
/// of environments that left the list once nothing uses them.
pub async fn hold(
    server: &Server,
    held: Held,
    poll: Poll,
    mut shutdown: watch::Receiver<bool>,
    mut templates: impl Templates,
) -> anyhow::Result<()> {
    let client = Client::new(server)?;
    let mut retired = Vec::new();
    while !*shutdown.borrow() {
        match refresh(&client, &held, poll, &mut templates, &mut retired).await {
            Err(error @ Refused::Oversized { .. }) => tracing::error!(
                "admitted environments not refreshed: {error}; raise [environments] \
                 max_list_bytes (the list) or max_reply_bytes (the ready reply)"
            ),
            Err(error) => tracing::warn!("admitted environments not refreshed: {error}"),
            Ok(()) => {}
        }
        tokio::select! {
            _ = shutdown.wait_for(|stop| *stop) => break,
            () = tokio::time::sleep(poll.interval) => {}
        }
    }
    Ok(())
}

/// One poll. `retired` carries images that left the list but were still in
/// use, so their removal is tried again.
pub(crate) async fn refresh(
    client: &Client,
    held: &Held,
    poll: Poll,
    templates: &mut impl Templates,
    retired: &mut Vec<AdmittedEnvironment>,
) -> Result<(), Refused> {
    let mut pulled = Vec::new();
    let admitted = client.admitted(poll.max_list_bytes).await?;
    held.1.lock().unwrap().retain(|(digest, image), _| {
        admitted
            .iter()
            .any(|e| e.digest == *digest && e.image == *image)
    });
    for environment in admitted {
        let already_pulled = held.entries().iter().any(|entry| {
            entry.environment.digest == environment.digest
                && entry.environment.image == environment.image
        });
        if !already_pulled && let Err(error) = templates.pull(&environment).await {
            let failure = error
                .downcast_ref::<PullError>()
                .cloned()
                .unwrap_or_else(|| PullError::Failed(format!("{error:#}")));
            held.record(&environment, TemplateState::NotPulled { failure });
            continue;
        }
        held.record(&environment, TemplateState::Pulled);
        pulled.push(environment);
    }
    retired.extend(held.replace(pulled));
    let ready = client.ready(&held.ready(), &held.wire_checks()).await;
    let mut kept = Vec::new();
    for environment in std::mem::take(retired) {
        let (digest, image) = (&environment.digest, &environment.image);
        // Another held entry, or an earlier retired one, may share the image.
        if held.holds(digest)
            || kept
                .iter()
                .any(|e: &AdmittedEnvironment| e.digest == *digest)
        {
            continue;
        }
        match templates.remove(&environment).await {
            Ok(Removal::Removed) => tracing::info!(%digest, %image, "removed template image"),
            Ok(Removal::Kept) => {}
            Ok(Removal::InUse) => kept.push(environment),
            Err(error) => {
                tracing::warn!(%digest, "template image not removed: {error:#}");
                kept.push(environment);
            }
        }
    }
    *retired = kept;
    ready
}

#[cfg(test)]
#[path = "node_tests.rs"]
mod tests;
