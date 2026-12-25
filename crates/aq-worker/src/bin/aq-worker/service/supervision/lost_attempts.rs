//! An absent journal only prompts a search for independent evidence. Only the
//! long-lived daemon can attest what its unit's cgroup holds on this boot.
use super::*;
use aq_protocol::{LostAttemptRelease, LostReason};
use aq_session_host::{GuardianIdentity, lost_guardian::service_stop_proof};
use aq_session_protocol::{SessionIdentity, Validate};
use serde::Deserialize;
use std::time::Duration;

mod custody;
#[cfg(test)]
mod tests;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reply {
    schema_version: u32,
    candidate: Option<Candidate>,
}
#[derive(Deserialize, Clone)]
#[serde(deny_unknown_fields)]
struct Candidate {
    attempt_id: Uuid,
    slot: u32,
    assignment_generation: u64,
    boot_id: Uuid,
    guardian: GuardianIdentity,
}

impl Candidate {
    fn validate(&self, node: Uuid, current_boot: Uuid) -> Result<()> {
        let intent = &self.guardian.intent;
        intent.session.validate()?;
        let SessionIdentity::Remote {
            node_id,
            attempt_id,
            boot_id,
            assignment_generation,
            ..
        } = intent.session
        else {
            bail!("local session cannot be a worker loss")
        };
        ensure!(
            node == node_id
                && self.attempt_id == attempt_id
                && self.boot_id == boot_id
                && self.assignment_generation == assignment_generation
                && boot_id != current_boot
                && !intent.launch_id.is_nil()
                && !self.guardian.nonce.is_nil(),
            "guardian and original assignment disagree"
        );
        Ok(())
    }
}

pub(super) async fn run(
    node: Uuid,
    view: Layout,
    backend: Arc<NativeSlotBackend>,
    link: Arc<ServerLink>,
    mut stop: watch::Receiver<bool>,
) {
    let mut delay = Duration::from_secs(5);
    loop {
        tokio::select! {
            biased;
            _ = stop.wait_for(|v| *v) => return,
            result = async {
                tokio::time::sleep(delay).await;
                check(node, &view, &backend, &link).await
            } => {
                if let Err(error) = result {
                    tracing::warn!(%node, "loss deferred: {error}");
                }
            }
        }
        delay = Duration::from_secs(60);
    }
}

async fn check(
    node: Uuid,
    view: &Layout,
    backend: &NativeSlotBackend,
    link: &ServerLink,
) -> Result<()> {
    let session = &backend.sessions[&node];
    if !session.registered() {
        return Ok(());
    }
    let Some(bytes) = link
        .lost_candidate(session.boot_id)
        .await
        .context("candidate lookup")?
    else {
        return Ok(());
    };
    let reply: Reply = serde_json::from_slice(&bytes).context("invalid loss candidate")?;
    ensure!(reply.schema_version == 1, "unsupported loss schema");
    let Some(candidate) = reply.candidate else {
        return Ok(());
    };
    candidate.validate(node, session.boot_id)?;
    ensure!(
        session.can_check_loss(candidate.slot),
        "slot unavailable before gate"
    );
    let config = backend
        .load_native_config(node)
        .context("native configuration")?;
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = config.executor
    else {
        bail!("local sandbox inventory unavailable")
    };
    let mut limits = config.capacity;
    limits.slots = 1;
    let docker = settings.host.docker_local;
    // Never monopolize the node's inventory gate on a slow daemon or server.
    tokio::time::timeout(
        Duration::from_secs(5),
        verify_and_release(node, session, view, candidate, limits, &docker, link),
    )
    .await
    .context("inventory or release timeout")?
}

async fn verify_and_release(
    node: Uuid,
    session: &NodeSession,
    view: &Layout,
    candidate: Candidate,
    limits: aq_worker::native::journal::Limits,
    docker: &aq_worker::backend::docker_local::DockerLocalConfig,
    link: &ServerLink,
) -> Result<()> {
    let attempt_id = candidate.attempt_id;
    let _guard = session.inventory.gate.lock().await;
    ensure!(
        session.can_check_loss(candidate.slot),
        "slot unavailable at gate"
    );
    custody::sandbox_absent(docker, attempt_id).await?;
    // Check the sealed history after the sandbox round trip, still under the
    // offer gate. Leave every journal to its usual recovery owner.
    let layout = view.clone();
    let boot = session.boot_id;
    let copy = candidate.clone();
    tokio::task::spawn_blocking(move || custody::check(&layout, node, boot, &copy, limits))
        .await??;
    let Some(proof) =
        service_stop_proof(&candidate.guardian).context("guardian evidence unavailable")?
    else {
        tracing::info!(%node, %attempt_id, "no independent lost guardian proof");
        return Ok(());
    };
    proof
        .validate(&candidate.guardian.machine_boot_id)
        .map_err(anyhow::Error::msg)?;
    let reason = LostReason::of(&proof).context("outside stop proof required")?;
    ensure!(
        session.can_check_loss(candidate.slot),
        "slot unavailable after check"
    );
    let request = LostAttemptRelease {
        schema_version: 1,
        attempt_id,
        proof,
    };
    let reply = link
        .release_candidate(boot, &request)
        .await
        .context("release request failed")?;
    ensure!(
        reply.schema_version == 1 && reply.attempt_id == attempt_id && reply.reason == reason,
        "invalid loss acknowledgement"
    );
    tracing::info!(%node, %attempt_id, ?reason, released = reply.released, charged = reply.charged, "lost attempt acknowledged");
    Ok(())
}
