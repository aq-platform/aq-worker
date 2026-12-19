use super::*;
impl LocalPhaseHost {
    pub fn attempt_id(&self) -> Uuid {
        self.entry.id
    }
    /// The producer for the existing per-attempt channel, scoped to this launch.
    pub fn suspension_checkpoint(
        &self,
    ) -> Result<Option<Arc<crate::hibernation::HarnessCheckpoint>>> {
        let Some(directory) = self
            .claude_driver_dir()
            .map(|p| p.join("suspension"))
            .filter(|p| p.is_dir())
        else {
            return Ok(None);
        };
        let binding = lock(&self.owner)?
            .journal
            .state()
            .attempts
            .get(&self.entry.id)
            .context("native suspension attempt absent")?
            .reservation
            .offer
            .offered
            .lifecycle_binding
            .clone();
        Ok(Some(Arc::new(crate::hibernation::HarnessCheckpoint::open(
            &directory,
            binding,
            vec![],
        )?)))
    }
    pub fn observe(&self) -> Result<HostObservation> {
        lock(&self.entry.physical)?
            .handle
            .as_ref()
            .context("native physical handle absent")?
            .observe()
    }
    /// Extend the host guardian's local permit (never server authority) up to
    /// `until_boot_ms`, which the caller bounds by the server grant. Used by
    /// non-interactive hosts whose local permit is capped at MAX_PERMIT_MS.
    pub fn renew_local(&self, sequence: u64, until_boot_ms: u64) -> Result<()> {
        let intent = lock(&self.entry.history)?
            .as_ref()
            .map(|h| h.intent.clone())
            .context("native launch intent absent")?;
        let now = boot_ns()? / 1_000_000;
        let permit = ExecutionPermit {
            session: intent.binding.session.clone(),
            manifest_digest: intent.binding.launch_manifest_digest.clone(),
            sequence,
            issued_boot_ms: now,
            expires_boot_ms: until_boot_ms
                .min(now + aq_session_host::MAX_PERMIT_MS - 5_000)
                .min(intent.hard_deadline_ns.min(intent.deadline_ns) / 1_000_000),
        };
        lock(&self.entry.physical)?
            .handle
            .as_ref()
            .context("native physical handle absent")?
            .renew(&permit)
    }
    /// MS1 docker-local: the driver's own exit record (`exit.json` in its
    /// private directory), written before it submits the claim. None when the
    /// host is not a Claude docker-local host or the record is absent.
    pub fn claude_driver_succeeded(&self) -> Option<bool> {
        driver_exit_success(&self.claude_driver_dir()?.join("exit.json"))
    }
    /// MS1 docker-local: the driver's private directory, if this is a Claude
    /// docker-local host.
    pub fn claude_driver_dir(&self) -> Option<std::path::PathBuf> {
        if !matches!(self.entry.profile, Some(Profile::ClaudeDocker(_))) {
            return None;
        }
        let intent = lock(&self.entry.history).ok()?.as_ref()?.intent.clone();
        Some(claude_driver_dir(&intent.host_root, intent.launch_id))
    }
}
/// `<host_root>/driver-<launch_id>`: the private directory of one launch.
pub fn claude_driver_dir(host_root: &std::path::Path, launch_id: Uuid) -> std::path::PathBuf {
    host_root.join(format!("driver-{launch_id}"))
}
/// `<driver dir>/transcript`: the harness transcript directory, mounted into the sandbox.
pub fn driver_transcript_dir(driver_dir: &std::path::Path) -> std::path::PathBuf {
    driver_dir.join("transcript")
}
/// The agent turns of a stopped launch, from its transcript directory. None
/// (unknown) for a launch without one, or when it cannot be read.
pub fn agent_turns(host_root: &std::path::Path, launch_id: Uuid) -> Option<u32> {
    let dir = driver_transcript_dir(&claude_driver_dir(host_root, launch_id));
    match aq_handoff_note::agent_turns(&dir) {
        Ok(turns) => Some(turns),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(error) => {
            tracing::warn!(%launch_id, %error, "agent turns unknown: transcript unreadable");
            None
        }
    }
}
/// The last local permit renewal of a launch, in its driver directory: `sequence N renewed`
/// or `sequence N refused: <error>`. Recovery puts it beside a permit-expiry stop.
const PERMIT_RENEWAL: &str = "permit-renewal";
pub fn record_permit_renewal(dir: &std::path::Path, sequence: u64, renewed: &Result<()>) {
    let line = match renewed {
        Ok(()) => format!("sequence {sequence} renewed"),
        Err(e) => {
            let e: String = format!("{e:#}").chars().take(200).collect();
            format!("sequence {sequence} refused: {e}")
        }
    };
    if let Err(e) = std::fs::write(dir.join(PERMIT_RENEWAL), line) {
        tracing::warn!(dir = %dir.display(), "permit renewal not recorded: {e}");
    }
}
/// A host's stop reason; an expired permit also says how its last renewal went, or that none
/// was attempted.
pub fn host_stop_text(dir: &std::path::Path, reason: Option<&str>) -> Option<String> {
    let reason = reason?;
    if reason != "execution permit expired" {
        return Some(reason.to_owned());
    }
    let last = std::fs::read_to_string(dir.join(PERMIT_RENEWAL))
        .map(|line| format!("last renewal: {line}"))
        .unwrap_or_else(|_| "no renewal was attempted".into());
    Some(format!("{reason} ({last})"))
}
/// MS1 review S3a: after the host stopped, the launch's leased token file is
/// removed whatever happened to the driver (it normally deleted it itself).
pub fn wipe_claude_driver_secrets(dir: &std::path::Path) {
    match std::fs::remove_file(dir.join("token")) {
        Ok(()) => tracing::warn!(dir = %dir.display(), "removed a leftover leased token file"),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => tracing::warn!(dir = %dir.display(), "leased token file not removed: {e}"),
    }
}
impl LocalPhaseHost {
    pub fn started_request(&self) -> Result<aq_admission::started::Request> {
        lock(&self.entry.history)?
            .as_ref()
            .and_then(|h| h.running.as_ref())
            .map(|r| r.request.clone())
            .context("native Running history absent")
    }
}
impl HeldLaunchHistory {
    pub fn attempt_id(&self) -> Uuid {
        self.entry.id
    }
}
impl LocalStoppedHistory {
    pub fn attempt_id(&self) -> Uuid {
        self.entry.id
    }
}
#[cfg(test)]
mod permit_renewal_tests {
    use super::*;
    /// P10: a renewal error reaches the stop text of an expired permit, and so the salvage
    /// note the server stores as the failure detail.
    #[test]
    fn an_expired_permit_names_its_last_renewal() {
        let dir = tempfile::tempdir().unwrap();
        let expired = Some("execution permit expired");
        assert_eq!(
            host_stop_text(dir.path(), expired).unwrap(),
            "execution permit expired (no renewal was attempted)"
        );
        record_permit_renewal(dir.path(), 2, &Ok(()));
        record_permit_renewal(
            dir.path(),
            3,
            &Err(anyhow::anyhow!("renewal requires live running session")),
        );
        let text = host_stop_text(dir.path(), expired).unwrap();
        assert_eq!(
            text,
            "execution permit expired (last renewal: sequence 3 refused: renewal requires live running session)"
        );
        let note = aq_handoff_note::salvage_note(
            aq_protocol::HandoffReason::Restart,
            &[],
            Some(&Some(text)),
        );
        assert!(
            note.contains("sequence 3 refused: renewal requires live running session"),
            "{note}"
        );
        assert_eq!(
            host_stop_text(dir.path(), Some("harness pane exited")).as_deref(),
            Some("harness pane exited")
        );
        assert_eq!(host_stop_text(dir.path(), None), None);
    }
}
