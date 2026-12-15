//! Check a published identity only. This never opens a writer or returns a
//! recoverable Journal. In particular, it cannot grant permission to execute.
use super::*;
use aq_admission::transport::WorkerIdentity;
use aq_node_service::session::{check_state_root, own_state_root};
use aq_session_protocol::{Digest, LaunchBinding};
use aq_worker::native::journal::{FORMAT, MAX_BYTES, canonical_digest};
use serde::Serialize;
use serde_json::Value;
use std::{
    io::Read,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt},
    },
};

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Snapshot {
    digest: Digest,
    state: Index,
}
#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct Index {
    format: u32,
    identity: WorkerIdentity,
    kernel_boot_id: Uuid,
    revision: u64,
    attempts: BTreeMap<Uuid, Value>,
}

fn read(dir: &fs::File, limit: usize) -> Result<Vec<u8>> {
    let root = PathBuf::from(format!("/proc/self/fd/{}", dir.as_raw_fd()));
    for entry in root.read_dir()? {
        ensure!(
            entry?.file_name() == "journal.json",
            "unexpected journal member"
        );
    }
    let file = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(root.join("journal.json"))?;
    let meta = file.metadata()?;
    ensure!(
        meta.is_file()
            && meta.nlink() == 1
            && meta.mode() & 0o7777 == 0o600
            && meta.uid() == unsafe { libc::geteuid() }
            && meta.len() <= limit as u64,
        "journal bounds"
    );
    let mut bytes = Vec::new();
    file.take(limit as u64 + 1).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= limit, "journal growth");
    Ok(bytes)
}

fn index(path: &Path, dir: &fs::File, limit: usize, node: Uuid) -> Result<Index> {
    check_state_root(path, dir).context("journal directory identity")?;
    let raw = read(dir, limit).context("journal read or bounds")?;
    let snapshot: Snapshot = serde_json::from_slice(&raw).context("journal shape")?;
    // The writer emits canonical sorted JSON. This also rejects duplicate keys.
    let mut canonical = serde_json::to_value(&snapshot)?;
    canonical.sort_all_objects();
    ensure!(
        serde_json::to_vec(&canonical)? == raw
            && canonical_digest(&snapshot.state)? == snapshot.digest,
        "journal seal"
    );
    let state = snapshot.state;
    ensure!(
        state.format == FORMAT
            && state.revision > 0
            && !state.kernel_boot_id.is_nil()
            && state.identity.node_id == node
            && !state.identity.boot_id.is_nil(),
        "journal identity"
    );
    ensure!(
        read(dir, limit).context("journal reread")? == raw,
        "journal changed"
    );
    check_state_root(path, dir).context("journal directory changed")?;
    Ok(state)
}

// On Linux a flock belongs to an open file description. Checking the
// daemon's existing descriptor leaves the live writer's lock untouched.
fn own_writer(dir: &fs::File) -> Result<bool> {
    let target = dir.metadata()?;
    let pid = std::process::id().to_string();
    for entry in fs::read_dir("/proc/self/fd")? {
        let entry = entry?;
        let matches = || {
            fs::metadata(entry.path())
                .is_ok_and(|m| m.dev() == target.dev() && m.ino() == target.ino())
        };
        if !matches() {
            continue;
        }
        let info = Path::new("/proc/self/fdinfo").join(entry.file_name());
        let Ok(info) = fs::read_to_string(info) else {
            continue;
        };
        if info.lines().any(|line| {
            let fields = line.split_whitespace().collect::<Vec<_>>();
            matches!(fields.as_slice(), ["lock:", _, "FLOCK", "ADVISORY", "WRITE", owner, ..] if *owner == pid)
        }) && matches() {
            return Ok(true);
        }
    }
    Ok(false)
}

/// An idle poll retains its exclusive writer lock until an offer arrives.
/// Only this daemon knows its own registration and fences that offer with
/// the inventory gate. Accept exactly a fresh, empty initial snapshot.
pub(super) fn idle(path: &Path, node: Uuid, boot: Uuid) -> Result<()> {
    ensure!(present(&path.join("journal.json"))?, "journal unpublished");
    let dir = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
        .open(path)
        .context("current journal unavailable")?;
    let contended = match fs2::FileExt::try_lock_exclusive(&dir) {
        Ok(()) => false,
        Err(e) if e.kind() == ErrorKind::WouldBlock => true,
        Err(_) => bail!("journal lock error"),
    };
    ensure!(!contended || own_writer(&dir)?, "external journal writer");
    let state = index(path, &dir, 1024, node)?;
    ensure!(!contended || own_writer(&dir)?, "journal writer changed");
    let machine = fs::read_to_string("/proc/sys/kernel/random/boot_id")?;
    ensure!(
        state.identity.boot_id == boot && state.kernel_boot_id.to_string() == machine.trim(),
        "current boot mismatch"
    );
    ensure!(
        state.revision == 1 && state.attempts.is_empty(),
        "current slot occupied"
    );
    Ok(())
}

/// Historical capacity or nested payload checks can change between releases.
/// Require an intact, privately locked, single-slot archive with an exact,
/// different assignment. No archive is ever repaired, opened for replay or deleted.
pub(super) fn unrelated(path: &Path, node: Uuid, candidate: &Candidate) -> Result<()> {
    let dir = own_state_root(path).context("archive locked")?;
    let state = index(path, &dir, MAX_BYTES, node)?;
    ensure!(
        state.revision > 1 && state.attempts.len() == 1,
        "archive assignment count"
    );
    let (id, record) = state.attempts.first_key_value().context("archive empty")?;
    ensure!(*id != candidate.attempt_id, "matching archive");
    let binding: LaunchBinding = serde_json::from_value(
        record["reservation"]["offer"]["offered"]["offer"]["binding"].clone(),
    )
    .context("archive binding shape")?;
    binding.validate().context("archive binding invalid")?;
    let SessionIdentity::Remote {
        node_id, boot_id, ..
    } = binding.session
    else {
        bail!("archive session kind");
    };
    ensure!(
        binding.attempt_id == *id && node_id == node && boot_id == state.identity.boot_id,
        "archive binding mismatch"
    );
    let record = serde_json::to_string(record)?.to_ascii_lowercase();
    ensure!(
        !record.contains(&candidate.attempt_id.to_string())
            && !record.contains(&candidate.guardian.intent.launch_id.to_string()),
        "archive references candidate"
    );
    Ok(())
}
