//! A pending write is never committed or discarded during a loss sweep.
use super::*;
use aq_worker::native::journal::Limits;

// A crash between fsync and rename can leave the next revision alongside
// its predecessor. Both must independently pass full recovery validation
// and identify the same unrelated reservation. Never use this on current.
pub(in crate::service) fn unrelated_pending(
    path: &Path,
    node: Uuid,
    attempt: Uuid,
    launch: Uuid,
    limits: &Limits,
) -> Result<()> {
    ensure!(path.canonicalize()? == path, "archive directory changed");
    let dir = own_state_root(path).context("archive locked")?;
    let validate = |member| -> Result<Index> {
        let (state, bytes) = index(path, &dir, MAX_BYTES, node, member)?;
        exclude(&state, node, attempt, Some(launch))?;
        Journal::inspect_snapshot(&bytes, limits).context("native validation")?;
        Ok(state)
    };
    let before = validate(Member::Published).map_err(|e| anyhow::anyhow!("published: {e}"))?;
    let after = validate(Member::Pending).map_err(|e| anyhow::anyhow!("pending: {e}"))?;
    let (id, record) = before.attempts.first_key_value().context("archive empty")?;
    ensure!(
        before.identity == after.identity
            && before.kernel_boot_id == after.kernel_boot_id
            && before.revision.checked_add(1) == Some(after.revision)
            && after
                .attempts
                .get(id)
                .is_some_and(|next| next["reservation"] == record["reservation"]),
        "pending unrelated identity not continuous"
    );
    check_state_root(path, &dir).context("archive changed")
}

// This information is only used in a refusal. Never log journal values,
// file names, parser errors or identifiers from a worker's local archive.
pub(in crate::service) fn describe(
    path: &Path,
    node: Uuid,
    attempt: Uuid,
    launch: Uuid,
    pending: bool,
    limits: &Limits,
) -> Result<String> {
    let dir = own_state_root(path).context("archive locked")?;
    let member = if pending {
        Member::Published
    } else {
        Member::Only
    };
    let (state, raw) = index(path, &dir, MAX_BYTES, node, member)?;
    let class = match Journal::inspect_snapshot(&raw, limits) {
        Ok(_) => "valid",
        Err(e) => match e.downcast_ref::<RecoveryHold>() {
            Some(RecoveryHold("journal_inconsistent", cause))
                if cause.to_string() == "native capacity exhausted" =>
            {
                "capacity"
            }
            Some(RecoveryHold("journal_inconsistent", _)) => "inconsistent",
            Some(RecoveryHold("journal_unreadable: checksum", _)) => "checksum",
            Some(RecoveryHold("journal_unreadable: format", _)) => "format",
            _ => "unreadable",
        },
    };
    let Some(record) = state.attempts.get(&attempt) else {
        return Ok(format!("{class} no match"));
    };
    let host = &record["native_host"];
    let result = &record["result"];
    let same_launch = record["reservation"]["launch_id"] == launch.to_string();
    let mut flags = vec![
        class,
        if same_launch {
            "match"
        } else {
            "launch mismatch"
        },
    ];
    for (key, value) in [
        ("stop", &host["stopped"]),
        ("outbox", &host["terminal"]["stopped"]),
        ("refresh", &host["refresh_terminal"]["stopped"]),
        ("claim", &result["claim"]),
        ("report", &result["report"]),
        ("receipt", &result["receipt"]),
    ] {
        if !value.is_null() {
            flags.push(key);
        }
    }
    Ok(flags.join(" "))
}
