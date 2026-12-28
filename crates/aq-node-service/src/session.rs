//! A service-lifetime node boot and the coordination shared by its agent slots.
use anyhow::{Context, Result, ensure};
use aq_protocol::{ControlResponse, NODE_SLOTS_SCHEMA_VERSION};
use std::{
    future::Future,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
    },
};
use tokio::sync::Mutex as AsyncMutex;
use uuid::Uuid;

#[derive(Default)]
pub struct InventoryState {
    /// Serializes publication and consumers that require the current snapshot.
    pub gate: AsyncMutex<()>,
    allocated: AtomicU64,
    pub acknowledged: AtomicU64,
    /// Boot-clock expiry of the acknowledged report; zero before the first.
    deadline: AtomicU64,
    /// Slots between receiving an offer and holding their execution grant.
    in_flight: AtomicU32,
    /// Boot-clock timestamp of the most recent profiled poll; zero before the first.
    last_poll_ns: AtomicU64,
}
/// While a slot is in flight a report is renewed only this close to its expiry.
const REFRESH_FLOOR_NS: u64 = 5_000_000_000;
/// Held by a slot from its offer until its execution request has been answered.
pub struct InFlight(Arc<InventoryState>);
impl Drop for InFlight {
    fn drop(&mut self) {
        self.0.in_flight.fetch_sub(1, Ordering::SeqCst);
    }
}
impl InventoryState {
    /// The node's acknowledged sequence, while its report has more than `need_ns` left at `now`.
    /// Every slot polls with this one sequence; a new report is due only when this is `None`.
    pub fn current(&self, now: u64, need_ns: u64) -> Option<u64> {
        let sequence = self.acknowledged.load(Ordering::SeqCst);
        let left = self.deadline.load(Ordering::SeqCst).saturating_sub(now);
        (sequence > 0 && left > need_ns).then_some(sequence)
    }
    /// The life a poll asks of the report: half its TTL while the node is idle (renewed early,
    /// between offers), only the floor while any slot is in flight (a renewal then waits).
    pub fn poll_need(&self, ttl_ms: u64) -> u64 {
        let ttl = ttl_ms.saturating_mul(1_000_000);
        if self.in_flight.load(Ordering::SeqCst) > 0 {
            REFRESH_FLOOR_NS.min(ttl / 4)
        } else {
            ttl / 2
        }
    }
    /// Records the report the server acknowledged (under `gate`).
    pub fn record(&self, sequence: u64, deadline_ns: u64) {
        self.acknowledged.store(sequence, Ordering::SeqCst);
        self.deadline.store(deadline_ns, Ordering::SeqCst);
    }
    /// Records a profiled poll timestamp (boot-clock nanoseconds) so node-level keepalive
    /// knows when `docker_local_bind_paths` freshness needs a capacity-zero refresh.
    pub fn record_poll(&self, now_ns: u64) {
        self.last_poll_ns.fetch_max(now_ns, Ordering::SeqCst);
    }
    /// True before the first poll or once `now_ns` is at least `max_age_ns` past the last poll.
    pub fn poll_stale(&self, now_ns: u64, max_age_ns: u64) -> bool {
        let last = self.last_poll_ns.load(Ordering::SeqCst);
        last == 0 || now_ns.saturating_sub(last) >= max_age_ns
    }
    pub fn flight(self: &Arc<Self>) -> InFlight {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        InFlight(self.clone())
    }
    pub fn next(&self, minimum: u64) -> Result<u64> {
        self.allocated.fetch_max(minimum, Ordering::SeqCst);
        self.allocated
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| {
                n.checked_add(1).filter(|v| *v <= i64::MAX as u64)
            })
            .map(|n| n + 1)
            .map_err(|_| anyhow::anyhow!("inventory highwater exhausted"))
    }
}

pub struct NodeSession {
    pub boot_id: Uuid,
    pub registration_id: Uuid,
    pub recovery_slots: Arc<Mutex<aq_machine_load::slot_availability::SlotHistory>>,
    pub inventory: Arc<InventoryState>,
    slots: AtomicU32,
    aware: AtomicBool,
    registration: AsyncMutex<Registration>,
    /// The count of the last accepted Register; zero before the first.
    advertised: AtomicU32,
    occupancy: Mutex<Occupancy>,
    /// Wakes the slots waiting in `room` when capacity may have been freed.
    freed: tokio::sync::Notify,
    retired: AtomicBool,
    /// The node's limits from the last control reply (the server's Settings); every slot's
    /// sandbox configuration shares this cell.
    pub limits: Arc<std::sync::RwLock<Option<aq_protocol::NodeLimits>>>,
    /// `observed_at_ms` of the last slot availability report the server accepted (0: none yet).
    slot_reported: tokio::sync::watch::Sender<u64>,
}
/// The server's freshness window for a slot report (worker-machine/v1): after it, a report
/// sent before a slot was listed no longer counts.
const SLOT_REPORT_FRESHNESS: std::time::Duration = std::time::Duration::from_secs(60);
/// The code a slot carries from its attempt's stop until the attempt is settled.
pub const FINISHING_ATTEMPT: &str = "finishing_attempt";
/// The Register being sent (its operation id and count are kept across retries).
#[derive(Default)]
struct Registration {
    sending: Option<(Uuid, u32)>,
}
#[derive(Default)]
struct Occupancy {
    queued: u32,
    manual: std::collections::HashSet<Uuid>,
}
pub struct QueuedPermit(Arc<NodeSession>);
impl Drop for QueuedPermit {
    fn drop(&mut self) {
        self.0.occupancy.lock().unwrap().queued -= 1;
        self.0.freed.notify_waiters();
    }
}
impl Default for NodeSession {
    fn default() -> Self {
        Self {
            boot_id: Uuid::new_v4(),
            registration_id: Uuid::new_v4(),
            recovery_slots: Default::default(),
            inventory: Arc::default(),
            slots: AtomicU32::new(1),
            aware: AtomicBool::new(false),
            registration: AsyncMutex::default(),
            advertised: AtomicU32::new(0),
            occupancy: Mutex::default(),
            freed: tokio::sync::Notify::new(),
            retired: AtomicBool::new(false),
            limits: Arc::default(),
            slot_reported: tokio::sync::watch::channel(0).0,
        }
    }
}
impl NodeSession {
    pub fn pending() -> Self {
        Self {
            slots: AtomicU32::new(0),
            ..Self::default()
        }
    }
    pub fn update(&self, reply: &ControlResponse) -> Result<()> {
        crate::link::validate_control(reply)?;
        // The harness schema (3) carries the slot count too; only schema 1 is slot-unaware.
        let slot_aware = reply.schema_version >= NODE_SLOTS_SCHEMA_VERSION;
        ensure!(
            !self.aware() || slot_aware,
            "node slot protocol downgraded during a boot"
        );
        self.aware.store(slot_aware, Ordering::SeqCst);
        self.slots.store(reply.node_slots(), Ordering::SeqCst);
        *self
            .limits
            .write()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = reply.limits;
        self.freed.notify_waiters();
        Ok(())
    }
    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
        self.slots.store(0, Ordering::SeqCst);
    }
    pub fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }
    pub fn aware(&self) -> bool {
        self.aware.load(Ordering::SeqCst)
    }
    pub fn registered(&self) -> bool {
        self.aware() && !self.retired() && self.advertised.load(Ordering::SeqCst) > 0
    }
    /// A caller checking journals for a lost attempt holds the inventory gate
    /// through its final check and release. No slot can poll under that fence,
    /// and even an offer between poll and journal reservation must defer it.
    pub fn can_check_loss(&self, slot: u32) -> bool {
        self.registered()
            && (1..=self.slots().min(self.registered_slots())).contains(&slot)
            && self.inventory.in_flight.load(Ordering::SeqCst) == 0
            && self
                .recovery_slots
                .lock()
                .is_ok_and(|s| s.observed_available(slot))
    }
    pub fn slots(&self) -> u32 {
        self.slots.load(Ordering::SeqCst)
    }
    /// The count the boot advertised in its last accepted Register (before the first: the
    /// count it will advertise).
    pub fn registered_slots(&self) -> u32 {
        match self.advertised.load(Ordering::SeqCst) {
            0 => self.slots().max(1),
            n => n,
        }
    }
    /// Records that the server accepted a slot report observed at `observed_at_ms`.
    pub fn slot_report_accepted(&self, observed_at_ms: u64) {
        self.slot_reported
            .send_if_modified(|at| std::mem::replace(at, observed_at_ms.max(*at)) != *at);
    }
    /// Lists `slot` as finishing its attempt before the attempt's stop reaches the server, so
    /// the server never reads the slot as freed while the worker still owes the attempt's
    /// source and result. The supervisor clears it when the slot settles. Returns once a
    /// report listing it was accepted or, if none is, once any earlier report has expired;
    /// at once when this boot reports no slot availability.
    pub async fn finishing(&self, slot: u32) {
        let now = aq_machine_load::now_ms();
        self.recovery_slots
            .lock()
            .unwrap()
            .observe(slot, Some(FINISHING_ATTEMPT), now);
        let mut reported = self.slot_reported.subscribe();
        if *reported.borrow() == 0 {
            return;
        }
        // Strictly newer: a report observed in the same millisecond may predate the listing.
        let listed = reported.wait_for(|at| *at > now);
        if tokio::time::timeout(SLOT_REPORT_FRESHNESS, listed)
            .await
            .is_err()
        {
            tracing::warn!(
                slot,
                "no slot report listing the finishing attempt was accepted"
            );
        }
    }
    pub fn slot_availability(
        &self,
        node_id: Uuid,
        now: u64,
    ) -> Option<aq_machine_load::slot_availability::SlotAvailability> {
        let count = self.slots();
        if self.retired() || self.advertised.load(Ordering::SeqCst) < count {
            return None;
        }
        self.recovery_slots
            .lock()
            .unwrap()
            .snapshot(node_id, self.boot_id, count, now)
    }
    /// Registers the boot, and registers it again (same boot, a fresh operation id) whenever
    /// the server's count has grown past the count it advertised: the server gives no offer
    /// to a slot above the registered count, so without this a raised Setting took effect
    /// only after a restart. `register` gets the operation id and the count to send; a retry
    /// of a failed Register sends the same pair. A lowered count sends nothing: the server
    /// enforces its own Setting, and an offer already assigned to a higher slot must still
    /// reach it.
    pub async fn register_current<F, T>(&self, register: F) -> Result<()>
    where
        F: FnOnce(Uuid, u32) -> T,
        T: Future<Output = Result<()>>,
    {
        let mut state = self.registration.lock().await;
        let (done, want) = (self.advertised.load(Ordering::SeqCst), self.slots().max(1));
        if done >= want {
            return Ok(());
        }
        let operation = match state.sending {
            Some((id, count)) if count == want => id,
            None if done == 0 => self.registration_id,
            _ => Uuid::new_v4(),
        };
        state.sending = Some((operation, want));
        register(operation, want).await?;
        state.sending = None;
        self.advertised.store(want, Ordering::SeqCst);
        Ok(())
    }
    /// The service reserves locally before either queued polling or manual sandbox creation.
    pub fn try_queued(self: &Arc<Self>) -> Option<QueuedPermit> {
        let mut used = self.occupancy.lock().unwrap();
        if used.queued + used.manual.len() as u32 >= self.slots() {
            return None;
        }
        used.queued += 1;
        Some(QueuedPermit(self.clone()))
    }
    pub fn try_manual(&self, id: Uuid) -> bool {
        let mut used = self.occupancy.lock().unwrap();
        if used.manual.contains(&id) {
            return true;
        }
        if used.queued + used.manual.len() as u32 >= self.slots() {
            return false;
        }
        used.manual.insert(id);
        true
    }
    /// Restore outstanding manual ownership before any new admission, even after a shrink.
    pub fn restore_manual(&self, id: Uuid) {
        self.occupancy.lock().unwrap().manual.insert(id);
    }
    pub fn release_manual(&self, id: Uuid) {
        self.occupancy.lock().unwrap().manual.remove(&id);
        self.freed.notify_waiters();
    }
    /// Waits, without polling, until a queued attempt could get a permit (`try_queued`); at once
    /// against a server without node slots, where no permit is taken.
    pub async fn room(&self) {
        loop {
            let freed = self.freed.notified();
            if !self.aware() || !self.full() {
                return;
            }
            freed.await;
        }
    }
    pub fn full(&self) -> bool {
        let used = self.occupancy.lock().unwrap();
        used.queued + used.manual.len() as u32 >= self.slots()
    }
}

/// How often, and how long in total, an owner retries while only brief read-only
/// inspections (shared locks) hold the state root.
const INSPECTION_RETRY: std::time::Duration = std::time::Duration::from_millis(5);
const INSPECTION_RETRIES: u32 = 400;

fn open_state_root(path: &std::path::Path) -> std::io::Result<std::fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(path)
}

/// Lock an existing slot state root without opening or changing its journal.
///
/// The lock is exclusive and a competing owner is refused at once. A read-only inspection
/// ([`inspect_state_root`], e.g. a machine report reading a held slot) holds only a shared
/// lock for a moment; the owner waits for it to end instead of failing on its cadence.
pub fn lock_state_root(path: &std::path::Path) -> Result<std::fs::File> {
    lock_state_root_waiting(path, INSPECTION_RETRIES, || {
        std::thread::sleep(INSPECTION_RETRY)
    })
}

fn lock_state_root_waiting(
    path: &std::path::Path,
    retries: u32,
    mut wait: impl FnMut(),
) -> Result<std::fs::File> {
    let held = open_state_root(path)?;
    let mut left = retries;
    loop {
        match fs2::FileExt::try_lock_exclusive(&held) {
            Ok(()) => break,
            Err(e) if e.kind() != std::io::ErrorKind::WouldBlock || left == 0 => {
                return Err(e).context("native state scope already owned");
            }
            Err(e) => {
                // Only shared holders let this probe in; an exclusive owner refuses it.
                if fs2::FileExt::try_lock_shared(&held).is_err() {
                    return Err(e).context("native state scope already owned");
                }
                fs2::FileExt::unlock(&held).context("release the inspection probe")?;
            }
        }
        left -= 1;
        wait();
    }
    check_state_root(path, &held)?;
    Ok(held)
}

/// Lock an existing slot state root for a brief read-only inspection. The shared lock
/// yields to an owner: it fails (`WouldBlock`) while recovery or an attempt holds the root,
/// and an owner waits for it to be released (see [`lock_state_root`]).
pub fn inspect_state_root(path: &std::path::Path) -> Result<std::fs::File> {
    let held = open_state_root(path)?;
    fs2::FileExt::try_lock_shared(&held).context("native state scope already owned")?;
    check_state_root(path, &held)?;
    Ok(held)
}

/// Explicitly release the directory lock on orderly owner shutdown, even if an
/// unrelated subprocess still holds an inherited copy of the file description.
pub fn own_state_root(path: &std::path::Path) -> Result<crate::owner_lock::OwnerLock> {
    lock_state_root(path).map(crate::owner_lock::OwnerLock::from_locked)
}

#[cfg(test)]
#[test]
fn orderly_scope_release_allows_recovery_while_an_inherited_descriptor_is_open() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let owner = own_state_root(dir.path()).unwrap();
    let inherited = owner.try_clone().unwrap();
    assert!(own_state_root(dir.path()).is_err());
    drop(owner);
    let successor = own_state_root(dir.path()).unwrap();
    drop(inherited);
    assert!(own_state_root(dir.path()).is_err());
    drop(successor);
    own_state_root(dir.path()).unwrap();
}

#[cfg(test)]
#[test]
fn recovery_obtains_the_slot_after_a_brief_inspection_releases_it() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let would_block = |e: &anyhow::Error| {
        e.downcast_ref::<std::io::Error>().map(std::io::Error::kind)
            == Some(std::io::ErrorKind::WouldBlock)
    };
    // A machine report inspects the held slot while recovery tries to take it.
    let mut inspection = Some(inspect_state_root(dir.path()).unwrap());
    let mut waits = 0;
    let owner = lock_state_root_waiting(dir.path(), 3, || {
        waits += 1;
        // The inspection is still running on the first retry, then ends.
        if waits == 2 {
            drop(inspection.take());
        }
    })
    .unwrap();
    assert_eq!(waits, 2);
    // The owner is exclusive: a report yields, and a competing owner is refused at once.
    assert!(would_block(&inspect_state_root(dir.path()).unwrap_err()));
    let mut competing_waits = 0;
    let competing = lock_state_root_waiting(dir.path(), 3, || competing_waits += 1);
    assert!(would_block(&competing.unwrap_err()));
    assert_eq!(competing_waits, 0);
    drop(owner);
    // An inspection that outlasts the bounded wait still refuses the owner.
    let inspection = inspect_state_root(dir.path()).unwrap();
    let concurrent = inspect_state_root(dir.path()).unwrap();
    let mut bounded = 0;
    let refused = lock_state_root_waiting(dir.path(), 2, || bounded += 1);
    assert!(would_block(&refused.unwrap_err()));
    assert_eq!(bounded, 2);
    drop((inspection, concurrent));
    // The state-root checks still apply to both lock kinds.
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(inspect_state_root(dir.path()).is_err());
    assert!(lock_state_root(dir.path()).is_err());
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let link = dir.path().with_extension("link");
    std::os::unix::fs::symlink(dir.path(), &link).unwrap();
    assert!(inspect_state_root(&link).is_err());
    assert!(lock_state_root(&link).is_err());
    std::fs::remove_file(link).unwrap();
    lock_state_root(dir.path()).unwrap();
}

/// Verify a held directory descriptor still names the same private state root.
pub fn check_state_root(path: &std::path::Path, held: &std::fs::File) -> Result<()> {
    use std::os::unix::fs::MetadataExt;
    let a = held.metadata()?;
    let b = std::fs::symlink_metadata(path)?;
    ensure!(
        b.is_dir()
            && a.dev() == b.dev()
            && a.ino() == b.ino()
            && b.uid() == unsafe { libc::geteuid() }
            && b.mode() & 0o7777 == 0o700,
        "native state directory changed"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn loss_requires_registered_observed_idle_slot_without_a_racing_offer() {
        let node = NodeSession::default();
        node.aware.store(true, Ordering::SeqCst);
        assert!(!node.registered());
        node.register_current(|_, _| async { Ok(()) })
            .await
            .unwrap();
        assert!(!node.can_check_loss(1));
        let observe = |reason| node.recovery_slots.lock().unwrap().observe(1, reason, 1);
        observe(Some("held"));
        assert!(!node.can_check_loss(1));
        observe(None);
        assert!(node.can_check_loss(1));
        let flight = node.inventory.flight();
        assert!(!node.can_check_loss(1));
        drop(flight);
        assert!(node.can_check_loss(1));
        node.slots.store(0, Ordering::SeqCst);
        assert!(!node.can_check_loss(1));
        node.slots.store(1, Ordering::SeqCst);
        node.retire();
        assert!(!node.can_check_loss(1));
    }
    #[test]
    fn every_schema_that_names_slots_makes_the_boot_slot_aware() {
        for (schema, aware) in [
            (1, false),
            (NODE_SLOTS_SCHEMA_VERSION, true),
            (aq_protocol::NODE_HARNESSES_SCHEMA_VERSION, true),
        ] {
            let node = NodeSession::default();
            let reply = ControlResponse {
                schema_version: schema,
                machine_key: "desk".into(),
                desired: aq_protocol::DesiredState::Running,
                generation: 1,
                handoff: vec![],
                qualification: None,
                slots: aware.then_some(8),
                limits: None,
                harnesses: None,
            };
            node.update(&reply).unwrap();
            assert_eq!(
                (node.aware(), node.slots()),
                (aware, if aware { 8 } else { 1 })
            );
        }
    }
    #[tokio::test]
    async fn one_boot_registers_once_per_count_and_again_only_when_the_count_grows() {
        let node = Arc::new(NodeSession::default());
        let sent = Mutex::new(Vec::new());
        let (sent, boot) = (&sent, node.boot_id);
        let refused = |id, count| async move {
            sent.lock().unwrap().push((id, count));
            anyhow::bail!("refused")
        };
        assert!(node.register_current(refused).await.is_err());
        let register = |id, count| async move {
            sent.lock().unwrap().push((id, count));
            Ok(())
        };
        let (a, b) = tokio::join!(
            node.register_current(register),
            node.register_current(register)
        );
        a.unwrap();
        b.unwrap();
        let first = node.registration_id;
        assert_eq!(
            *sent.lock().unwrap(),
            [(first, 1), (first, 1)],
            "a retry repeats the operation; siblings do not register again"
        );
        // The Setting is raised on the running node: a failed Register is retried as it was.
        node.slots.store(8, Ordering::SeqCst);
        assert_eq!(node.registered_slots(), 1);
        assert!(node.register_current(refused).await.is_err());
        node.register_current(register).await.unwrap();
        node.register_current(register).await.unwrap();
        let grown = sent.lock().unwrap()[2..].to_vec();
        assert_eq!(grown.len(), 2);
        assert!(grown[0] == grown[1] && grown[0].1 == 8 && grown[0].0 != first);
        assert_eq!(node.registered_slots(), 8);
        // Lowered (zero included) and raised back below the advertised count: nothing is sent.
        for count in [4, 0, 8] {
            node.slots.store(count, Ordering::SeqCst);
            node.register_current(register).await.unwrap();
        }
        assert_eq!(sent.lock().unwrap().len(), 4);
        assert_eq!((node.registered_slots(), node.boot_id), (8, boot));
    }
    #[test]
    fn manual_and_queued_share_count_including_shrink() {
        let node = Arc::new(NodeSession::default());
        node.slots.store(3, Ordering::SeqCst);
        let a = node.try_queued().unwrap();
        let id = Uuid::new_v4();
        assert!(node.try_manual(id));
        let b = node.try_queued().unwrap();
        assert!(node.try_queued().is_none());
        assert!(!node.try_manual(Uuid::new_v4()));
        node.slots.store(1, Ordering::SeqCst);
        drop(a);
        drop(b);
        assert!(node.try_queued().is_none());
        node.release_manual(id);
        assert!(node.try_queued().is_some());
    }
    const SECOND: u64 = 1_000_000_000;
    /// What every slot's poll does under the node's gate (the runner's `node_inventory`).
    fn poll(state: &InventoryState, now: u64, published: &mut Vec<u64>) -> u64 {
        let need = state.poll_need(30_000);
        state.current(now * SECOND, need).unwrap_or_else(|| {
            let sequence = state.next(0).unwrap();
            state.record(sequence, (now + 30) * SECOND);
            published.push(now);
            sequence
        })
    }
    #[test]
    fn eight_idle_slots_share_one_report_renewed_only_near_expiry() {
        let state = Arc::new(InventoryState::default());
        let mut published = Vec::new();
        // One of eight slots polls each second for a minute: 60 polls, each slot every 8 s.
        for now in 1..=60 {
            let sequence = poll(&state, now, &mut published);
            assert_eq!(
                sequence,
                published.len() as u64,
                "every slot polls with the node's sequence"
            );
        }
        // The first report, then one per half TTL (30 s): never one per poll or per slot.
        assert_eq!(published, [1, 16, 31, 46]);
    }
    #[test]
    fn a_sibling_poll_does_not_renew_under_a_slot_in_flight_until_the_floor() {
        let state = Arc::new(InventoryState::default());
        let mut published = Vec::new();
        assert_eq!(poll(&state, 1, &mut published), 1);
        // A slot got its offer under sequence 1 and is accepting and preparing.
        let accepting = state.flight();
        for now in 2..=25 {
            assert_eq!(
                poll(&state, now, &mut published),
                1,
                "sibling poll at {now} s"
            );
        }
        assert_eq!(published, [1], "no TTL renewal overlapped the accept");
        // The pre-execution check of that slot (a third of the TTL) still finds it live at 20 s.
        assert_eq!(state.current(20 * SECOND, 10 * SECOND), Some(1));
        // Only within 5 s of expiry (31 s) is the report renewed regardless.
        assert_eq!(poll(&state, 27, &mut published), 2);
        drop(accepting);
        let other = InventoryState::default();
        assert_eq!(poll(&other, 1, &mut published), 1);
        assert_eq!(
            poll(&other, 20, &mut published),
            2,
            "idle: renewed at half the TTL"
        );
    }
    #[tokio::test(start_paused = true)]
    async fn a_slot_without_room_waits_for_the_permit_instead_of_spinning() {
        let node = Arc::new(NodeSession::default());
        node.room().await; // a server without node slots takes no permit
        node.aware.store(true, Ordering::SeqCst);
        let held = node.try_queued().unwrap();
        let waiting = tokio::spawn({
            let node = node.clone();
            async move { node.room().await }
        });
        tokio::time::sleep(std::time::Duration::from_secs(600)).await;
        assert!(!waiting.is_finished());
        drop(held);
        waiting.await.unwrap();
        assert!(node.try_queued().is_some());
    }
    #[test]
    fn inventory_is_monotone_across_slot_producers_and_retries() {
        let state = InventoryState::default();
        assert_eq!(state.next(0).unwrap(), 1);
        assert_eq!(state.next(0).unwrap(), 2);
        assert_eq!(state.next(5).unwrap(), 6);
        assert!(state.next(i64::MAX as u64).is_err());
    }

    /// A finishing slot's stop waits until the server has a report listing it: until then the
    /// server's latest fresh report may predate the listing and read the slot as free.
    #[tokio::test(start_paused = true)]
    async fn finishing_waits_for_an_accepted_report_that_lists_the_slot() {
        let node = Arc::new(NodeSession::default());
        // No slot report accepted yet in this boot: nothing to wait for.
        tokio::time::timeout(std::time::Duration::from_millis(1), node.finishing(1))
            .await
            .expect("no wait without slot reports");
        assert!(!node.recovery_slots.lock().unwrap().observed_available(1));

        node.slot_report_accepted(1);
        // No listing report accepted: the earlier report expires after the freshness window.
        let expiring = tokio::spawn({
            let node = node.clone();
            async move { node.finishing(2).await }
        });
        tokio::time::sleep(SLOT_REPORT_FRESHNESS - std::time::Duration::from_secs(1)).await;
        assert!(
            !expiring.is_finished(),
            "an earlier report does not list it"
        );
        tokio::time::sleep(std::time::Duration::from_secs(2)).await;
        assert!(expiring.is_finished());

        let waiting = tokio::spawn({
            let node = node.clone();
            async move { node.finishing(3).await }
        });
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
        assert!(!waiting.is_finished());
        node.slot_report_accepted(aq_machine_load::now_ms() + 1);
        tokio::time::timeout(std::time::Duration::from_millis(1), waiting)
            .await
            .expect("a report listing it ends the wait")
            .unwrap();
    }
}
