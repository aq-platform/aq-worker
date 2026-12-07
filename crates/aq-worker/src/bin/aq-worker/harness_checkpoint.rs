use anyhow::{Context, Result, ensure};
use aq_lifecycle_protocol::{SummaryClaim, Validate};
use aq_worker::hibernation::suspend::AGENT_CHECKPOINT_MAX_BYTES;
use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    path::PathBuf,
    process::ExitCode,
    time::Duration,
};
use uuid::Uuid;

pub(super) async fn run(wait_id: Uuid) -> ExitCode {
    match submit(wait_id).await {
        Ok(false) => {
            println!("No checkpoint requested for this wait.");
            ExitCode::SUCCESS
        }
        Ok(true) => {
            println!("Checkpoint accepted by the worker. Waiting for suspension.");
            let _ = std::io::stdout().flush();
            // Keep the harness tool call open until the guardian stops it.
            std::future::pending().await
        }
        Err(error) => {
            eprintln!("Harness checkpoint exchange failed: {error}");
            ExitCode::FAILURE
        }
    }
}

async fn submit(wait_id: Uuid) -> Result<bool> {
    ensure!(!wait_id.is_nil(), "wait ID required");
    let channel = std::env::var("AQ_CHANNEL").context("AQ_CHANNEL is required")?;
    let socket = channel
        .strip_prefix("unix:")
        .context("an AQ Unix channel is required")?;
    ensure!(
        std::path::Path::new(socket).is_absolute(),
        "an absolute AQ Unix channel is required"
    );
    let client = reqwest::Client::builder()
        .unix_socket(PathBuf::from(socket))
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(10))
        .build()?;
    let url = format!("http://aq{}", aq_agent_channel::CHECKPOINT_PATH);
    let challenge: Value = client
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    if challenge.is_null() {
        return Ok(false);
    }
    let requested: Uuid =
        serde_json::from_value(challenge["request"]["continuation"]["wait"]["wait_id"].clone())
            .context("invalid checkpoint wait identity")?;
    if requested != wait_id {
        return Ok(false);
    }
    let bytes = tokio::task::spawn_blocking(|| {
        let mut bytes = Vec::new();
        std::io::stdin()
            .lock()
            .take(AGENT_CHECKPOINT_MAX_BYTES + 1)
            .read_to_end(&mut bytes)?;
        Ok::<_, std::io::Error>(bytes)
    })
    .await??;
    ensure!(
        bytes.len() as u64 <= AGENT_CHECKPOINT_MAX_BYTES,
        "checkpoint summary exceeds byte bound"
    );
    let summary: SummaryClaim =
        serde_json::from_slice(&bytes).context("invalid checkpoint summary JSON")?;
    summary.validate()?;
    let response: Value = client
        .post(url)
        .json(&json!({"challenge": challenge, "summary": summary}))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    ensure!(
        response["accepted"] == true,
        "checkpoint acceptance unconfirmed"
    );
    Ok(true)
}
