//! Read only. A retained sandbox, volume or journal belongs to ordinary
//! recovery, even if it looks stopped or the worker has since rebooted.
use super::*;
use aq_sandbox_archive::docker_engine::{
    Api, UnixSocketTransport, encode, sandbox_labels::LABEL_ATTEMPT, validate_socket,
};
use aq_worker::{
    backend::docker_local::{API_VERSION, DockerLocalConfig},
    native::journal::Limits,
};
use std::{fs, io::ErrorKind};

use crate::service::journal_snapshot;

pub(super) async fn sandbox_absent(docker: &DockerLocalConfig, attempt: Uuid) -> Result<()> {
    validate_socket(&docker.socket).map_err(anyhow::Error::msg)?;
    let api = Api::new(
        UnixSocketTransport::new(docker.socket.clone()),
        API_VERSION,
        Duration::from_millis(docker.api_timeout_ms),
    );
    // Filter only by attempt across all nodes and boots, including orphaned
    // resources whose other ownership labels no longer validate.
    let filter =
        encode(&serde_json::json!({"label":[format!("{LABEL_ATTEMPT}={attempt}")]}).to_string());
    let containers = api
        .get_json(&format!("/containers/json?all=true&filters={filter}"))
        .await
        .map_err(|_| anyhow::anyhow!("container inventory unavailable"))?;
    ensure!(
        containers.as_array().is_some_and(Vec::is_empty),
        "cannot exclude retained sandbox"
    );
    let volumes = api
        .get_json(&format!("/volumes?filters={filter}"))
        .await
        .map_err(|_| anyhow::anyhow!("volume inventory unavailable"))?;
    ensure!(
        volumes.get("Volumes").is_some_and(empty_list)
            && volumes.get("Warnings").is_none_or(empty_list),
        "cannot exclude retained sandbox work volume"
    );
    Ok(())
}
fn empty_list(value: &serde_json::Value) -> bool {
    value.is_null() || value.as_array().is_some_and(Vec::is_empty)
}

fn present(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == ErrorKind::NotFound => Ok(false),
        Err(e) => Err(e.into()),
    }
}
fn check_directory(path: &Path) -> Result<()> {
    ensure!(
        fs::symlink_metadata(path)?.is_dir() && path.canonicalize()? == path,
        "invalid custody directory"
    );
    Ok(())
}

pub(super) fn check(
    view: &Layout,
    node: Uuid,
    boot: Uuid,
    candidate: &Candidate,
    limits: Limits,
) -> Result<()> {
    let slot = candidate.slot;
    let attempt = candidate.attempt_id;
    let launch = candidate.guardian.intent.launch_id.to_string();
    let state = view.slot_state(slot);
    let current = view.current(slot);
    check_directory(&view.state_root)?;
    if present(&state)? {
        check_directory(&state)?;
        let prefix = format!("terminal-{attempt}-");
        for entry in fs::read_dir(&state)? {
            let name = entry?.file_name();
            ensure!(
                name != "held"
                    && name != ".terminal-moving"
                    && !name.as_encoded_bytes().starts_with(prefix.as_bytes()),
                "held or retained slot"
            );
        }
    }
    ensure!(
        !present(&view.slot_runtime(slot).join("host").join(&launch))?,
        "retained launch"
    );
    let inspect = |root: &Path| -> Result<()> {
        check_directory(root)?;
        let journal = root.join("journal");
        let mut markers = vec![];
        for (name, path) in [
            ("sandbox", preserved_sandbox_record(root, attempt)),
            ("proof", root.join(format!("lost-proof-{attempt}.json"))),
            (
                "request",
                root.join(format!("terminal-retention-{attempt}.request.json")),
            ),
            (
                "receipt",
                root.join(format!("terminal-retention-{attempt}.receipt.json")),
            ),
            ("host", root.join("host").join(&launch)),
            ("result", root.join("result").join(attempt.to_string())),
            (
                "worktree",
                root.join("git/worktrees").join(attempt.to_string()),
            ),
        ] {
            if present(&path)? {
                markers.push(name);
            }
        }
        let pending = present(&journal.join("journal.pending"))?;
        let launch_id = candidate.guardian.intent.launch_id;
        if !markers.is_empty() {
            if pending {
                markers.push("pending");
            }
            let markers = markers.join(",");
            ensure!(root != current, "retained {markers}");
            check_directory(&journal).with_context(|| format!("retained {markers} no journal"))?;
            let detail =
                journal_snapshot::describe(&journal, node, attempt, launch_id, pending, &limits)
                    .unwrap_or_else(|_| "unknown".into());
            bail!("retained {markers} journal={detail}");
        }
        check_directory(&journal).context("journal directory unavailable")?;
        if root == current {
            ensure!(!pending, "pending write");
            return journal_snapshot::confirm_own_idle(&journal, node, boot);
        }
        if pending {
            return journal_snapshot::unrelated_pending(
                &journal, node, attempt, launch_id, &limits,
            );
        }
        match Journal::inspect(&journal, node, limits.clone()) {
            Ok(history) => ensure!(
                !history.attempts.contains_key(&attempt),
                "matching journal retained"
            ),
            Err(error) if error.is::<RecoveryHold>() => {
                journal_snapshot::unrelated(&journal, node, attempt, Some(launch_id))?;
            }
            Err(_) => bail!("archive locked or unreadable"),
        }
        Ok(())
    };
    for archive in [view.archive_dir(slot), view.reconciliation_dir(slot)] {
        if !present(&archive)? {
            continue;
        }
        check_directory(&archive)?;
        for (index, entry) in fs::read_dir(&archive)?.enumerate() {
            ensure!(index < 256, "slot history scan limit");
            inspect(&entry?.path()).map_err(|e| anyhow::anyhow!("archive {index}: {e}"))?;
        }
    }
    if present(&current)? {
        inspect(&current).map_err(|e| anyhow::anyhow!("current: {e}"))?;
    }
    ensure!(!present(&view.slot_held(slot))?, "hold changed");
    Ok(())
}
