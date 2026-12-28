use super::*;
impl LocalPhaseHost {
    /// Durable mail state follows this exact host incarnation across readoption.
    pub(crate) fn open_mail(
        &self,
        client: crate::native::http::NativeClient,
    ) -> Result<crate::native::runner::sandbox::mail::MailLoop> {
        let intent = lock(&self.entry.history)?
            .as_ref()
            .context("native mail launch absent")?
            .intent
            .clone();
        crate::native::runner::sandbox::mail::MailLoop::for_node(
            client,
            intent.binding.session,
            &intent
                .host_root
                .join(intent.launch_id.to_string())
                .join("mail"),
        )
    }
    pub(crate) fn mail_input(&self) -> crate::native::runner::sandbox::mail::AttemptInput {
        use crate::native::runner::sandbox::mail::AttemptInput;
        let running = !self.entry.stop.load(Ordering::SeqCst)
            && self
                .observe()
                .is_ok_and(|o| o.phase == aq_session_host::HostPhase::Running);
        let suspension = self.claude_driver_dir().map(|dir| dir.join("suspension"));
        AttemptInput::for_host(running, suspension.as_deref())
    }
    pub(crate) fn check_observation_upload(&self) -> Result<()> {
        let physical = lock(&self.entry.physical)?;
        if physical
            .observation
            .as_ref()
            .is_some_and(|source| source.upload_refused())
        {
            tracing::error!(attempt_id = %self.attempt_id(), reason = "observation_refusal",
                alarm = "observation_upload_stalled", "observation upload recovery window exhausted; stopping blind attempt");
            anyhow::bail!("observation_refusal: observation upload recovery window exhausted");
        }
        Ok(())
    }

    pub fn attempt_id(&self) -> Uuid {
        self.entry.id
    }
    /// The producer for the existing per-attempt channel, scoped to this launch.
    pub fn suspension_checkpoint(
        &self,
    ) -> Result<Option<Arc<crate::hibernation::HarnessCheckpoint>>> {
        Ok(lock(&self.entry.physical)?.suspension.clone())
    }
<<<<<<< HEAD
=======
    /// P18: the service is stopping and this agent keeps running. Its agent channel stops
    /// serving but keeps its directory (the sandbox's mount) for the next start to reopen.
    pub(crate) fn detach_channel(&self) -> Result<()> {
        if let Some(channel) = lock(&self.entry.physical)?.channel.take() {
            channel.detach();
        }
        Ok(())
    }
    /// Keep the existing channel alive through stopped source retention and the
    /// bounded final-message post. The caller drops it before releasing the slot.
    pub(crate) fn take_stopped_comment_channel(
        &self,
    ) -> Result<Option<aq_agent_channel::AgentChannel>> {
        Ok(lock(&self.entry.physical)?.channel.take())
    }
    pub(crate) fn stopped_comment_transcript(&self) -> Option<std::path::PathBuf> {
        if let Some(driver) = self.claude_driver_dir() {
            return Some(driver_transcript_dir(&driver));
        }
        let Profile::Native(_) = self.entry.profile.as_ref()? else {
            return None;
        };
        let intent = lock(&self.entry.history).ok()?.as_ref()?.intent.clone();
        Some(
            intent
                .host_root
                .join(intent.launch_id.to_string())
                .join("codex-home/sessions"),
        )
    }
>>>>>>> refs/remotes/central/main
    pub fn observe(&self) -> Result<HostObservation> {
        lock(&self.entry.physical)?
            .handle
            .as_ref()
            .context("native physical handle absent")?
            .observe()
    }
    /// Extend the host guardian's local permit (never server authority) by the worker's
    /// absence tolerance, bounded by the grant (P16).
    pub fn renew_local(&self, sequence: u64) -> Result<()> {
        let intent = lock(&self.entry.history)?
            .as_ref()
            .map(|h| h.intent.clone())
            .context("native launch intent absent")?;
        let permit = local_permit(
            &intent,
            &self.resources()?,
            sequence,
            boot_ns()? / 1_000_000,
        );
        lock(&self.entry.physical)?
            .handle
            .as_ref()
            .context("native physical handle absent")?
            .renew(&permit)
    }
    /// How often the worker renews the local permit: often enough that a short absence
    /// tolerance never lapses while the worker runs.
    pub fn renewal_interval(&self) -> Result<std::time::Duration> {
        Ok(renewal_interval(&self.resources()?))
    }
    fn resources(&self) -> Result<aq_session_protocol::ResourceLimits> {
        Ok(lock(&self.owner)?
            .journal
            .state()
            .attempts
            .get(&self.entry.id)
            .context("native attempt absent")?
            .reservation
            .offer
            .offered
            .offer
            .manifest
            .resources
            .clone())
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
/// A local permit for `intent`'s host from `now_ms`: the worker's absence tolerance, never
/// past the grant deadline.
pub fn local_permit(
    intent: &NativeLaunchIntent,
    resources: &aq_session_protocol::ResourceLimits,
    sequence: u64,
    now_ms: u64,
) -> ExecutionPermit {
    let deadline_ms = intent.hard_deadline_ns.min(intent.deadline_ns) / 1_000_000;
    ExecutionPermit {
        session: intent.binding.session.clone(),
        manifest_digest: intent.binding.launch_manifest_digest.clone(),
        sequence,
        issued_boot_ms: now_ms,
        expires_boot_ms: resources.permit_until(now_ms, deadline_ms),
    }
}
/// 30 s, or a third of a shorter absence tolerance (at least 1 s).
pub fn renewal_interval(resources: &aq_session_protocol::ResourceLimits) -> std::time::Duration {
    let normal = std::time::Duration::from_secs(30);
    match resources.worker_absence_ms.unwrap_or(0) {
        0 => normal,
        ms => normal.min(std::time::Duration::from_millis((ms / 3).max(1_000))),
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
<<<<<<< HEAD

/// Stop the exact native writer tree from the retained launch history.
pub(crate) fn stop_parking_host(history: &NativeHostHistory) -> Result<HostObservation> {
    let launch = &history.intent;
    let root = RootGuard::open(
        &launch.host_root,
        Some((launch.root_device, launch.root_inode)),
    )?;
    root.verify()?;
    let expected = history
        .host_intent
        .as_ref()
        .context("native host intent absent")?;
    let guardian = history
        .guardian
        .as_ref()
        .context("native guardian identity absent")?;
    let mut host = SessionHost::recover(&launch.host_root, expected)?;
    ensure!(
        &host.observe()?.guardian == guardian,
        "native guardian identity changed"
    );
    host.stop()?;
    host.wait_stopped(std::time::Duration::from_secs(10))?;
    let proof = host.stopped_proof()?;
    ensure!(
        proof.guardian() == guardian,
        "native guardian stop identity changed"
    );
    host.cleanup_private_inputs(&proof)?;
    Ok(proof.observation().clone())
=======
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
>>>>>>> refs/remotes/central/main
}
