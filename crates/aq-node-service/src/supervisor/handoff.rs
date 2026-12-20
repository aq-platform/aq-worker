use super::*;

fn write_marker(path: &Path, reason: HandoffReason) -> Result<()> {
    let body = serde_json::json!({"schema_version": 1, "reason": reason}).to_string();
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
    {
        Ok(mut f) => {
            std::io::Write::write_all(&mut f, body.as_bytes()).context("write handoff marker")
        }
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        Err(e) => Err(e).context("create handoff marker"),
    }
}
/// Writes <driver dir>/handoff (create-new, 0600) for the driver whose driver.json names `attempt`,
/// searching current/host/driver-*/driver.json of `slots`: the slots whose attempt is still
/// running (a kept-for-recovery or held `current` is not). True when written or already present.
pub fn mark_handoff(
    layout: &Layout,
    slots: &[u32],
    attempt: Uuid,
    reason: HandoffReason,
) -> Result<bool> {
    for (dir, id) in driver_dirs(layout, slots) {
        if id == attempt {
            return write_marker(&dir.join(aq_handoff_note::HANDOFF_MARKER), reason).map(|()| true);
        }
    }
    Ok(false)
}
fn driver_dirs(layout: &Layout, slots: &[u32]) -> Vec<(PathBuf, Uuid)> {
    slots
        .iter()
        .flat_map(|slot| driver_dirs_in(&layout.host_root(*slot)))
        .collect()
}
fn driver_dirs_in(host: &Path) -> Vec<(PathBuf, Uuid)> {
    let mut found = Vec::new();
    let Ok(entries) = std::fs::read_dir(host) else {
        return found;
    };
    for entry in entries.flatten() {
        let dir = entry.path();
        if !entry.file_name().to_string_lossy().starts_with("driver-") {
            continue;
        }
        let Ok(bytes) = std::fs::read(dir.join("driver.json")) else {
            continue;
        };
        let id = serde_json::from_slice::<serde_json::Value>(&bytes)
            .ok()
            .and_then(|v| v["owner"]["attempt_id"].as_str()?.parse().ok());
        if let Some(id) = id {
            found.push((dir, id));
        }
    }
    found
}
/// The reason recorded for `attempt` before the cut: the handoff marker in its driver
/// directory under `host_root`; None when there is none.
pub fn recorded_handoff(host_root: &Path, attempt: Uuid) -> Option<HandoffReason> {
    driver_dirs_in(host_root)
        .into_iter()
        .find(|(_, id)| *id == attempt)
        .and_then(|(dir, _)| {
            aq_handoff_note::read_handoff_marker(&dir.join(aq_handoff_note::HANDOFF_MARKER))
        })
}
