//! Recovery of a host whose guardian was lost (swarm phase 1, D2).
//!
//! A guardian proves its own stop: it reaps every descendant and records the kernel's ECHILD.
//! A guardian killed with its service (a crash, `systemctl kill`) or with the machine (a
//! reboot) cannot. An outside fact can still prove every process it could have left dead:
//!
//! - the machine rebooted since the guardian started (its recorded boot id differs from
//!   `/proc/sys/kernel/random/boot_id`): `StopProof::BootChanged`;
//! - no process of the guardian is left in the service's systemd unit ([`unit`]): its own
//!   process is gone, and the unit's cgroup holds only the service, the live guardians it
//!   knows and their descendants. This is checked for the one guardian each time its proof is
//!   asked for, so a guardian that outlived a service restart does not keep another's slot
//!   held: `StopProof::CgroupTeardown`.
//!
//! The stopped contract (aq-admission `stopped`, frozen) carries only the guardian's own
//! evidence, and no value the guardian never observed may be put in it (supervisor ruling).
//! A lost guardian is therefore never reported stopped: recovery fails with [`StopUnproven`],
//! which names the outside proof that is available. With one, the service releases the
//! attempt as lost; without one it holds the slot and asks again on its next recovery pass.
use crate::{GuardianIdentity, HostObservation, LaunchIntent, SessionHost, StoppedProof};
use crate::{ProcessEvidence, ownership, read_json, supervisor};
use anyhow::Result;
use aq_protocol::StopProof;
use std::sync::atomic::{AtomicBool, Ordering};
use std::{path::Path, sync::Mutex, time::Duration};
pub mod unit;

/// Whether this process is the service whose unit its guardians ran in. Any other process (an
/// operator's command) sees another cgroup, which says nothing about them.
static SERVICE: AtomicBool = AtomicBool::new(false);
/// Only the service calls it, once, at its start.
pub fn attest_from_own_unit() {
    SERVICE.store(true, Ordering::SeqCst);
}

/// A lost guardian: its stop is not reported. `proof` is the outside proof that its processes
/// are dead, when one holds; the stopped contract cannot carry it yet.
#[derive(Debug)]
pub struct StopUnproven {
    pub proof: Option<StopProof>,
    pub detail: String,
}
impl std::fmt::Display for StopUnproven {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.proof {
            Some(p) => write!(
                f,
                "host stop not reported: the guardian was lost; an outside proof holds ({}: {}), but the stopped contract has no kind for it yet: {}",
                p.kind(),
                serde_json::to_string(p).unwrap_or_default(),
                self.detail
            ),
            None => write!(
                f,
                "host stop unproven: the guardian was lost and no reboot or unit teardown proves its processes stopped (checked again on each recovery pass): {}",
                self.detail
            ),
        }
    }
}
impl std::error::Error for StopUnproven {}

/// The guardians this process recovered or met again after a restart. Those alive account for
/// themselves and their descendants in the unit's cgroup (the ones this process launched are
/// its own children and need no entry).
static KNOWN: Mutex<Vec<GuardianIdentity>> = Mutex::new(Vec::new());
pub(crate) fn know(guardian: &GuardianIdentity) {
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    if !known.contains(guardian) {
        known.push(guardian.clone());
    }
}
fn live_guardians() -> Vec<u32> {
    let mut known = KNOWN.lock().unwrap_or_else(|e| e.into_inner());
    known.retain(supervisor::guardian_live);
    known.iter().map(|g| g.process.pid).collect()
}

/// The recorded process runs no more: its pid is free or names another process, or it has
/// exited and waits to be reaped. An unreadable `/proc` entry proves nothing.
fn gone(process: &ProcessEvidence) -> bool {
    match ownership::process_evidence(process.pid) {
        Ok(now) if now == *process => ownership::pidfd(process.pid)
            .and_then(|fd| ownership::pidfd_is_live(&fd))
            .is_ok_and(|live| !live),
        Ok(_) => true,
        Err(error) => error
            .downcast_ref::<std::io::Error>()
            .is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound),
    }
}

/// Whether the agent (its pane's process) below `directory` still runs, whatever became of its
/// guardian: a killed guardian leaves it running. The tmux server alone is no agent.
pub(crate) fn left_running(directory: &Path, guardian: &GuardianIdentity) -> bool {
    supervisor::machine()
        .is_ok_and(|(boot, ns)| boot == guardian.machine_boot_id && ns == guardian.pid_namespace)
        && read_json::<HostObservation>(&directory.join("state.json"))
            .ok()
            .and_then(|state| state.pane)
            .is_some_and(|pane| !gone(&pane.pane))
}

/// The unit's attestation for one guardian of this boot, as things are now: the systemd
/// invocation and unit that hold none of its processes.
fn unit_proof(guardian: &GuardianIdentity) -> Option<(String, String)> {
    let here = SERVICE.load(Ordering::SeqCst)
        && supervisor::machine().is_ok_and(|(_, ns)| ns == guardian.pid_namespace);
    if !here || !gone(&guardian.process) {
        return None;
    }
    unit::holds_only_service_and(&live_guardians())
        .ok()
        .flatten()
}

/// Evaluate an original Running guardian returned by the authenticated worker
/// listener. Never use the registration UUID as the machine boot ID, or treat a
/// missing PID, a new registration or a missing journal as proof of teardown.
pub fn service_stop_proof(guardian: &GuardianIdentity) -> Result<Option<StopProof>> {
    let (boot, _) = supervisor::machine()?;
    let was = uuid::Uuid::parse_str(&guardian.machine_boot_id)?;
    let now = uuid::Uuid::parse_str(&boot)?;
    let namespace_id = guardian
        .pid_namespace
        .strip_prefix("pid:[")
        .and_then(|value| value.strip_suffix(']'))
        .and_then(|value| value.parse::<u64>().ok());
    if was.is_nil()
        || now.is_nil()
        || was.to_string() != guardian.machine_boot_id
        || guardian.process.pid == 0
        || guardian.process.start_ticks == 0
        || namespace_id.is_none_or(|v| v == 0)
    {
        return Ok(None);
    }
    Ok(stop_proof(guardian, &boot, unit_proof))
}

/// The outside proof that `guardian`'s processes are dead, from real facts only: this boot's
/// id, or else what `unit` attests for it now (the systemd invocation and unit that hold none
/// of its processes).
pub fn stop_proof(
    guardian: &GuardianIdentity,
    boot: &str,
    unit: impl FnOnce(&GuardianIdentity) -> Option<(String, String)>,
) -> Option<StopProof> {
    if guardian.machine_boot_id != boot {
        let old_boot_id = uuid::Uuid::parse_str(&guardian.machine_boot_id).ok()?;
        let new_boot_id = uuid::Uuid::parse_str(boot).ok()?;
        return Some(StopProof::BootChanged {
            old_boot_id,
            new_boot_id,
        });
    }
    let (invocation_id, unit) = unit(guardian)?;
    Some(StopProof::CgroupTeardown {
        invocation_id,
        unit,
    })
}

/// Recovery's stop of a launch: the guardian stops and proves it (`SessionHost::recover`).
/// When that fails and the guardian is not live (lost), the error is [`StopUnproven`], naming
/// the outside proof [`stop_proof`] finds from the guardian's last observation (`last`, the
/// journal's, else the launch directory's state). A live guardian's error is returned as it is
/// (the caller retries).
pub fn recover_stopped(
    root: &Path,
    expected: &LaunchIntent,
    last: Option<&HostObservation>,
) -> Result<StoppedProof> {
    let boot = supervisor::machine()?.0;
    recover_stopped_with(root, expected, last, &boot, unit_proof)
}
/// [`recover_stopped`] with this boot's id and the unit's attestation given.
pub fn recover_stopped_with(
    root: &Path,
    expected: &LaunchIntent,
    last: Option<&HostObservation>,
    boot: &str,
    unit: impl FnOnce(&GuardianIdentity) -> Option<(String, String)>,
) -> Result<StoppedProof> {
    let error = match stop_recovered_host(root, expected) {
        Ok(proof) => return Ok(proof),
        Err(error) => error,
    };
    let last = last
        .cloned()
        .or_else(|| stored_observation(root, expected).ok());
    let Some(last) = last.filter(|o| o.guardian.intent == *expected) else {
        let detail = format!("no observation of the guardian survives: {error:#}");
        return Err(StopUnproven {
            proof: None,
            detail,
        }
        .into());
    };
    if supervisor::guardian_live(&last.guardian) {
        return Err(error);
    }
    Err(StopUnproven {
        proof: stop_proof(&last.guardian, boot, unit),
        detail: format!("{error:#}"),
    }
    .into())
}

fn stop_recovered_host(root: &Path, expected: &LaunchIntent) -> Result<StoppedProof> {
    let mut handle = SessionHost::recover(root, expected)?;
    handle.stop()?;
    handle.wait_stopped(Duration::from_secs(10))?;
    handle.stopped_proof()
}

fn stored_observation(root: &Path, expected: &LaunchIntent) -> Result<HostObservation> {
    let dir = std::fs::canonicalize(root)?.join(expected.launch_id.to_string());
    read_json(&dir.join("state.json"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{HostPhase, ProcessEvidence};
    fn guardian(boot: &str, start_ticks: u64) -> GuardianIdentity {
        let id = uuid::Uuid::from_u128(1);
        GuardianIdentity {
            intent: LaunchIntent {
                launch_id: id,
                session: aq_session_protocol::SessionIdentity::Remote {
                    node_id: id,
                    boot_id: id,
                    attempt_id: id,
                    assignment_generation: 1,
                    session_id: id,
                },
                manifest_digest: aq_session_protocol::Digest::of(b"m"),
                configuration_digest: aq_session_protocol::Digest::of(b"c"),
            },
            nonce: id,
            process: ProcessEvidence {
                pid: 10,
                start_ticks,
            },
            machine_boot_id: boot.into(),
            pid_namespace: "pid:[1]".into(),
        }
    }
    /// The guardian's last durable observation (the journal's Running one).
    pub(crate) fn running(boot: &str, start_ticks: u64) -> HostObservation {
        let process = |pid| ProcessEvidence {
            pid,
            start_ticks: 7,
        };
        HostObservation {
            guardian: guardian(boot, start_ticks),
            phase: HostPhase::Running,
            pane: Some(crate::PaneIdentity {
                server: process(4_000_001),
                pane: process(4_000_002),
                pane_id: "%1".into(),
                session_name: "aq".into(),
            }),
            permit_sequence: 3,
            permit_deadline_boot_ms: 90_000,
            observed_boot_ms: 60_000,
            reaped_count: 0,
            kernel_wait_echild: false,
            root_status: None,
            stop_reason: None,
        }
    }
    const OLD: &str = "00000000-0000-4000-8000-00000000000a";
    const NOW: &str = "00000000-0000-4000-8000-00000000000b";
    type Unit = Option<(String, String)>;
    /// What the unit attests when it holds none of the guardian's processes.
    fn attested() -> Unit {
        let invocation = "0123456789abcdef0123456789abcdef";
        Some((invocation.into(), "aq-node@t.service".into()))
    }
    fn unproven(last: &HostObservation, unit: Unit) -> StopUnproven {
        let root = tempfile::tempdir().unwrap();
        let intent = last.guardian.intent.clone();
        let gone = root.path().join("gone");
        let e = recover_stopped_with(&gone, &intent, Some(last), NOW, |_| unit).unwrap_err();
        e.downcast::<StopUnproven>().unwrap()
    }
    /// The supervisor's ruling on the proof format: a lost guardian is never reported
    /// stopped with values it did not observe. The outside proof is found from real facts (a
    /// changed boot id; the unit holding none of its processes) and named, and the stop stays
    /// unreported until a stop contract with a proof kind exists.
    #[test]
    fn a_lost_guardian_is_never_reported_stopped_and_its_outside_proof_is_named() {
        let rebooted = unproven(&running(OLD, 500), None);
        assert_eq!(
            rebooted.proof,
            Some(StopProof::BootChanged {
                old_boot_id: OLD.parse().unwrap(),
                new_boot_id: NOW.parse().unwrap(),
            })
        );
        assert!(rebooted.to_string().contains("boot_changed"), "{rebooted}");
        // R15: asked on every recovery pass, so a proof that does not hold yet holds later.
        let waiting = unproven(&running(NOW, 500), None);
        assert!(waiting.proof.is_none(), "its unit still holds a stranger");
        assert!(waiting.to_string().contains("checked again"), "{waiting}");
        let torn = unproven(&running(NOW, 500), attested());
        assert_eq!(
            torn.proof.as_ref().map(StopProof::kind),
            Some("cgroup_teardown")
        );
        assert_eq!(running(NOW, 500).phase, HostPhase::Running);
    }
    /// The unit is asked only about a guardian whose own process is gone: one that runs, one
    /// that exited and was not reaped yet, and a pid that now names another process.
    #[test]
    fn only_a_guardian_whose_process_is_gone_can_be_proven_by_its_unit() {
        let own = ownership::process_evidence(std::process::id()).unwrap();
        assert!(!gone(&own), "it runs");
        let reused = ProcessEvidence {
            start_ticks: own.start_ticks + 1,
            ..own.clone()
        };
        assert!(gone(&reused), "the pid names another process");
        let mut child = std::process::Command::new("true").spawn().unwrap();
        let exited = ownership::process_evidence(child.id()).unwrap();
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        let flags = libc::WEXITED | libc::WNOWAIT;
        // Returns once the child exited and leaves it unreaped.
        assert_eq!(
            unsafe { libc::waitid(libc::P_PID, child.id(), &mut info, flags) },
            0
        );
        assert!(gone(&exited), "exited, not reaped");
        child.wait().unwrap();
        assert!(gone(&exited), "reaped: the pid is free");
        attest_from_own_unit();
        let mut alive = guardian(NOW, own.start_ticks);
        (alive.process, alive.pid_namespace) = (own, supervisor::machine().unwrap().1);
        assert_eq!(unit_proof(&alive), None);
    }
    #[test]
    fn an_agent_that_outlived_its_guardian_still_runs() {
        let root = tempfile::tempdir().unwrap();
        let (boot, namespace) = supervisor::machine().unwrap();
        let mut state = running(&boot, 500);
        // No process has this pid: the guardian is dead.
        state.guardian.process.pid = 4_000_000_000;
        state.guardian.pid_namespace = namespace;
        let directory = root
            .path()
            .join(state.guardian.intent.launch_id.to_string());
        std::fs::create_dir(&directory).unwrap();
        let mut any_running = |pane: ProcessEvidence| {
            state.pane.as_mut().unwrap().pane = pane;
            let write = |name, bytes| std::fs::write(directory.join(name), bytes).unwrap();
            write(
                "identity.json",
                serde_json::to_vec(&state.guardian).unwrap(),
            );
            write("state.json", serde_json::to_vec(&state).unwrap());
            SessionHost::any_running(root.path())
        };
        let own = ownership::process_evidence(std::process::id()).unwrap();
        let reused = ProcessEvidence {
            start_ticks: own.start_ticks + 1,
            ..own.clone()
        };
        assert!(any_running(own));
        assert!(!any_running(reused));
    }
    #[test]
    fn recovery_uses_stored_observation_only_when_journal_observation_is_absent() {
        let root = tempfile::tempdir().unwrap();
        let stored = running(OLD, 500);
        let intent = &stored.guardian.intent;
        let directory = root.path().join(intent.launch_id.to_string());
        std::fs::create_dir(&directory).unwrap();
        let state_path = directory.join("state.json");
        std::fs::write(&state_path, serde_json::to_vec(&stored).unwrap()).unwrap();
        let recover = |last| {
            recover_stopped_with(root.path(), intent, last, NOW, |_| attested())
                .unwrap_err()
                .downcast::<StopUnproven>()
                .unwrap()
        };
        assert_eq!(
            recover(None).proof.as_ref().map(StopProof::kind),
            Some("boot_changed")
        );
        let journal = running(NOW, 500);
        assert_eq!(
            recover(Some(&journal)).proof.as_ref().map(StopProof::kind),
            Some("cgroup_teardown")
        );
        let mut mismatched = stored.clone();
        mismatched.guardian.intent.launch_id = uuid::Uuid::new_v4();
        assert!(recover(Some(&mismatched)).proof.is_none());
        std::fs::write(&state_path, serde_json::to_vec(&mismatched).unwrap()).unwrap();
        assert!(recover(None).proof.is_none());
        std::fs::write(&state_path, b"malformed observation").unwrap();
        assert!(recover(None).proof.is_none());
    }
    #[test]
    fn a_proof_needs_a_changed_boot_or_the_units_attestation_on_the_same_boot() {
        let g = guardian(NOW, 500);
        assert_eq!(stop_proof(&g, NOW, |_| None), None);
        let proof = stop_proof(&g, NOW, |_| attested()).unwrap();
        assert_eq!(proof.validate(NOW), Ok(()));
        let never = |_: &GuardianIdentity| panic!("a reboot needs no unit");
        let rebooted = stop_proof(&guardian(OLD, 500), NOW, never).unwrap();
        assert_eq!(rebooted.validate(OLD), Ok(()));
    }
}
