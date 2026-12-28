//! Best-effort comment evidence, after source retention. No claims are created.
use super::*;
use aq_handoff_note::final_message::{POST_BUDGET, PostStatus};
use std::path::PathBuf;

async fn post(root: Option<PathBuf>, id: Uuid, transcript: Option<PathBuf>) -> PostStatus {
    if root.is_none() {
        return PostStatus::NoChannel;
    }
    let Some(transcript) = transcript else {
        return PostStatus::NoFinalText;
    };
    let post = tokio::task::spawn_blocking(move || {
        aq_handoff_note::final_message::post_from_transcript(root.as_deref(), id, &transcript)
    });
    match tokio::time::timeout(POST_BUDGET, post).await {
        Ok(Ok(status)) => status,
        Ok(Err(_)) => PostStatus::TranscriptUnavailable,
        Err(_) => PostStatus::BudgetSpent,
    }
}

/// Called only with the stop's confirmed retention receipt. The final message
/// cannot create a claim or change the process outcome; failure is report evidence.
pub(in crate::native) async fn complete_report(
    report: &mut codex::UnclaimedStopReport,
    root: Option<PathBuf>,
    transcript: Option<PathBuf>,
) {
    report.final_message = post(root, report.retained.attempt_id, transcript).await;
    report.record();
}

/// Recovery reuses the original identity and channel rules. Opening the channel
/// and posting share one budget; refusal/expiry never holds the source or slot.
pub(super) async fn after_restart(
    worker: &WorkerConfig,
    config: &NativeConfig,
    a: &crate::native::journal::Attempt,
) -> PostStatus {
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = &config.executor
    else {
        return PostStatus::NoChannel;
    };
    if !settings.host.agent_channel.is_required() {
        return PostStatus::NoChannel;
    }
    let Some(host) = &a.native_host else {
        return PostStatus::NoFinalText;
    };
    let id = host.intent.binding.attempt_id;
    let transcript = crate::native::launch::driver_transcript_dir(
        &crate::native::launch::claude_driver_dir(&host.intent.host_root, host.intent.launch_id),
    );
    let aq_session_protocol::SessionIdentity::Remote {
        node_id,
        boot_id,
        attempt_id,
        session_id,
        assignment_generation,
    } = host.intent.binding.session
    else {
        return PostStatus::NoChannel;
    };
    let attempt = aq_agent_channel::AttemptIdentity {
        node_id,
        boot_id,
        attempt_id,
        session_id,
        generation: assignment_generation,
    };
    let root = settings.host.channel_root();
    let left_ms = host
        .intent
        .deadline_ns
        .min(host.intent.hard_deadline_ns)
        .saturating_sub(crate::native::http::boot_ns().unwrap_or(u64::MAX))
        / 1_000_000;
    let operation = async {
        let link = aq_agent_channel::NodeLink::new(
            &worker.server_url,
            &worker.credential,
            worker.cf_client_id.as_deref(),
            worker.cf_client_secret.as_deref(),
        )?;
        let channel = link
            .open(
                attempt,
                root.join(id.to_string()),
                aq_handoff_note::now_ms().saturating_add(left_ms),
            )
            .await?;
        let result = post(Some(root), id, Some(transcript)).await;
        drop(channel);
        Ok::<_, anyhow::Error>(result)
    };
    match tokio::time::timeout(POST_BUDGET, operation).await {
        Ok(Ok(status)) => status,
        Ok(Err(_)) => PostStatus::ChannelFailed,
        Err(_) => PostStatus::BudgetSpent,
    }
}
