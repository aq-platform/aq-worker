//! The slot supervisor: one polling loop per slot, the control poll, handoff
//! markers and the graceful stop.
use crate::{
    EnrollmentFile, KeptPushReport, Layout, LinkError, ServerLink, ServiceConfig,
    config::{AqGitConfig, RetryConfig, STOP_MARGIN},
    enrollment_file::write_private,
    git::AqGit,
};
use anyhow::{Context, Result};
use aq_protocol::{ControlResponse, HandoffReason, WorkerDecline};
use std::{
    collections::HashSet,
    os::unix::fs::{DirBuilderExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::{sync::watch, task::JoinSet};
use uuid::Uuid;

#[derive(Debug, Clone)]
pub struct SlotContext {
    pub slot: u32,
    pub node_id: Uuid,
    pub enrollment: PathBuf,
    pub state_dir: PathBuf,
    /// The session host root (`Layout::host_root`) and aq-git's socket, in the slot's runtime
    /// directory.
    pub host_root: PathBuf,
    pub git_socket: PathBuf,
    /// What is left of the pause after a failed attempt. The backend comes up and reports
    /// (heartbeat, inventory) at once, but asks for no offer until it has passed
    /// (`polling::poll_until_offer`), so a waiting slot never shows an expired report.
    pub hold: Duration,
}
#[derive(Debug, PartialEq, Eq)]
pub enum AttemptOutcome {
    AttemptStopped,
    AttemptParked,
    Held(String),
    Paused,
    ShutdownBeforeAdmission,
}
/// Written into a slot's `current` when its attempt ended on a refusal the server answered.
const SERVER_REFUSED: &str = "server-refused";
/// Written into a slot's `current` by the receiver when the server orders the slot released
/// (`slot_release_v1`), holding the order's operation id: whatever recovery cannot settle is archived, never held or retried.
const SERVER_RELEASED: &str = "server-released";
/// Beside [`SERVER_RELEASED`], `<order>\n<reason>`: a pass that began with that order ended with
/// the slot still held. The receiver reads it to answer the order; an archived slot answers it ok.
const RELEASE_HELD: &str = "server-release-held";
/// The backend's record of a terminal checkpoint kept locally, in `current`.
const TERMINAL_RETENTION_RELEASED: &str = "terminal-retention-released.json";
/// In a slot's `current`: the worker and the server build its failure counts were made under.
const RECOVERY_BUILDS: &str = "recovery-builds";

fn failure_evidence(
    slot: u32,
    reason: &str,
    attempt: Option<Uuid>,
    archive: Option<Uuid>,
) -> aq_machine_load::slot_availability::RecoveryIncident {
    let (_, details) = reason.split_once(": ").unwrap_or((reason, reason));
    let (named, details) = details
        .strip_prefix("attempt ")
        .and_then(|text| text.split_once(": "))
        .and_then(|(id, rest)| Some((id.parse::<Uuid>().ok()?, rest)))
        .map_or((None, details), |(id, rest)| (Some(id), rest));
    aq_machine_load::slot_availability::RecoveryIncident {
        slot,
        attempt_id: named.filter(|id| !id.is_nil()).or(attempt),
        archive_id: archive,
        code: aq_machine_load::slot_availability::public_code(reason).into(),
        cause: details
            .chars()
            .filter(|c| !c.is_control())
            .take(512)
            .collect(),
    }
}
const PREPARE_UNKNOWN: &str = "prepare_disposition_unknown";
/// Default failed recoveries in a row before a slot records a hold (AQ a3e62332). Recovery
/// errors used to be retried with back-off for as long as the service ran, so an error a
/// retry cannot change (a refused push or report, a partial copy-back) kept the slot in
/// `recovery_retry` for good with no reason recorded. At the back-off defaults (30 s, doubling
/// to 300 s) the bound is reached after about 12 minutes.
pub const RECOVERY_RETRY_BOUND: u32 = 6;
/// The hold code of a slot whose recovery reached the configured pass limit:
/// `recovery_exhausted: attempt <id>: <bounded cause>`. Like every hold it keeps the slot's
/// state and the attempt's sandbox (nothing is archived or released) and is rechecked on the
/// held slot's passes, which free the slot once recovery succeeds.
pub const RECOVERY_EXHAUSTED: &str = "recovery_exhausted";
/// The attempt a failed recovery concerns, attached by the backend as error context so the
/// bounded hold names it as every other hold does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RecoveringAttempt(pub Uuid);
impl std::fmt::Display for RecoveringAttempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "recovery of attempt {}", self.0)
    }
}
/// The hold reason after `failures` failed recoveries ending in `e`: one printable line.
fn exhausted_reason(e: &anyhow::Error, failures: u32) -> String {
    const CAUSE_BOUND: usize = 240;
    let attempt = (e.downcast_ref::<RecoveringAttempt>()).map(|a| format!("attempt {}: ", a.0));
    let cause: String = format!("{e:#}")
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(CAUSE_BOUND)
        .collect();
    format!(
        "{RECOVERY_EXHAUSTED}: {}{failures} recoveries failed, the last: {cause}",
        attempt.unwrap_or_default()
    )
}
/// One printable hold reason for an unconfirmed source-retention failure, naming the attempt
/// when known (`result_source_retention_failed: attempt <id>: <bounded cause>`).
fn retention_failure_reason(attempt: Uuid, cause: &str) -> String {
    const CAUSE_BOUND: usize = 240;
    let bounded: String = cause
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(CAUSE_BOUND)
        .collect();
    if attempt.is_nil() {
        format!("result_source_retention_failed: {bounded}")
    } else {
        format!("result_source_retention_failed: attempt {attempt}: {bounded}")
    }
}
fn hold_log_key(reason: &str) -> (&str, &str) {
    if reason.starts_with(RECOVERY_EXHAUSTED)
        && let Some((_, cause)) = reason.split_once(" recoveries failed, the last: ")
    {
        return (RECOVERY_EXHAUSTED, cause);
    }
    ("", reason)
}
/// Admission retries ended without attempting a harness launch.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdmissionRaceExhausted {
    pub attempt: Uuid,
}
impl std::fmt::Display for AdmissionRaceExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("admission_race_exhausted")
    }
}
impl std::error::Error for AdmissionRaceExhausted {}
/// Attached by the backend to the error of an attempt that failed before its launch: the slot
/// declines it at once with the error's text, so the server closes it now, not at its deadline.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LaunchFailure {
    pub attempt: Uuid,
    pub stage: &'static str,
}
impl std::fmt::Display for LaunchFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "attempt {} failed at {}", self.attempt, self.stage)
    }
}
impl LaunchFailure {
    /// The decline of the failure `e` carries, if any; its text leaves out this context.
    pub fn decline(e: &anyhow::Error) -> Option<WorkerDecline> {
        if let Some(race) = e.downcast_ref::<AdmissionRaceExhausted>() {
            return Some(WorkerDecline::new(
                race.attempt,
                "admission_race_exhausted",
                &format!("{e:#}"),
            ));
        }
        let failure = e.downcast_ref::<Self>()?;
        let marker = failure.to_string();
        let text = (e.chain().map(ToString::to_string))
            .filter(|c| *c != marker)
            .collect::<Vec<_>>()
            .join(": ");
        Some(WorkerDecline::new(failure.attempt, failure.stage, &text))
    }
}
#[derive(Debug, PartialEq, Eq)]
pub enum RecoverOutcome {
    Clean,
    Reported,
    Salvaged,
<<<<<<< HEAD
    Parked,
    /// Its host was lost: the server failed it and retries the task (D2 ruling C). Its unsaved
    /// work was not salvaged; its sandbox is kept for `release-sandbox`. The slot is free.
=======
    /// Its host was lost: the server failed it and retries the task (D2 ruling C). Its work
    /// was pushed to its task branch first, when it could be; its sandbox is kept for
    /// `release-sandbox`. The slot is free.
>>>>>>> refs/remotes/central/main
    Lost,
    /// Server-confirmed custody, ready to move the whole stopped generation.
    TerminalRetained {
        attempt: Uuid,
        generation: u64,
        managed: Option<crate::ManagedCheckout>,
    },
    Held(String),
    /// The configured recovery budget was exhausted. Keep the checkout for reconciliation.
    Exhausted(String),
    /// Source retention is held while a transient error is retried with fault backoff.
    RetryHeld(String),
    /// AQ confirmed release of the stopped attempt. Archive even if sandbox cleanup fails.
    Released,
}

enum Settlement {
    Ready,
    Held,
    RetryHeld,
    Archived,
    /// Recovery ended, but its source retention is not confirmed yet: retried like `RetryHeld`,
    /// and a hold once `recovery_pass_limit` passes ended so.
    Unconfirmed(String),
}
/// Where [`SlotBackend::keep_owed`] kept an owed push's commit: `reference` in the node
/// repository.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeptPush {
    pub reference: String,
    pub commit: String,
}
#[async_trait::async_trait]
pub trait SlotBackend: Send + Sync + 'static {
    /// Runs independently of slot recovery, including when all slots are held.
    async fn node_control(&self, _ctx: SlotContext, _reply: &ControlResponse) -> Result<()> {
        Ok(())
    }

    /// Resolves when the node has room for one more queued attempt (at once by default). The
    /// slot waits on it before it creates a state directory or starts aq-git for an attempt.
    async fn ready(&self, _node_id: Uuid) {}
    async fn run_attempt(
        &self,
        ctx: SlotContext,
        shutdown: watch::Receiver<bool>,
        pause: watch::Receiver<bool>,
    ) -> Result<AttemptOutcome>;
    async fn recover(&self, ctx: SlotContext) -> Result<RecoverOutcome>;
    /// Whether the sandbox runtime (the Docker or Podman socket) answers. A held slot polls it
    /// on each supervision pass and recovers again when it answers after it did not. A backend
    /// without a runtime always answers.
    async fn runtime_available(&self, _ctx: &SlotContext) -> bool {
        true
    }
    /// Whether an agent's host of this slot still runs. No failure count and no hold limit
    /// archives the slot while it does.
    fn host_alive(&self, _ctx: &SlotContext) -> bool {
        false
    }
    fn retained_attempts(&self, ctx: &SlotContext) -> Result<Vec<Uuid>>;
    /// All attempts must be stopped, settled and source-retained before sealing an archive.
    /// None means unknown custody and prevents pressure reclamation.
    fn reclamation_receipts(
        &self,
        _ctx: &SlotContext,
    ) -> Result<Option<Vec<crate::disk::RetainedSource>>> {
        Ok(None)
    }
    /// Returns an attempt in `ctx.state_dir` whose source retention receipt (or result report
    /// custody) is still unconfirmed. While this returns `Some(_)` or `Err(_)`, the supervisor
    /// must neither archive `current` nor remove the slot from the held report (except on
    /// explicit server release, lost-attempt settlement, or confirmed terminal detachment,
    /// subject to the claimed worktree custody check below).
    fn unconfirmed_retention(&self, _ctx: &SlotContext) -> Result<Option<Uuid>> {
        Ok(None)
    }
    /// A claimed worktree whose source receipt is pending. A release disposition
    /// alone cannot allow this checkout to be archived or pruned.
    fn unconfirmed_worktree_claim(&self, _ctx: &SlotContext) -> Result<Option<Uuid>> {
        Ok(None)
    }
    /// An attempt in `ctx.state_dir` whose stopped work still owes its task branch a source
    /// push: committed (or claimed, copied-back) work in its worktree that is neither on its
    /// task ref nor durably retained by its result. While this returns `Some(_)` or `Err(_)`
    /// the supervisor never archives `current`, whatever released the slot (aq-server
    /// dd06277d: a slot freed before the checkpoint discarded finished work).
    async fn owed_push(&self, _ctx: &SlotContext) -> Result<Option<Uuid>> {
        Ok(None)
    }
    /// Settles `attempt`'s owed push: commits the claimed work if needed and pushes the
    /// worktree's HEAD to the task ref under the attempt's lease. Never forces.
    async fn push_owed(&self, _ctx: &SlotContext, _attempt: Uuid) -> Result<()> {
        Ok(())
    }
    /// The build of this worker. A new one starts the slot's failure counts again.
    fn build(&self) -> &str {
        ""
    }
    /// Whether `attempt`'s failed owed push (`error`) is final: the server refused it because
    /// the attempt no longer holds its task (superseded or settled), as a typed refusal the
    /// server confirms (aq-worker e6f06260). Not asked once the server released the slot.
    /// A network error, timeout, 5xx or any other failure is never final: it is retried.
    async fn owed_push_final(
        &self,
        _ctx: &SlotContext,
        _attempt: Uuid,
        _error: &anyhow::Error,
    ) -> bool {
        false
    }
    /// Ends an owed push that cannot land without a push: keeps the unpushed commit durably
    /// (`refs/aq-kept/<attempt>` in the node repository) and says where. After it,
    /// [`SlotBackend::owed_push`] no longer names `attempt`.
    async fn keep_owed(&self, _ctx: &SlotContext, attempt: Uuid) -> Result<KeptPush> {
        anyhow::bail!("no local custody for the unpushed work of attempt {attempt}")
    }
    /// Destroys the leftover stopped sandboxes of the slot's claimed attempts (their work is in
    /// the worktree): the driver can be killed between its claim and the node's destroy.
    async fn release_claimed(&self, ctx: SlotContext) -> Result<usize>;
}
#[async_trait::async_trait]
pub trait ControlSource: Send + Sync + 'static {
    async fn control(&self) -> Result<ControlResponse>;
    /// Declines an attempt of `slot` that failed before launch, under that slot's credential.
    async fn decline(&self, slot: u32, decline: &WorkerDecline) -> Result<()>;
    /// Reports a commit of `slot` kept on this node, under that slot's credential.
    async fn kept_push(&self, _slot: u32, _report: &KeptPushReport) -> Result<()> {
        Ok(())
    }
    /// The server build of the last control reply, once known.
    fn server_build(&self) -> Option<String> {
        None
    }
    /// Spec 0022: the harness bundle report the next control request carries.
    fn report_harnesses(&self, _report: Vec<aq_protocol::HarnessBundleStatus>) {}
}
/// The machine's control poll, under slot 1's credential (the server groups the slots by
/// machine key).
pub struct MachineLink {
    primary: Arc<ServerLink>,
    enrollments: Vec<PathBuf>,
    single_node: bool,
}
impl MachineLink {
    pub fn new(primary: Arc<ServerLink>, layout: &Layout, slots: u32) -> Self {
        let enrollments = (1..=slots).map(|s| layout.slot_enrollment(s)).collect();
        Self {
            primary,
            enrollments,
            single_node: layout.node.is_some(),
        }
    }
    /// The link of `slot`'s node, from its enrollment file.
    pub fn slot(&self, slot: u32) -> Result<ServerLink> {
        let path = (slot.checked_sub(1))
            .and_then(|i| self.enrollments.get(i as usize))
            .with_context(|| format!("no slot {slot}"))?;
        ServerLink::from_enrollment(&EnrollmentFile::load(path)?)
    }
}
#[async_trait::async_trait]
impl ControlSource for MachineLink {
    async fn control(&self) -> Result<ControlResponse> {
        self.primary.control().await
    }
    async fn decline(&self, slot: u32, decline: &WorkerDecline) -> Result<()> {
        let reply = if slot == 1 || self.single_node {
            self.primary.decline(decline).await
        } else {
            self.slot(slot)?.decline(decline).await
        }?;
        tracing::info!(slot, attempt_id = %decline.attempt_id, %reply, "launch failure declined");
        Ok(())
    }
    async fn kept_push(&self, slot: u32, report: &KeptPushReport) -> Result<()> {
        if slot == 1 || self.single_node {
            self.primary.kept_push(report).await
        } else {
            self.slot(slot)?.kept_push(report).await
        }
    }
    fn server_build(&self) -> Option<String> {
        self.primary.server_build()
    }
    fn report_harnesses(&self, report: Vec<aq_protocol::HarnessBundleStatus>) {
        self.primary.set_harness_report(report);
    }
}
#[async_trait::async_trait]
pub trait GitFactory: Send + Sync {
    async fn start(&self, state_dir: &Path, socket: &Path) -> Result<Box<dyn GitChild>>;
}
#[async_trait::async_trait]
pub trait GitChild: Send + Sync {
    async fn stop(self: Box<Self>) -> Result<()>;
}
/// Starts the real aq-git child.
pub struct AqGitFactory(pub AqGitConfig);
#[async_trait::async_trait]
impl GitFactory for AqGitFactory {
    async fn start(&self, state_dir: &Path, socket: &Path) -> Result<Box<dyn GitChild>> {
        Ok(Box::new(AqGit::start(&self.0, state_dir, socket).await?))
    }
}
#[async_trait::async_trait]
impl GitChild for AqGit {
    async fn stop(self: Box<Self>) -> Result<()> {
        AqGit::stop(*self).await
    }
}

pub const CONTROL_INTERVAL: Duration = Duration::from_secs(5);
pub const BACKOFF_START: Duration = Duration::from_secs(30);
pub const BACKOFF_MAX: Duration = Duration::from_secs(300);
const REVOKED_INTERVAL: Duration = Duration::from_secs(60);
/// How long a stop waits for the slots to end after it told them to (inside systemd's stop
/// margin). Running agents are not waited for: their hosts outlive the service.
const FORCE_WAIT: Duration = Duration::from_secs(20);
const _: () = assert!(FORCE_WAIT.as_secs() < STOP_MARGIN.as_secs());
pub use handoff::{mark_handoff, recorded_handoff};

/// Why polling is paused; slots poll only while no flag is set.
const REVOKED: usize = 0;
const STOPPING: usize = 1;
/// Set from the start until the first successful control reply, whatever it carries: no slot
/// polls for work before the server has answered this machine once.
const AWAITING_FIRST_CONTROL_REPLY: usize = 2;
struct Pause {
    tx: watch::Sender<bool>,
    flags: Mutex<[bool; 3]>,
}
impl Pause {
    /// Notifies the slots only when the combined value changes: every notification wakes a
    /// slot's idle wait, which then polls again at once.
    fn set(&self, which: usize, on: bool) {
        let mut flags = self.flags.lock().unwrap();
        flags[which] = on;
        let paused = flags.iter().any(|f| *f);
        self.tx
            .send_if_modified(|v| std::mem::replace(v, paused) != paused);
    }
}
#[derive(Default)]
struct ControlState {
    unauthorized: u32,
    revoked: bool,
    /// Consecutive refusals by an edge in front of AQ (Cloudflare Access).
    edge: u32,
}
impl ControlState {
    fn interval(&self) -> Duration {
        if self.revoked {
            REVOKED_INTERVAL
        } else if self.edge > 0 {
            (CONTROL_INTERVAL * 2u32.saturating_pow(self.edge.min(16))).min(BACKOFF_MAX)
        } else {
            CONTROL_INTERVAL
        }
    }
}

pub struct Supervisor<B: SlotBackend, C: ControlSource> {
    config: ServiceConfig,
    layout: Layout,
    backend: Arc<B>,
    control: Arc<C>,
    git: Arc<dyn GitFactory>,
    retiring: bool,
    recovery_slots: Arc<Mutex<aq_machine_load::slot_availability::SlotHistory>>,
    /// Spec 0022: the node's harness bundles; `run` opens them under the state root when unset.
    #[cfg(feature = "provider_records")]
    bundles: Option<crate::harness_bundles::NodeBundles>,
}
struct Shared<B: SlotBackend, C: ControlSource> {
    sup: Supervisor<B, C>,
    pause: Pause,
    stopping: watch::Sender<bool>,
    force: watch::Sender<bool>,
    /// Slots inside `attempt` (their `current` belongs to a live attempt).
    active: Mutex<HashSet<u32>>,
    target: watch::Sender<u32>,
    /// Failed recovery passes before a hold: `[retry].recovery_pass_limit` until a control
    /// reply carries the server's Setting (`limits.recovery_pass_limit`).
    recovery_pass_limit: std::sync::atomic::AtomicU32,
}
impl<B: SlotBackend, C: ControlSource> Supervisor<B, C> {
    pub fn new(
        config: ServiceConfig,
        layout: Layout,
        backend: Arc<B>,
        control: Arc<C>,
        git: Arc<dyn GitFactory>,
    ) -> Self {
        Self {
            config,
            layout,
            backend,
            control,
            git,
            retiring: false,
            recovery_slots: Default::default(),
            #[cfg(feature = "provider_records")]
            bundles: None,
        }
    }
    /// Shares this node's bundles and template advertisements with its slot backend.
    #[cfg(feature = "provider_records")]
    pub fn with_harness_bundles(mut self, bundles: crate::harness_bundles::NodeBundles) -> Self {
        self.bundles = Some(bundles);
        self
    }
    #[cfg(feature = "provider_records")]
    fn harness_bundles(&self) -> Option<&Arc<crate::harness_bundles::HarnessBundles>> {
        self.bundles.as_ref()?.0.as_ref()
    }
    pub fn with_slot_history(
        mut self,
        history: Arc<Mutex<aq_machine_load::slot_availability::SlotHistory>>,
    ) -> Self {
        self.recovery_slots = history;
        self
    }
    /// Retire an explicitly removed node: recover its own attempts and admit nothing new.
    pub fn retiring(mut self, retiring: bool) -> Self {
        self.retiring = retiring;
        self
    }
    /// Supervises every slot until `shutdown`. It returns only then: a slot that cannot run
    /// (held, or no enrollment) never ends the service, which would restart it in a loop.
    #[cfg_attr(not(feature = "provider_records"), allow(unused_mut))]
    pub async fn run(mut self, mut shutdown: watch::Receiver<bool>) -> Result<()> {
        #[cfg(feature = "provider_records")]
        if self.bundles.is_none() {
            let state_root = &self.layout.state_root;
            self.bundles = Some(crate::harness_bundles::NodeBundles::open(state_root));
        }
        let initial = if self.layout.node.is_some() {
            1
        } else {
            self.config.nodes
        };
        let shared = Arc::new(Shared {
            pause: Pause {
                tx: watch::channel(true).0,
                flags: Mutex::new([false, false, true]),
            },
            stopping: watch::channel(false).0,
            force: watch::channel(false).0,
            active: Mutex::default(),
            target: watch::channel(if self.retiring { 0 } else { initial }).0,
            recovery_pass_limit: self.config.retry.recovery_pass_limit.into(),
            sup: self,
        });
        let control_task = tokio::spawn(shared.clone().control_loop());
        let mut loops = shared.supervise_slots(initial, &mut shutdown).await;
        shared.stop_slots(&mut loops).await;
        control_task.abort();
        Ok(())
    }
}
impl<B: SlotBackend, C: ControlSource> Shared<B, C> {
    async fn supervise_slots(
        self: &Arc<Self>,
        initial: u32,
        shutdown: &mut watch::Receiver<bool>,
    ) -> JoinSet<(u32, bool)> {
        let mut loops = JoinSet::new();
        let mut spawned = HashSet::new();
        let mut target = self.target.subscribe();
        let mut initial_slots = self.sup.layout.existing_slots();
        initial_slots.extend(1..=initial);
        self.spawn_slots(initial_slots, &mut spawned, &mut loops);
        loop {
            tokio::select! {
                () = signalled(shutdown) => break,
                _ = target.changed() => {
                    self.spawn_slots(1..=*target.borrow_and_update(), &mut spawned, &mut loops);
                }
                Some(outcome) = loops.join_next(), if !loops.is_empty() => {
                    // Completed retired loops can be recreated by a later increase.
                    if self.sup.retiring && loops.is_empty() { break; }
                    self.respawn_retired(outcome, &mut spawned, &mut loops);
                }
            }
        }
        loops
    }

    fn respawn_retired(
        self: &Arc<Self>,
        outcome: Result<(u32, bool), tokio::task::JoinError>,
        spawned: &mut HashSet<u32>,
        loops: &mut JoinSet<(u32, bool)>,
    ) {
        if let Ok((slot, retired)) = outcome
            && retired
        {
            spawned.remove(&slot);
            if slot <= *self.target.borrow() {
                self.spawn_slot(slot, spawned, loops);
            }
        }
    }

    fn spawn_slots(
        self: &Arc<Self>,
        slots: impl IntoIterator<Item = u32>,
        spawned: &mut HashSet<u32>,
        loops: &mut JoinSet<(u32, bool)>,
    ) {
        for slot in slots {
            self.spawn_slot(slot, spawned, loops);
        }
    }

    fn spawn_slot(
        self: &Arc<Self>,
        slot: u32,
        spawned: &mut HashSet<u32>,
        loops: &mut JoinSet<(u32, bool)>,
    ) {
        if spawned.insert(slot) {
            let shared = self.clone();
            loops.spawn(async move { (slot, shared.slot_loop(slot).await) });
        }
    }

    /// Stops polling and tells every slot to end at once. A slot whose agent runs leaves its
    /// host running and its state in `current`; the next start re-adopts it (P18).
    async fn stop_slots(&self, loops: &mut JoinSet<(u32, bool)>) {
        self.stopping.send_replace(true);
        self.pause.set(STOPPING, true);
        self.force.send_replace(true);
        if tokio::time::timeout(FORCE_WAIT, drain(loops))
            .await
            .is_err()
        {
            tracing::error!("slots did not stop after the service stop");
        }
    }
}

/// A held slot's supervision passes, one per `CONTROL_INTERVAL`. Held slots used to wait for
/// the owner's record alone, so a sandbox lost while the worker ran (a Docker restart) held
/// its slot until a service restart ran recovery. Each pass now says whether recovery should
/// run again: when the sandbox runtime answers after it did not, and every
/// `HELD_RECHECK_PASSES` passes while it answers (a sandbox gone, a harness dead).
pub(super) struct HeldWatch {
    passes: u32,
    available: bool,
}
/// A recheck every minute: recovery starts the slot's aq-git and reads its journal.
const HELD_RECHECK_PASSES: u32 = 12;
impl HeldWatch {
    pub(super) fn new(available: bool) -> Self {
        Self {
            passes: 0,
            available,
        }
    }
    /// One pass, given whether the runtime answers now: true when recovery is due.
    pub(super) fn pass(&mut self, available: bool) -> bool {
        let reconnected = available && !self.available;
        self.available = available;
        self.passes += 1;
        if reconnected || (available && self.passes >= HELD_RECHECK_PASSES) {
            self.passes = 0;
            return true;
        }
        false
    }
}

/// Waits for a recorded handoff, a server release, or the next recovery pass (true),
/// or for the service to stop (false). Transfer retries use the fault backoff timer.
/// The release order the last pass already saw (`seen`) does not end the wait again, or it would
/// cut every backoff to one interval.
async fn await_recheck<B: SlotBackend>(
    recorded: &Path,
    watch: &mut HeldWatch,
    (backend, ctx): (&B, &SlotContext),
    stopping: &mut watch::Receiver<bool>,
    retry_delay: Option<Duration>,
    hold_deadline: Option<tokio::time::Instant>,
    seen: Option<&str>,
) -> bool {
    let retry = async {
        match retry_delay {
            Some(delay) => tokio::time::sleep(delay).await,
            None => std::future::pending().await,
        }
    };
    let hold_limit = async {
        match hold_deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => std::future::pending().await,
        }
    };
    tokio::pin!(retry, hold_limit);
    loop {
        tokio::select! {
            _ = stopping.wait_for(|v| *v) => return false,
            () = &mut retry => return true,
            () = &mut hold_limit => return true,
            () = tokio::time::sleep(CONTROL_INTERVAL) => {}
        }
        if std::fs::remove_file(recorded).is_ok()
            || release_order(&ctx.state_dir).is_some_and(|order| Some(order.as_str()) != seen)
            || (retry_delay.is_none() && watch.pass(backend.runtime_available(ctx).await))
        {
            return true;
        }
    }
}

/// The server's release order in a slot's `current`: its operation id.
fn release_order(current: &Path) -> Option<String> {
    std::fs::read_to_string(current.join(SERVER_RELEASED)).ok()
}

async fn signalled(rx: &mut watch::Receiver<bool>) {
    if rx.wait_for(|v| *v).await.is_err() {
        std::future::pending::<()>().await;
    }
}
/// Waits for every slot loop; cancel-safe, so it can be raced and called again.
async fn drain<T: 'static>(loops: &mut JoinSet<T>) {
    while loops.join_next().await.is_some() {}
}
/// Waits `backoff` (false when the service stops first), then doubles it up to `max`.
async fn back_off(
    stopping: &mut watch::Receiver<bool>,
    backoff: &mut Duration,
    max: Duration,
) -> bool {
    wait(stopping, advance_backoff(backoff, max)).await
}
fn advance_backoff(backoff: &mut Duration, max: Duration) -> Duration {
    let next = (*backoff * 2).min(max);
    std::mem::replace(backoff, next)
}
/// Waits `time`; false when the service stops first.
async fn wait(stopping: &mut watch::Receiver<bool>, time: Duration) -> bool {
    tokio::select! {
        () = tokio::time::sleep(time) => true,
        _ = stopping.wait_for(|v| *v) => false,
    }
}

/// Why an attempt failed, read from its error text (the backend's errors cross the
/// `SlotBackend` boundary as text; `SERVER_REFUSED` is found the same way). It decides how long
/// the slot pauses before it asks for another offer (`RetryConfig`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FailureKind {
    /// The server answered with a refusal (409, another 4xx) or 503: nothing is wrong here.
    Refused,
    /// One offer could not be prepared (its source, a local aq-git refusal): another may work.
    Offer,
    /// The server was not reached.
    Unreachable,
    /// Everything else, which includes this machine's own faults (sandbox, disk, a refused
    /// credential): the long back-off.
    Fault,
}
impl FailureKind {
    pub fn of(error: &str) -> Self {
        for (kind, patterns) in [
            (
                Self::Fault,
                ["endpoint returned 401", "endpoint returned 403"],
            ),
            (
                Self::Refused,
                ["endpoint returned 4", "endpoint returned 503"],
            ),
            (Self::Offer, ["aq-git refused", "native source"]),
            (
                Self::Unreachable,
                ["transport failed", "error sending request"],
            ),
        ] {
            if patterns.iter().any(|pattern| error.contains(pattern)) {
                return kind;
            }
        }
        Self::Fault
    }
}
/// A slot's run of failed attempts since its last finished one.
struct Failures {
    last: Option<FailureKind>,
    /// How often `last` came in a row after its first time.
    repeats: u32,
    /// The next long back-off; also the wait after a failed recovery.
    fault: Duration,
}
impl Failures {
    fn new(retry: &RetryConfig) -> Self {
        Self {
            last: None,
            repeats: 0,
            fault: Duration::from_millis(retry.fault_backoff_start_ms),
        }
    }
    /// The pause after a failure of `kind`. A fault doubles from its start to its ceiling
    /// until an attempt finishes. Any other kind is the short pause, doubled for each
    /// repeat of the same kind up to the low ceiling.
    fn pause(&mut self, kind: FailureKind, retry: &RetryConfig) -> Duration {
        self.repeats = match self.last.replace(kind) {
            Some(last) if last == kind => self.repeats + 1,
            _ => 0,
        };
        if kind == FailureKind::Fault {
            return advance_backoff(
                &mut self.fault,
                Duration::from_millis(retry.fault_backoff_max_ms),
            );
        }
        let pause = retry
            .offer_pause_ms
            .saturating_mul(1 << self.repeats.min(20));
        Duration::from_millis(pause.min(retry.offer_pause_max_ms))
    }
}

impl<B: SlotBackend, C: ControlSource> Shared<B, C> {
    fn recovery_pass_limit(&self) -> u32 {
        self.recovery_pass_limit
            .load(std::sync::atomic::Ordering::Relaxed)
    }
    fn ctx(&self, slot: u32, node_id: Uuid, state_dir: PathBuf) -> SlotContext {
        let layout = &self.sup.layout;
        SlotContext {
            slot,
            node_id,
            enrollment: layout.slot_enrollment(slot),
            state_dir,
            host_root: layout.host_root(slot),
            git_socket: layout.git_socket(slot),
            hold: Duration::ZERO,
        }
    }
    /// Prefer typed context and current journal identity to an earlier held report.
    fn known_attempt(&self, ctx: &SlotContext, error: Option<&anyhow::Error>) -> Uuid {
        error
            .and_then(|e| e.downcast_ref::<RecoveringAttempt>().map(|a| a.0))
            .filter(|id| !id.is_nil())
            .or_else(|| {
                self.sup
                    .backend
                    .retained_attempts(ctx)
                    .ok()
                    .and_then(|ids| match ids.as_slice() {
                        [id] if !id.is_nil() => Some(*id),
                        _ => None,
                    })
            })
            .or_else(|| {
                self.sup.layout.held_reason(ctx.slot).and_then(|why| {
                    why.split_once(": attempt ")
                        .and_then(|(_, rest)| rest.split_whitespace().next())
                        .and_then(|id| Uuid::parse_str(id.trim_end_matches(':')).ok())
                })
            })
            .unwrap_or_else(Uuid::nil)
    }
    fn archive(&self, ctx: &SlotContext) {
        let empty = self
            .sup
            .backend
            .retained_attempts(ctx)
            .map(|a| a.is_empty())
            .unwrap_or_else(|e| {
                tracing::warn!(slot = ctx.slot, "{e:#}");
                false
            });
        let receipts = self.sup.backend.reclamation_receipts(ctx).ok().flatten();
        let l = &self.sup.layout;
        if let Err(e) = l.archive_current(ctx.slot, empty).and_then(|archive| {
            if let (Some(path), Some(receipts)) = (archive, receipts) {
                crate::disk::seal_archive(&path, &receipts)?;
            }
            l.prune_empty(ctx.slot)
        }) {
            tracing::warn!(slot = ctx.slot, "archive failed: {e:#}");
        }
        // Off the slot's path: the first pass over a long-unpruned state root reads a lot.
        let (l, kept) = (l.clone(), self.sup.config.kept.clone());
        tokio::task::spawn_blocking(move || match l.prune_kept(kept.max_age_days, kept.max_mb) {
            Ok(0) => {}
            Ok(removed) => tracing::info!(removed, "old slot archives deleted"),
            Err(e) => tracing::warn!("slot archives not pruned: {e:#}"),
        });
    }
    /// Recovers or archives what the last attempt left in `current`. Recovery can be
    /// held for the owner (its reason is recorded for `service status`); an error is retried
    /// by the caller with backoff.
    async fn settle(&self, slot: u32, node_id: Uuid) -> Result<Settlement> {
        let layout = &self.sup.layout;
        layout.resume_terminal_detach(slot)?;
        let restored = layout.restore_requested_recovery(slot)?;
        if restored {
            self.sup.recovery_slots.lock().unwrap().clear_archive(slot);
            self.observe_archived_recovery(slot);
        }
        let current = layout.current(slot);
        let ctx = self.ctx(slot, node_id, current.clone());
        let has_journal = current.join("journal").exists();
        if current.exists() {
            self.restart_counts_of_new_build(&ctx);
        }
        if has_journal {
            match self.settle_journal(&ctx).await? {
                Settlement::Ready => {}
                Settlement::Archived => return Ok(Settlement::Ready),
                held => return Ok(held),
            }
        }
        if current.exists() {
            // Whatever released the slot (a settled journal, the server's order, a release
            // recovery found, a lost attempt), never before an owed push landed or was kept.
            if let Some(held) = self.settle_owed_push(&ctx).await {
                return Ok(if matches!(held, Settlement::Archived) {
                    Settlement::Ready
                } else {
                    held
                });
            }
            self.queue_kept(&ctx);
            self.archive(&ctx);
        }
        let _ = layout.prune_empty(slot);
        let _ = std::fs::remove_file(layout.slot_held(slot));
        self.send_kept(slot).await;
        Ok(Settlement::Ready)
    }
    /// The failure counts in `current` start again when the worker or the server build changes:
    /// the cause may be fixed. A server build not known yet changes nothing.
    fn restart_counts_of_new_build(&self, ctx: &SlotContext) {
        let file = ctx.state_dir.join(RECOVERY_BUILDS);
        let saved = std::fs::read_to_string(&file).unwrap_or_default();
        let (_, known) = saved.split_once('\n').unwrap_or_default();
        let server = (self.sup.control.server_build()).unwrap_or_else(|| known.to_owned());
        let builds = format!("{}\n{server}", self.sup.backend.build());
        if builds == saved {
            return;
        }
        let restarted = || -> Result<()> {
            for entry in std::fs::read_dir(&ctx.state_dir)? {
                let path = entry?.path();
                if path.extension().is_some_and(|e| e == "failures") {
                    tracing::info!(slot = ctx.slot, file = %path.display(), "new build; failure count starts again");
                    std::fs::remove_file(&path)?;
                }
            }
            write_private(&file, builds.as_bytes())
        };
        if let Err(e) = restarted() {
            tracing::warn!(slot = ctx.slot, "failure counts not restarted: {e:#}");
        }
    }
    async fn settle_journal(&self, ctx: &SlotContext) -> Result<Settlement> {
        let slot = ctx.slot;
        let layout = &self.sup.layout;
        let current = &ctx.state_dir;
        let recovered = self.recover(ctx).await;
        // A server release ends lifecycle recovery. `settle_owed_push` then pushes or keeps
        // the work, a claimed worktree's included.
        let released = current.join(SERVER_RELEASED).exists()
            || matches!(recovered, Ok(RecoverOutcome::Released));
        let recovered = match recovered {
            Ok(
                RecoverOutcome::Held(why)
                | RecoverOutcome::RetryHeld(why)
                | RecoverOutcome::Exhausted(why),
            ) if released => {
                tracing::warn!(
                    slot,
                    "the server released this slot while recovery was held: {why}"
                );
                Ok(RecoverOutcome::Clean)
            }
            Err(e) if released => {
                tracing::warn!(
                    slot,
                    "the server released this slot while recovery was retrying: {e:#}"
                );
                Ok(RecoverOutcome::Clean)
            }
            other => other,
        };
        // A Prepare the server answered with a refusal has a known disposition: no grant.
        // Without this the slot was held for good after one refused Prepare.
        let refused = current.join(SERVER_REFUSED).exists();
        let recovered = match recovered? {
            RecoverOutcome::Held(why) if refused && why.starts_with(PREPARE_UNKNOWN) => {
                tracing::warn!(
                    slot,
                    "the server refused this attempt's Prepare; archived, slot released"
                );
                RecoverOutcome::Clean
            }
            other => other,
        };
<<<<<<< HEAD
        match recovered {
            RecoverOutcome::Parked => return Ok(true),
            RecoverOutcome::Held(why) => {
                self.mark_held(slot, &why);
                return Ok(false);
=======
        match &recovered {
            RecoverOutcome::Exhausted(why) => {
                self.archive_reconciliation(ctx, why)?;
                return Ok(Settlement::Archived);
>>>>>>> refs/remotes/central/main
            }
            RecoverOutcome::Held(why) => {
                self.mark_held(slot, why);
                return Ok(Settlement::Held);
            }
            RecoverOutcome::RetryHeld(why) => {
                self.mark_held(slot, why);
                return Ok(Settlement::RetryHeld);
            }
            RecoverOutcome::Released => {
                tracing::warn!(slot, "the server released this attempt");
            }
            _ => {}
        }
        let unconfirmed = if released {
            Ok(None)
        } else if matches!(
            recovered,
            RecoverOutcome::Lost | RecoverOutcome::TerminalRetained { .. }
        ) {
            self.sup.backend.unconfirmed_worktree_claim(ctx)
        } else {
            self.sup.backend.unconfirmed_retention(ctx)
        };
        let why = match unconfirmed {
            Ok(None) => None,
            Ok(Some(attempt)) => Some(retention_failure_reason(
                attempt,
                "recovery ended without confirmed source retention receipt",
            )),
            Err(e) => Some(retention_failure_reason(
                self.known_attempt(ctx, Some(&e)),
                &format!("could not verify source retention receipt: {e:#}"),
            )),
        };
        if let Some(why) = why {
            return Ok(Settlement::Unconfirmed(why));
        }
        if let RecoverOutcome::TerminalRetained {
            attempt,
            generation,
            managed,
        } = recovered
        {
            let layout = layout.clone();
            let detached = tokio::task::spawn_blocking(move || {
                layout.detach_terminal(slot, attempt, generation, managed)
            })
            .await
            .context("wait for terminal detach")
            .and_then(|result| result);
            return match detached {
                Ok(custody) => {
                    tracing::info!(slot, %attempt, generation, path = %custody.display(), "stopped attempt detached");
                    Ok(Settlement::Ready)
                }
                Err(e) => {
                    self.mark_held(
                        slot,
                        &format!("terminal_detach_failed: attempt {attempt}: {e:#}"),
                    );
                    Ok(Settlement::Held)
                }
            };
        }
        // Which claims preserved their sandbox is read from the journal (durable), so this
        // holds after a reboot emptied the runtime dir and its driver markers.
        match self.sup.backend.release_claimed(ctx.clone()).await {
            Err(e) if released => {
                tracing::warn!(slot, "released slot's sandbox not destroyed: {e:#}")
            }
            other => drop(other?),
        }
        Ok(Settlement::Ready)
    }

    fn archive_reconciliation(&self, ctx: &SlotContext, reason: &str) -> Result<()> {
        let layout = &self.sup.layout;
        anyhow::ensure!(
            !self.sup.backend.host_alive(ctx),
            "the slot's agent still runs"
        );
        self.queue_kept(ctx);
        let attempts = self.sup.backend.retained_attempts(ctx).unwrap_or_default();
        let attempt = match attempts.as_slice() {
            [attempt] => Some(*attempt),
            _ => None,
        };
        layout.archive_for_reconciliation(
            ctx.slot,
            failure_evidence(ctx.slot, reason, attempt, None).attempt_id,
            reason,
        )?;
        self.observe_archived_recovery(ctx.slot);
        let _ = std::fs::remove_file(layout.slot_held(ctx.slot));
        tracing::warn!(slot = ctx.slot, %reason, "archived attempt needs reconciliation");
        Ok(())
    }

    /// Records why the slot is held, and reports that reason's code. The server settles a stopped
    /// attempt at once on a hold code, so a failure still being retried uses `mark_retrying`.
    fn mark_held(&self, slot: u32, why: &str) {
        self.observe_slot(slot, Some(why));
        self.sup
            .recovery_slots
            .lock()
            .unwrap()
            .incident(failure_evidence(slot, why, None, None));
        self.record_hold(slot, why);
    }
    /// As `mark_held`, reported as `recovery_retry`: the work may still arrive.
    fn mark_retrying(&self, slot: u32, why: &str) {
        self.observe_slot(slot, Some("recovery_retry"));
        self.record_hold(slot, why);
    }
    fn record_hold(&self, slot: u32, why: &str) {
        let previous = self.sup.layout.held_reason(slot);
        if previous.as_deref() == Some(why) {
            return;
        }
        if previous.as_deref().map(hold_log_key) != Some(hold_log_key(why)) {
            tracing::error!(slot, "slot held: {why}");
        }
        if let Err(e) = write_private(&self.sup.layout.slot_held(slot), why.as_bytes()) {
            tracing::warn!(slot, "holding reason not recorded: {e:#}");
        }
    }

    fn observe_archived_recovery(&self, slot: u32) {
        if let Some((archive, attempt, reason)) = self.sup.layout.last_reconciliation(slot) {
            self.sup
                .recovery_slots
                .lock()
                .unwrap()
                .incident(failure_evidence(slot, &reason, attempt, Some(archive)));
        }
    }

    fn observe_slot(&self, slot: u32, reason: Option<&str>) {
        self.sup
            .recovery_slots
            .lock()
            .unwrap()
            .observe(slot, reason, aq_machine_load::now_ms());
    }

    async fn recover(&self, ctx: &SlotContext) -> Result<RecoverOutcome> {
        self.sup.layout.slot_runtime_for_recovery(ctx.slot)?;
        let git = self.sup.git.start(&ctx.state_dir, &ctx.git_socket).await?;
        let out = self.sup.backend.recover(ctx.clone()).await;
        let stopped = git.stop().await;
        if let Ok(RecoverOutcome::TerminalRetained { attempt, .. }) = &out
            && let Err(e) = stopped
        {
            return Ok(RecoverOutcome::Held(format!(
                "terminal_detach_failed: attempt {attempt}: stop the slot's aq-git: {e:#}"
            )));
        }
        out
    }
    async fn attempt(&self, slot: u32, node_id: Uuid, hold: Duration) -> Result<AttemptOutcome> {
        let dir = self.sup.layout.fresh_current(slot)?;
        let ctx = SlotContext {
            hold,
            ..self.ctx(slot, node_id, dir.clone())
        };
        self.active.lock().unwrap().insert(slot);
        let (merger, slot_pause) = self.watch_slot_pause(slot);
        let result = async {
            let git = self.sup.git.start(&dir, &ctx.git_socket).await?;
            let run = self
                .sup
                .backend
                .run_attempt(ctx.clone(), self.force.subscribe(), slot_pause)
                .await;
            if let Err(e) = git.stop().await {
                tracing::warn!(slot, "aq-git stop: {e:#}");
            }
            run
        }
        .await;
        merger.abort();
        self.active.lock().unwrap().remove(&slot);
        match &result {
            Ok(AttemptOutcome::Held(why)) => {
                self.mark_held(slot, why);
                return result;
            }
            Ok(AttemptOutcome::AttemptParked) => {
                self.archive_finished(&ctx, false);
                return result;
            }
            _ => {}
        }
        // A claimed attempt's sandbox the node did not destroy (a killed driver, a failed
        // transfer): on failure `current` stays, and `settle` releases it before archiving.
        let released = self.sup.backend.release_claimed(ctx.clone()).await;
        if let Err(e) = &released {
            tracing::warn!(slot, "claimed sandbox release: {e:#}");
        }
        // An attempt that failed after admission or lacks a confirmed retention receipt keeps
        // its state for recovery and stays reported held; only a durably retained & reported
        // (or never-admitted) attempt is archived.
        let unconfirmed = match self.sup.backend.unconfirmed_retention(&ctx) {
            Ok(attempt) => attempt,
            Err(e) => {
                tracing::warn!(slot, "check retention confirmation: {e:#}");
                Some(self.known_attempt(&ctx, Some(&e)))
            }
        };
        // A stopped attempt whose work is not on its task branch yet keeps `current`: settle
        // pushes it before the slot is freed (aq-server dd06277d).
        let owed = match self.sup.backend.owed_push(&ctx).await {
            Ok(owed) => owed.is_some(),
            Err(e) => {
                tracing::warn!(slot, "check for an owed source push: {e:#}");
                true
            }
        };
        if !owed {
            let uncertain = result.is_err() || released.is_err() || unconfirmed.is_some();
            self.archive_finished(&ctx, uncertain);
        }
        if let Some(attempt) = unconfirmed {
            let cause = match &result {
                Err(e) => format!("{e:#}"),
                Ok(_) => "attempt ended without confirmed source retention receipt".into(),
            };
            let why = retention_failure_reason(attempt, &cause);
            self.mark_retrying(slot, &why);
            if result.is_ok() {
                return Err(anyhow::anyhow!("{why}"));
            }
        }
        result
    }
    fn watch_slot_pause(&self, slot: u32) -> (tokio::task::JoinHandle<()>, watch::Receiver<bool>) {
        let mut global = self.pause.tx.subscribe();
        let mut target = self.target.subscribe();
        let (tx, slot_pause) = watch::channel(*global.borrow() || slot > *target.borrow());
        let merger = tokio::spawn(async move {
            loop {
                tx.send_replace(*global.borrow() || slot > *target.borrow());
                tokio::select! {
                    r = global.changed() => { if r.is_err() { break; } },
                    r = target.changed() => { if r.is_err() { break; } },
                }
            }
        });
        (merger, slot_pause)
    }

    fn archive_finished(&self, ctx: &SlotContext, uncertain: bool) {
        let slot = ctx.slot;
        let admitted = || {
            self.sup
                .backend
                .retained_attempts(ctx)
                .map_or(true, |a| !a.is_empty())
        };
        if uncertain && admitted() {
            tracing::warn!(slot, "the attempt stays in current for recovery");
        } else {
            self.archive(ctx);
        }
    }

    /// Slots inside `attempt`: only their drivers are live. A failed attempt kept for recovery
    /// and a held slot's attempt ended before this stop, so they are never marked by it.
    fn active_slots(&self) -> Vec<u32> {
        self.active.lock().unwrap().iter().copied().collect()
    }
}

mod control;
mod handoff;
mod owed_push;
mod slots;

#[cfg(test)]
mod tests;
