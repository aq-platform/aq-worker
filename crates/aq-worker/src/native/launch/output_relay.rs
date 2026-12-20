//! Live-owner-only renderer snapshots and literal sequenced output.
use super::*;
use crate::native::terminal_output::{
    MAX_NODE_SUBSCRIPTIONS, MAX_SESSION_VIEWERS, OutputBatch, OutputRate, OutputStreams,
    TerminalOutput,
};
use aq_session_host::terminal_output::ControlEvent;
use aq_session_protocol::{TerminalIdentity, TerminalPolicy, Text};
use aq_terminal_bridge::{http::RelayHttp, output::TailState};
#[cfg(all(test, feature = "test-support"))]
use aq_terminal_relay_protocol::PeerUpload;
use aq_terminal_relay_protocol::{self as wire, Peer, Register, UploadAck};
use std::sync::Weak;
mod started;
use started::RetainedStarted;

// Match RelayHttp::output_upload's fixed wire-body limit. JSON byte arrays
// need up to four bytes per raw byte, plus the fixed identity/envelope fields.
const MAX_UPLOAD: usize = 256 * 1024;
const MAX_LOCAL_FRAME_BYTES: u32 = ((MAX_UPLOAD - 16 * 1024) / 4) as u32;
fn local_framing(policy: &TerminalPolicy) -> TerminalPolicy {
    let mut local = policy.clone();
    local.max_frame_bytes = local.max_frame_bytes.min(MAX_LOCAL_FRAME_BYTES);
    local
}
#[derive(Default)]
pub(super) struct Outputs {
    tails: OutputStreams,
    owners: BTreeMap<Uuid, Arc<Relay>>,
}
struct Relay {
    terminal: TerminalIdentity,
    attempt: Uuid,
    journal: Weak<Mutex<Owned>>,
    peer: Peer,
    started: RetainedStarted,
    policy: TerminalPolicy,
    network: tokio::sync::Mutex<Network>,
    polling: tokio::sync::Mutex<OutputPoll>,
    draining: AtomicBool,
    snapshot_requested: AtomicBool,
    task: Mutex<Option<tokio::task::AbortHandle>>,
}
struct Network {
    http: RelayHttp,
    registration: Option<Register>,
    info: Option<aq_terminal_relay::api::TerminalInfo>,
    through: u64,
    pending: Option<Pending>,
    rate: OutputRate,
}
fn watch_now_ms() -> Result<u64> {
    Ok(u64::try_from(
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis(),
    )?)
}
struct OutputPoll {
    http: RelayHttp,
    cursor: u64,
    watches: BTreeMap<Uuid, aq_session_protocol::WatchSubscription>,
}
impl OutputPoll {
    fn accept(
        &mut self,
        envelope: &wire::Envelope,
        terminal: &TerminalIdentity,
        now: u64,
    ) -> Result<usize> {
        envelope.validate()?;
        ensure!(
            envelope.cursor >= self.cursor
                && envelope
                    .effects
                    .iter()
                    .all(|e| matches!(e, wire::Effect::Watch(_))),
            "native output poll contains unsupported effect or cursor"
        );
        let mut watches = self.watches.clone();
        watches.retain(|_, watch| watch.expires_at_ms > now);
        for effect in &envelope.effects {
            let wire::Effect::Watch(watch) = effect else {
                unreachable!()
            };
            // Retain this node's metadata for the aggregate limit, including
            // watches whose terminal is drained by another local owner.
            ensure!(envelope.peer.matches(&watch.terminal), "foreign node watch");
            watches.remove(&watch.subscription_id);
            if watch.expires_at_ms > now {
                watches.insert(watch.subscription_id, watch.clone());
            }
        }
        ensure!(
            watches.len() <= MAX_NODE_SUBSCRIPTIONS,
            "node output subscription bound"
        );
        let mut per_terminal = BTreeMap::<Uuid, usize>::new();
        for watch in watches.values() {
            *per_terminal.entry(watch.terminal.terminal_id).or_default() += 1;
        }
        ensure!(
            per_terminal
                .values()
                .all(|count| *count <= MAX_SESSION_VIEWERS),
            "native output subscription bound"
        );
        self.watches = watches;
        self.cursor = envelope.cursor;
        Ok(self
            .watches
            .values()
            .filter(|watch| watch.terminal == *terminal)
            .count())
    }
}
type Pending = OutputBatch;
impl Outputs {
    pub(super) fn attached(&self, id: Uuid) -> bool {
        self.owners.contains_key(&id)
    }
}
impl Relay {
    fn registration(&self) -> Result<Register> {
        let journal = self
            .journal
            .upgrade()
            .context("native output journal owner dropped")?;
        let owner = journal
            .try_lock()
            .map_err(|_| anyhow::anyhow!("native output journal busy"))?;
        ensure!(
            !owner.journal.recovery_required(),
            "native output restart is history-only"
        );
        let attempt = owner
            .journal
            .state()
            .attempts
            .get(&self.attempt)
            .context("native output retained attempt absent")?;
        let history = attempt
            .native_host
            .as_ref()
            .context("native output retained host absent")?;
        let current = RetainedStarted::capture(attempt)?;
        self.started.ensure_same(&current)?;
        let ack = self.started.acknowledgment(history)?;
        ensure!(
            history.intent.terminal == self.terminal,
            "native output retained terminal changed"
        );
        let q = Register {
            version: wire::VERSION,
            capability: Text::new(wire::CAPABILITY)?,
            operation_id: ack.operation_id,
            peer: self.peer.clone(),
            terminal: self.terminal.clone(),
            expected_authority_revision: ack.authority_revision_at_record,
            input_mode: wire::InputMode::FiniteV1,
            advertised_capabilities: vec![aq_session_protocol::Capability {
                id: Text::new(wire::CAPABILITY)?,
                version: wire::VERSION,
            }],
        };
        q.validate()?;
        Ok(q)
    }
}
/// P18: the relay registration of a re-adopted attempt. The terminal keeps its launch
/// session and the peer is that session's (launch) boot, which the server accepts only for
/// an attempt the current boot re-adopted. The original Started acknowledgment gives the
/// authority revision; the operation is new. Returns the sealed policy registration expects
/// and the local framing the tail uses.
pub(crate) fn adopted_registration(
    attempt: &crate::native::journal::Attempt,
) -> Result<(Register, TerminalPolicy, TerminalPolicy)> {
    let history = attempt
        .native_host
        .as_ref()
        .context("native output retained host absent")?;
    let aq_session_protocol::SessionIdentity::Remote {
        node_id, boot_id, ..
    } = history.intent.terminal.session
    else {
        anyhow::bail!("re-adopted terminal is not a remote node session");
    };
    let peer = Peer::Remote { node_id, boot_id };
    let ack = RetainedStarted::capture(attempt)?.acknowledgment(history)?;
    let q = Register {
        version: wire::VERSION,
        capability: Text::new(wire::CAPABILITY)?,
        operation_id: Uuid::new_v4(),
        peer,
        terminal: history.intent.terminal.clone(),
        expected_authority_revision: ack.authority_revision_at_record,
        input_mode: wire::InputMode::FiniteV1,
        advertised_capabilities: vec![aq_session_protocol::Capability {
            id: Text::new(wire::CAPABILITY)?,
            version: wire::VERSION,
        }],
    };
    q.validate()?;
    let policy = attempt
        .reservation
        .offer
        .offered
        .offer
        .manifest
        .terminal
        .clone();
    let framing = local_framing(&policy);
    Ok((q, policy, framing))
}
impl Drop for Relay {
    fn drop(&mut self) {
        if let Ok(task) = self.task.get_mut()
            && let Some(task) = task.take()
        {
            task.abort()
        }
    }
}
/// A process-local handle. Dropping a waiter does not stop the registry-owned
/// drain; dropping the owning pipeline aborts it. It cannot be deserialized.
#[derive(Clone)]
pub struct PhaseOutputRelay {
    owner: Arc<Relay>,
    outputs: Weak<Mutex<Outputs>>,
}
#[derive(Clone, Copy, Debug)]
pub struct PhaseOutputStatus {
    pub next_sequence: u64,
    pub retained_bytes: usize,
    pub discontinuous: bool,
    pub draining: bool,
}
impl PhaseOutputRelay {
    pub(super) fn control_transport(&self) -> Result<RelayHttp> {
        Ok(self
            .owner
            .network
            .try_lock()
            .context("native relay transport busy")?
            .http
            .clone())
    }
    pub(super) fn control_registration(&self) -> Result<Register> {
        self.owner.registration()
    }
    pub fn terminal(&self) -> &TerminalIdentity {
        &self.owner.terminal
    }
    pub fn status(&self) -> Result<PhaseOutputStatus> {
        let outputs = self
            .outputs
            .upgrade()
            .context("native output owner dropped")?;
        let mut outputs = lock(&outputs)?;
        let tail = outputs.tails.tail_mut(&self.owner.terminal)?;
        Ok(PhaseOutputStatus {
            next_sequence: tail.next_sequence(),
            retained_bytes: tail.retained_bytes(),
            discontinuous: tail.state() == TailState::Discontinuous,
            draining: self.owner.draining.load(Ordering::SeqCst),
        })
    }
    /// Exact registration readiness only. No watch/buffer, input or execution
    /// permission is created by this returned metadata.
    pub async fn register(&self) -> Result<aq_terminal_relay::api::TerminalInfo> {
        ensure!(
            self.outputs.upgrade().is_some(),
            "native output owner dropped"
        );
        let mut network = self
            .owner
            .network
            .try_lock()
            .context("native output upload busy")?;
        register(&self.owner, &mut network).await
    }
    /// Independent nonblocking Watch metadata exchange. Its transport cursor is
    /// never an output sequence/ack, and no Bridge or host effect is executed.
    pub async fn poll_watch_once(&self) -> Result<usize> {
        ensure!(
            self.outputs.upgrade().is_some(),
            "native output owner dropped"
        );
        let mut polling = self
            .owner
            .polling
            .try_lock()
            .context("native output poll busy")?;
        let now = watch_now_ms()?;
        polling.watches.retain(|_, watch| watch.expires_at_ms > now);
        let request = wire::RelayPoll {
            version: wire::VERSION,
            capability: Text::new(wire::CAPABILITY)?,
            peer: self.owner.peer.clone(),
            cursor: polling.cursor,
            hold_ms: 0,
            active_subscriptions: polling.watches.len() as u32,
            active_controllers: 0,
            advertised_capabilities: vec![aq_session_protocol::Capability {
                id: Text::new(wire::CAPABILITY)?,
                version: wire::VERSION,
            }],
        };
        let envelope = polling.http.output_poll(&request).await?;
        let now = watch_now_ms()?;
        let arrival = envelope.effects.iter().any(|event| {
            matches!(event,
            wire::Effect::Watch(w) if w.terminal == self.owner.terminal
                && w.expires_at_ms > now && !polling.watches.contains_key(&w.subscription_id))
        });
        let count = polling.accept(&envelope, &self.owner.terminal, now)?;
        if arrival && count > 0 {
            self.owner.snapshot_requested.store(true, Ordering::SeqCst);
        }
        Ok(count)
    }
    /// One explicit bounded exchange. Refusal/lost response preserves this exact
    /// pending request; network activity never holds the tail or guardian locks.
    pub async fn upload_once(&self) -> Result<Option<UploadAck>> {
        ensure!(
            self.outputs.upgrade().is_some(),
            "native output owner dropped"
        );
        let mut network = self
            .owner
            .network
            .try_lock()
            .context("native output upload busy")?;
        register(&self.owner, &mut network).await?;
        if network.pending.is_none() {
            let outputs = self
                .outputs
                .upgrade()
                .context("native output owner dropped")?;
            let mut outputs = lock(&outputs)?;
            network.pending = prepare(
                outputs.tails.tail_mut(&self.owner.terminal)?,
                &self.owner.peer,
                network.through,
                self.owner.snapshot_requested.swap(false, Ordering::SeqCst),
            )?;
        }
        let Some(pending) = network.pending.as_ref() else {
            return Ok(None);
        };
        let charge = pending.payload_bytes;
        if !network.rate.admit(charge)? {
            return Ok(None);
        }
        let pending = network.pending.as_ref().unwrap();
        ensure!(
            Digest::of(&serde_json::to_vec(&pending.request)?) == pending.digest,
            "native output pending bytes changed"
        );
        let ack = network.http.output_upload(&pending.request).await?;
        ensure!(
            ack.dropped_output.iter().all(|g| {
                let count = g
                    .last_missing
                    .checked_sub(g.first_missing)
                    .and_then(|n| n.checked_add(1));
                g.terminal == self.owner.terminal
                    && g.first_missing > network.through
                    && count.is_some_and(|n| {
                        n <= 64
                            && pending
                                .request
                                .frames
                                .iter()
                                .filter(|f| {
                                    f.sequence >= g.first_missing && f.sequence <= g.last_missing
                                })
                                .count() as u64
                                == n
                    })
            }),
            "native output foreign drop range"
        );
        network.through = pending.through;
        network.pending = None;
        Ok(Some(ack))
    }
}
async fn register(
    owner: &Relay,
    network: &mut Network,
) -> Result<aq_terminal_relay::api::TerminalInfo> {
    if let Some(info) = &network.info {
        return Ok(info.clone());
    }
    if network.registration.is_none() {
        network.registration = Some(owner.registration()?)
    }
    let info = network
        .http
        .register(network.registration.as_ref().unwrap(), &owner.policy)
        .await?;
    network.info = Some(info.clone());
    Ok(info)
}

fn prepare(
    tail: &TerminalOutput,
    peer: &Peer,
    through: u64,
    fresh: bool,
) -> Result<Option<Pending>> {
    tail.prepare(peer, through, fresh)
}
struct RetainedOutput {
    baseline: crate::native::journal::launch::NativeBaseline,
    policy: TerminalPolicy,
    peer: Peer,
    started: RetainedStarted,
}
impl InputPipeline {
    fn retained_output(&self, host: &LocalPhaseHost) -> Result<RetainedOutput> {
        let owner = self
            .owned
            .try_lock()
            .map_err(|_| anyhow::anyhow!("native output journal busy"))?;
        host.entry.current(&owner)?;
        let a = owner
            .journal
            .state()
            .attempts
            .get(&host.entry.id)
            .context("native output attempt absent")?;
        let history = a
            .native_host
            .as_ref()
            .context("native output host history absent")?;
        let baseline = history
            .baseline
            .as_ref()
            .context("native output verified baseline absent")?
            .clone();
        ensure!(
            history.guardian.as_ref() == Some(&baseline.guardian)
                && baseline.terminal == history.intent.terminal
                && baseline.renderer == history.intent.renderer
                && baseline.columns == history.intent.columns
                && baseline.rows == history.intent.rows,
            "native output baseline binding mismatch"
        );
        let policy = a.reservation.offer.offered.offer.manifest.terminal.clone();
        // Output is still Watch-only, even when the separately owned finite
        // control bridge is attached to an explicitly input-enabled profile.
        let started_request = RetainedStarted::capture(a)?;
        ensure!(
            history.running.is_some() && !host.entry.stop.load(Ordering::SeqCst),
            "native output Started identity or phase mismatch"
        );
        let peer = Peer::Remote {
            node_id: owner.journal.state().identity.node_id,
            boot_id: owner.journal.state().identity.boot_id,
        };
        Ok(RetainedOutput {
            baseline,
            policy,
            peer,
            started: started_request,
        })
    }
    /// Start draining genuine local Running immediately. Upload waits for its actual
    /// persisted Started ACK. Repeated attachment refuses; reconnect keeps this handle.
    pub fn start_phase_output(
        self: &Arc<Self>,
        host: &LocalPhaseHost,
        http: RelayHttp,
    ) -> Result<PhaseOutputRelay> {
        ensure!(
            Arc::ptr_eq(&self.owned, &host.owner)
                && Arc::ptr_eq(&self.launch.entry(host.entry.id)?, &host.entry),
            "native output foreign host"
        );
        let runtime = tokio::runtime::Handle::try_current()
            .context("native output requires async runtime")?;
        let retained = self.retained_output(host)?;
        let baseline = retained.baseline;
        let terminal = baseline.terminal;
        let mut outputs = lock(&self.launch.output)?;
        ensure!(
            !outputs.owners.contains_key(&host.entry.id),
            "native output already attached; no sequence reset"
        );
        // Holding Outputs excludes the diagnostic drain until ownership is
        // installed. A prior drain has already lost the baseline's prefix.
        lock(&host.entry.physical)?.ensure_complete_output_available()?;
        outputs.tails.attach_blank(
            aq_terminal_renderer::AssumedBlank {
                terminal: terminal.clone(),
                columns: baseline.columns,
                rows: baseline.rows,
            },
            &local_framing(&retained.policy),
            baseline.renderer,
        )?;
        let relay = Arc::new(Relay {
            terminal,
            attempt: host.entry.id,
            journal: Arc::downgrade(&self.owned),
            peer: retained.peer,
            started: retained.started,
            policy: retained.policy,
            polling: tokio::sync::Mutex::new(OutputPoll {
                http: http.clone(),
                cursor: 0,
                watches: BTreeMap::new(),
            }),
            network: tokio::sync::Mutex::new(Network {
                http,
                registration: None,
                info: None,
                through: 0,
                pending: None,
                rate: OutputRate::default(),
            }),
            draining: AtomicBool::new(true),
            snapshot_requested: AtomicBool::new(true),
            task: Mutex::new(None),
        });
        outputs.owners.insert(host.entry.id, relay.clone());
        drop(outputs);
        let weak_outputs = Arc::downgrade(&self.launch.output);
        let weak_entry = Arc::downgrade(&host.entry);
        let weak_relay = Arc::downgrade(&relay);
        let task = runtime.spawn(drain(weak_outputs, weak_entry, weak_relay));
        *lock(&relay.task)? = Some(task.abort_handle());
        Ok(PhaseOutputRelay {
            owner: relay,
            outputs: Arc::downgrade(&self.launch.output),
        })
    }
}
async fn drain(outputs: Weak<Mutex<Outputs>>, entry: Weak<Entry>, relay: Weak<Relay>) {
    let mut timer = tokio::time::interval(Duration::from_millis(10));
    timer.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        timer.tick().await;
        let (Some(outputs), Some(entry), Some(relay)) =
            (outputs.upgrade(), entry.upgrade(), relay.upgrade())
        else {
            return;
        };
        let stop = {
            let Ok(mut outputs) = outputs.try_lock() else {
                continue;
            };
            let Ok(mut physical) = entry.physical.try_lock() else {
                continue;
            };
            let stopped = matches!(physical.outcome, Outcome::Stopped | Outcome::Unknown);
            if physical.observer.is_none() {
                relay.draining.store(false, Ordering::SeqCst);
                return;
            }
            let Ok(tail) = outputs.tails.tail_mut(&relay.terminal) else {
                relay.draining.store(false, Ordering::SeqCst);
                return;
            };
            append_available_output(tail, physical.poll_output(), stopped)
        };
        if stop {
            relay.draining.store(false, Ordering::SeqCst);
            return;
        }
    }
}

fn append_available_output(
    tail: &mut TerminalOutput,
    events: Result<Vec<ControlEvent>>,
    stopped: bool,
) -> bool {
    match events {
        Ok(events) => {
            let empty = events.is_empty();
            for event in events {
                // A refused event leaves the tail discontinuous until the
                // observer's re-attached client reports `Attached`.
                let _ = tail.accept(&event);
            }
            stopped && empty
        }
        Err(_) => {
            let _ = tail.accept(&ControlEvent::CommandError);
            stopped
        }
    }
}

#[cfg(all(test, feature = "test-support"))]
#[path = "output_relay_tests.rs"]
mod tests;
