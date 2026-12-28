//! P18: a session host still running when the service starts is re-adopted, not stopped. The
//! server is asked whether its attempt is current; while it is, the worker renews the host's
//! permit, serves its channel and takes its result claim, as the launching worker did, until
//! the claim is recorded or the host ends. Recovery then stops the host and reports its result.
//! A host the server closed, or one that died while the worker was away, follows today's
//! recovery (stop and salvage).
use super::*;
use crate::native::{
    journal::launch::{NativeHostHistory, NativeLaunchIntent},
    result::{ReadoptedIntake, ResultStopCause, history::ScopeRecord},
};
use aq_admission_sandbox::{
    sandbox::{LiveSandbox, ReadoptionRequest, ReadoptionResult},
    transport::WorkerIdentity,
};
use aq_session_host::{GuardianIdentity, HostPhase, SessionHost};
use aq_session_protocol::ResourceLimits;
use std::time::Duration;
mod relay;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Authority {
    /// The attempt still holds its task: carry on. It carries the highest terminal output
    /// sequence the server holds for the sandbox, when the server sent one.
    Current(Option<u64>),
    /// The server closed it: stop it.
    Closed,
}

/// An attempt whose re-adoption ended. Held until its host is stopped: the agent takes its
/// recorded claim for refused once no worker owns the intake.
pub struct Readopted {
    _intake: Option<ReadoptedIntake>,
}

/// A retained attempt whose host reached Running and has no recorded stop.
pub(super) struct LiveHost {
    attempt: Uuid,
    intent: NativeLaunchIntent,
    guardian: GuardianIdentity,
    resources: ResourceLimits,
    previous: WorkerIdentity,
    current: WorkerIdentity,
    registration: Option<relay::Registration>,
    /// Absent for an attempt launched without a local result channel.
    scope: Option<ScopeRecord>,
    #[cfg(feature = "project_environments")]
    managed_source: bool,
    /// A continued successor's lifecycle Binding and continuation journal.
    continuation: Option<(aq_lifecycle_protocol::Binding, std::path::PathBuf)>,
}
impl LiveHost {
    fn deadline_ns(&self) -> u64 {
        self.intent.deadline_ns.min(self.intent.hard_deadline_ns)
    }
}

/// Re-adopts `attempt` when its host still runs, this is a later service start than the one
/// that launched it (`current_boot`), and the server answers that the attempt is current. It
/// then keeps the host alive until its claim is recorded, it ends or the server closes the
/// attempt; the caller then recovers it. None leaves the attempt to today's recovery at once.
pub async fn readopt_running(
    worker: &WorkerConfig,
    config: &NativeConfig,
    attempt: Uuid,
    current_boot: Uuid,
) -> Result<Option<Readopted>> {
    let Some(live) = live_host(config, worker.node_id, attempt, current_boot)? else {
        return Ok(None);
    };
    // Only a host whose guardian, tmux and pane are alive and unexpired is re-adopted.
    let Ok(handle) = SessionHost::observe_existing(&live.intent.host_root, &live.guardian) else {
        return Ok(None);
    };
    let client = NativeClient::from_config(worker)?;
    let Authority::Current(through) = ask(&client, &live).await? else {
        tracing::warn!(%attempt, "the server closed this running attempt; it is stopped");
        return Ok(None);
    };
    tracing::warn!(%attempt, "re-adopted a running agent after the service started again");
    // A continued successor resumes forwarding its BootstrapAck from the
    // continuation journal: a journaled ack is resent exactly, never re-read.
    let _forwarding = live.continuation.as_ref().and_then(|(binding, dir)| {
        super::parking::Transport::new(worker)
            .inspect_err(|error| tracing::warn!(%attempt, "successor acknowledgment forwarding unavailable: {error:#}"))
            .ok()
            .map(|transport| transport.forward_acknowledgment(binding.clone(), dir.clone()))
    });
    let relay = relay_output(worker, &handle, &live, through);
    let relaying = async {
        match relay {
            Some(relay) => relay.run().await,
            None => std::future::pending().await,
        }
    };
    let sequence = std::sync::atomic::AtomicU64::new(handle.observe()?.permit_sequence);
    let running = || {
        handle
            .observe()
            .is_ok_and(|s| s.phase == HostPhase::Running)
    };
    let kept = keep_alive(
        crate::native::launch::renewal_interval(&live.resources),
        running,
        || {
            // A sequence a crashed renewal may have taken is skipped, never reused.
            let next = sequence.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let now_ms = crate::native::http::boot_ns().unwrap_or(0) / 1_000_000;
            let permit =
                crate::native::launch::local_permit(&live.intent, &live.resources, next, now_ms);
            let renewed = handle.renew(&permit);
            if let Err(error) = &renewed {
                tracing::warn!(%attempt, "re-adopted host permit renewal refused: {error:#}");
            }
            // Only Claude docker hosts have a driver directory; recovery reads it beside a
            // permit-expiry stop.
            let dir = crate::native::launch::claude_driver_dir(
                &live.intent.host_root,
                live.intent.launch_id,
            );
            if dir.is_dir() {
                crate::native::launch::record_permit_renewal(&dir, next, &renewed);
            }
        },
        || ask(&client, &live),
    );
    let mut session = live.intent.binding.session.clone();
    if let aq_session_protocol::SessionIdentity::Remote { boot_id, .. } = &mut session {
        *boot_id = live.current.boot_id;
    }
    let mut mail = sandbox::mail::MailLoop::for_node(
        client.clone(),
        session,
        &live
            .intent
            .host_root
            .join(live.intent.launch_id.to_string())
            .join("mail"),
    )
    .inspect_err(|_| tracing::warn!("re-adopted mail journal unavailable"))
    .ok();
    let kept = async {
        tokio::select! {
            () = kept => {}
            () = relaying => {}
        }
    };
    let readopted = tokio::select! {
        () = async {
            let Some(mail) = &mut mail else { return std::future::pending::<()>().await; };
            mail.run_inbox(|| {
                let suspended = crate::native::launch::claude_driver_dir(&live.intent.host_root, live.intent.launch_id).join("suspension");
                sandbox::mail::AttemptInput::for_host(
                    running(), Some(&suspended),
                )
            }).await;
        } => unreachable!(),
        readopted = serve_agent(worker, config, &live, running, kept) => readopted,
    };
    if let Some(mail) = &mut mail {
        mail.reject_pending().await;
    }
    Ok(Some(readopted))
}

/// Serves the agent's channel and takes its claim until `kept` ends, the claim is recorded,
/// the host ends or its deadline passes. Dropped before that (the service stops), it leaves the
/// channel directory and the result intake for the next service start.
pub(super) async fn serve_agent(
    worker: &WorkerConfig,
    config: &NativeConfig,
    live: &LiveHost,
    running: impl Fn() -> bool,
    kept: impl std::future::Future<Output = ()>,
) -> Readopted {
    let attempt = live.attempt;
    let (mut channel, mut intake) = (None, None);
    tokio::select! {
        () = kept => {}
        cause = take_claim(worker, config, live, running, &mut intake) => {
            tracing::info!(%attempt, ?cause, "re-adopted agent finished");
        }
        () = async {
            channel = channel_again(worker, config, live).await;
            std::future::pending().await
        } => {}
    }
    if let Some(channel) = channel {
        let _ = channel.stop().await;
    }
    Readopted { _intake: intake }
}

/// The run loop of a launched host, without its launch: a failed look at the claim is said once
/// and looked at again, so it never ends an agent that still works.
async fn take_claim(
    worker: &WorkerConfig,
    config: &NativeConfig,
    live: &LiveHost,
    running: impl Fn() -> bool,
    intake: &mut Option<ReadoptedIntake>,
) -> ResultStopCause {
    let mut said = String::new();
    loop {
        let poll = async {
            let Some(scope) = &live.scope else {
                return Ok(false);
            };
            if intake.is_none() {
                *intake = Some(ReadoptedIntake::open(live.attempt, scope)?);
            }
            (intake.as_ref().context("result intake absent")?)
                .poll(|| own_journal(config, worker.node_id))
        };
        let stop = super::codex::loop_stop_cause(
            false,
            || Ok(crate::native::http::boot_ns()? >= live.deadline_ns()),
            || Ok(running()),
            Some(poll),
        )
        .await;
        match stop {
            Ok(Some(cause)) => return cause,
            Ok(None) => {}
            Err(error) => {
                let error = format!("{error:#}");
                if error != said {
                    tracing::warn!(attempt = %live.attempt, "re-adopted agent's result not taken yet: {error}");
                    said = error;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

/// The agent's `aq` commands reach the server again through its channel, opened in the
/// directory its sandbox has mounted. Until it opens the agent runs on and its calls fail, so
/// an outage at the service start is waited out.
async fn channel_again(
    worker: &WorkerConfig,
    config: &NativeConfig,
    live: &LiveHost,
) -> Option<aq_agent_channel::AgentChannel> {
    let mut tries = 0;
    loop {
        let error = match reopen_channel(worker, config, live).await {
            Ok(channel) => return channel,
            Err(error) => error,
        };
        tracing::warn!(attempt = %live.attempt, tries, "re-adopted agent's channel not reopened: {error:#}");
        let now = crate::native::http::boot_ns().ok()?;
        let wait = aq_node_service::native_transport::unreachable_wait(
            &mut tries,
            live.deadline_ns(),
            now,
        )?;
        tokio::time::sleep(wait).await;
    }
}

/// The terminal output relay, resumed above `through`. Without that sequence the relay
/// cannot continue the server's stream, so nothing is relayed.
fn relay_output(
    worker: &WorkerConfig,
    handle: &aq_session_host::SessionHandle,
    live: &LiveHost,
    through: Option<u64>,
) -> Option<relay::AdoptedRelay> {
    let attempt = live.attempt;
    let Some(through) = through else {
        tracing::warn!(%attempt, "no last_output_sequence for the re-adopted terminal; its output is not relayed");
        return None;
    };
    let opened = (live.registration.clone())
        .context("relay registration unavailable")
        .and_then(|registration| {
            let http = super::claude_docker::node_relay(worker)?;
            relay::AdoptedRelay::open(handle, http, registration, through)
        });
    opened
        .inspect_err(
            |error| tracing::warn!(%attempt, "re-adopted terminal output not relayed: {error:#}"),
        )
        .ok()
}

/// Opens the attempt's agent channel again in its existing directory, under the current
/// boot the server re-adopted the attempt to.
async fn reopen_channel(
    worker: &WorkerConfig,
    config: &NativeConfig,
    live: &LiveHost,
) -> Result<Option<aq_agent_channel::AgentChannel>> {
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor
    else {
        return Ok(None);
    };
    if !settings.host.agent_channel.is_required() {
        return Ok(None);
    }
    let aq_session_protocol::SessionIdentity::Remote {
        node_id,
        attempt_id,
        assignment_generation,
        session_id,
        ..
    } = live.intent.binding.session
    else {
        anyhow::bail!("not a remote node session");
    };
    let identity = aq_agent_channel::AttemptIdentity {
        node_id,
        boot_id: live.current.boot_id,
        attempt_id,
        session_id,
        generation: assignment_generation,
    };
    let left_ms = (live.deadline_ns()).saturating_sub(crate::native::http::boot_ns()?) / 1_000_000;
    let link = aq_agent_channel::NodeLink::new(
        &worker.server_url,
        &worker.credential,
        worker.cf_client_id.as_deref(),
        worker.cf_client_secret.as_deref(),
    )?;
    let directory = settings.host.channel_root().join(attempt_id.to_string());
    let not_after_ms = aq_handoff_note::now_ms().saturating_add(left_ms);
    let mut channel = link.open(identity, directory, not_after_ms).await?;
    channel.keep_directory();
    #[cfg(feature = "project_environments")]
    match (config.git_node(worker), &live.scope) {
        (Some(node), Some(scope)) if !live.managed_source => {
            let owner = crate::backend::Ownership {
                node_id,
                // The sandbox's labels keep the boot that launched it.
                boot_id: live.previous.boot_id,
                attempt_id,
            };
            crate::native::launch::claude_docker::serve_worktree(
                &channel,
                &settings.host.docker_local,
                node,
                (owner, scope.workspace.path.clone()),
                scope.git_author.clone(),
            );
        }
        // shortcut: a managed clone's recorder needs its launch owner; re-create it here if
        // agents of a node without node_git must record commits after a restart.
        _ => tracing::warn!(attempt = %live.attempt, "re-adopted agent cannot record commits"),
    }
    Ok(Some(channel))
}

/// Removes the agent channel directory of an attempt that recovery stops instead of
/// re-adopting; nothing else removes it once its node process is gone.
pub fn forget_agent_channel(config: &NativeConfig, attempt: Uuid) {
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor
    else {
        return;
    };
    let directory = settings.host.channel_root().join(attempt.to_string());
    if let Err(error) = std::fs::remove_dir_all(&directory)
        && error.kind() != std::io::ErrorKind::NotFound
    {
        tracing::warn!(%attempt, "agent channel directory not removed: {error:#}");
    }
}

/// Renews until the host is no longer running, or the server answers that the attempt is
/// closed. An unanswered question changes nothing: the permit's absence tolerance covers it.
pub(crate) async fn keep_alive<F>(
    interval: Duration,
    mut running: impl FnMut() -> bool,
    mut renew: impl FnMut(),
    mut ask: impl FnMut() -> F,
) where
    F: std::future::Future<Output = Result<Authority>>,
{
    while running() {
        renew();
        tokio::time::sleep(interval).await;
        match ask().await {
            Ok(Authority::Closed) => return,
            Ok(Authority::Current(_)) => {}
            Err(error) => tracing::warn!("re-adoption check unanswered: {error:#}"),
        }
    }
}

/// The server's answer for one re-adopted attempt. The slot attempt is named in the
/// existing re-adoption contract: its grant as the permit, its launch as the sandbox.
pub(super) async fn ask(client: &NativeClient, live: &LiveHost) -> Result<Authority> {
    let request = ReadoptionRequest {
        schema_version: 1,
        operation_id: Uuid::new_v4(),
        previous: live.previous.clone(),
        current: live.current.clone(),
        sandboxes: vec![LiveSandbox {
            permit_id: live.intent.grant_id,
            attempt_id: live.attempt,
            grant_generation: live.intent.binding.assignment_generation,
            sandbox_id: live.intent.launch_id,
        }],
    };
    let reply = client.readopt(&request).await?;
    authority(&reply.results, live.intent.launch_id)
}

fn authority(results: &[ReadoptionResult], launch: Uuid) -> Result<Authority> {
    match results {
        [
            ReadoptionResult::Rebound {
                last_output_sequence,
                ..
            },
        ] => Ok(Authority::Current(*last_output_sequence)),
        [ReadoptionResult::Refused { sandbox_id, .. }] if *sandbox_id == launch => {
            Ok(Authority::Closed)
        }
        _ => anyhow::bail!("re-adoption reply does not answer for this attempt"),
    }
}

pub(super) fn live_host(
    config: &NativeConfig,
    node: Uuid,
    attempt: Uuid,
    current_boot: Uuid,
) -> Result<Option<LiveHost>> {
    let (_held, journal) = own_journal(config, node)?;
    let state = journal.state();
    let Some(a) = state.attempts.get(&attempt) else {
        return Ok(None);
    };
    let previous = &state.identity;
    let host = (a.native_host.as_ref()).filter(|h| NativeHostHistory::may_run(h));
    let (Some(host), Some(guardian)) = (host, host.and_then(|h| h.guardian.clone())) else {
        return Ok(None);
    };
    // Launched by this service start: nothing restarted, so there is nothing to re-adopt.
    if previous.boot_id == current_boot || a.result.as_ref().is_some_and(|r| r.report.is_some()) {
        return Ok(None);
    }
    Ok(Some(LiveHost {
        attempt,
        intent: host.intent.clone(),
        guardian,
        resources: a.reservation.offer.offered.offer.manifest.resources.clone(),
        previous: WorkerIdentity {
            node_id: previous.node_id,
            boot_id: previous.boot_id,
        },
        current: WorkerIdentity {
            node_id: previous.node_id,
            boot_id: current_boot,
        },
        registration: crate::native::launch::adopted_registration(a)
            .inspect_err(|error| tracing::warn!(%attempt, "relay registration: {error:#}"))
            .ok(),
        scope: a.result.as_ref().map(|r| r.scope.clone()),
        #[cfg(feature = "project_environments")]
        managed_source: (a.source.as_ref()).is_some_and(|s| s.worktree.is_none()),
        continuation: Some(super::parking::continuation_directory(
            &config.state_dir,
            attempt,
        ))
        .filter(|dir| dir.is_dir())
        .map(|dir| (a.reservation.offer.offered.lifecycle_binding.clone(), dir)),
    }))
}

fn own_journal(
    config: &NativeConfig,
    node: Uuid,
) -> Result<(aq_node_service::owner_lock::OwnerLock, Journal)> {
    let held = aq_node_service::session::own_state_root(&config.state_dir)?;
    let journal = Journal::open(
        &config.state_dir.join("journal"),
        node,
        config.capacity.clone(),
    )?;
    Ok((held, journal))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    /// P18: a re-adopted host is renewed every interval and never stopped while the server
    /// says it is current; it is left when it ends by itself.
    #[tokio::test(start_paused = true)]
    async fn renews_until_the_host_ends() {
        let renewals = Arc::new(Mutex::new(0));
        let turns = Arc::new(Mutex::new(0));
        let (r, t) = (renewals.clone(), turns.clone());
        keep_alive(
            Duration::from_secs(30),
            move || {
                *t.lock().unwrap() += 1;
                *t.lock().unwrap() <= 4 // the harness ends on the fifth look
            },
            move || *r.lock().unwrap() += 1,
            || async { Ok(Authority::Current(None)) },
        )
        .await;
        assert_eq!(*renewals.lock().unwrap(), 4);
    }

    /// An unanswered check keeps the host; a "closed" answer leaves it to the stop.
    #[tokio::test(start_paused = true)]
    async fn a_closed_answer_ends_it_and_an_unanswered_one_does_not() {
        let answers = Arc::new(Mutex::new(vec![
            Ok(Authority::Closed),
            Err(anyhow::anyhow!("server unreachable")),
            Ok(Authority::Current(None)),
        ]));
        let renewals = Arc::new(Mutex::new(0));
        let r = renewals.clone();
        keep_alive(
            Duration::from_secs(30),
            || true,
            move || *r.lock().unwrap() += 1,
            || {
                let next = answers.lock().unwrap().pop().unwrap();
                async move { next }
            },
        )
        .await;
        assert_eq!(*renewals.lock().unwrap(), 3);
    }

    #[test]
    fn refusals_close_and_foreign_answers_are_errors() {
        let launch = Uuid::from_u128(7);
        let refused = |sandbox_id| ReadoptionResult::Refused {
            sandbox_id,
            code: aq_admission_sandbox::sandbox::ReadoptionRefusal::NoCurrentGrant,
        };
        assert_eq!(
            authority(&[refused(launch)], launch).unwrap(),
            Authority::Closed
        );
        assert!(authority(&[refused(Uuid::from_u128(8))], launch).is_err());
        assert!(authority(&[], launch).is_err());
    }
}
