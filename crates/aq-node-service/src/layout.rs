//! Where a profile's configuration, per-slot state and runtime files live.
//!
//! Durable state stays under `state_root`. Every Unix socket, and every directory the session
//! host binds one in, lives under the short `runtime_root` instead: `sun_path` holds 107 bytes
//! and the session host refuses a tmux socket of 104 or more, which no XDG state path under a
//! normal home leaves room for.
use crate::{ServiceConfig, config::valid_profile, enrollment_file::write_private};
use anyhow::{Context, Result, bail, ensure};
use aq_machine_load::AdmissionDeferral;
use std::{
    os::unix::fs::{DirBuilderExt, MetadataExt},
    path::{Path, PathBuf},
};

mod reconciliation;
mod terminal;
pub use terminal::ManagedCheckout;

const ADMISSION_WAIT_FILE: &str = "admission-wait";

/// Publishes a slot's temporary readiness failure for service status and the machine report
/// (`None`: admitted, which clears it). A deferral with the code of the last keeps its
/// `since_ms`, so the report says how long the slot has waited.
pub fn report_admission_wait(current: &Path, deferral: Option<AdmissionDeferral>) {
    let path = current.join(ADMISSION_WAIT_FILE);
    let previous = read_wait(&path);
    let result = match deferral {
        None if previous.is_some() => std::fs::remove_file(&path).map_err(anyhow::Error::from),
        None => return,
        Some(mut deferral) => {
            match &previous {
                Some(p) if p.code == deferral.code => deferral.since_ms = p.since_ms,
                _ => {
                    tracing::warn!(reason = %deferral, "native sandbox admission deferred; rechecking automatically")
                }
            }
            if previous.as_ref() == Some(&deferral) {
                return;
            }
            serde_json::to_vec(&deferral)
                .map_err(anyhow::Error::from)
                .and_then(|bytes| write_private(&path, &bytes))
        }
    };
    if let Err(error) = result {
        tracing::warn!(%error, "could not update sandbox admission status");
    }
}
fn read_wait(path: &Path) -> Option<AdmissionDeferral> {
    serde_json::from_slice(&std::fs::read(path).ok()?).ok()
}

#[derive(Clone)]
pub struct Layout {
    /// None for the machine view; Some(index) for one enrolled node.
    pub node: Option<u32>,
    pub config_dir: PathBuf,
    pub state_root: PathBuf,
    /// `$XDG_RUNTIME_DIR/aq/<profile>`, else `/tmp/aq-<uid>/<profile>`, unless service.toml
    /// sets `runtime_root`.
    pub runtime_root: PathBuf,
}
/// The longest socket path allowed: the session host's tmux check is `< 104`.
pub const MAX_SOCKET_PATH: usize = 103;
/// The sockets a slot's runtime directory holds, relative to it, with a launch id in place of
/// each `*`: aq-git's, and the session host's in a launch directory and a driver directory.
const SLOT_SOCKETS: [&str; 6] = [
    "git.sock",
    "host/*/tmux.sock",
    "host/*/observed-gate.sock",
    "host/*/terminal-reader.sock",
    "host/*/terminal-viewer.sock",
    "host/driver-*/tmux.sock",
];
/// Refuses a runtime root under which any slot's socket path would be too long, naming the
/// longest such path and its length.
pub fn check_socket_paths(runtime_root: &Path, slots: u32) -> Result<()> {
    let launch = uuid::Uuid::nil().to_string();
    let longest = (1..=slots)
        .flat_map(|slot| {
            let dir = runtime_root.join(slot.to_string());
            SLOT_SOCKETS.map(|s| dir.join(s.replace('*', &launch)))
        })
        .max_by_key(|p| p.as_os_str().len());
    if let Some(path) = longest {
        let len = path.as_os_str().len();
        ensure!(
            len <= MAX_SOCKET_PATH,
            "socket path {} would be {len} bytes, over the {MAX_SOCKET_PATH}-byte limit of Unix sockets; use a shorter profile name or set a shorter runtime_root in service.toml",
            path.display()
        );
    }
    Ok(())
}
/// `$XDG_RUNTIME_DIR/aq/<profile>` when XDG_RUNTIME_DIR is set (and absolute), else
/// `/tmp/aq-<uid>/<profile>`.
pub fn default_runtime_root(profile: &str) -> PathBuf {
    match std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from) {
        Some(dir) if dir.is_absolute() => dir.join("aq").join(profile),
        _ => PathBuf::from(format!("/tmp/aq-{}", unsafe { libc::geteuid() })).join(profile),
    }
}
/// Creates `path` (0700) when missing, then requires a real directory (not a symlink) owned by
/// this user without any of the `refused` mode bits.
fn owned_dir(path: &Path, refused: u32) -> Result<()> {
    match std::fs::DirBuilder::new().mode(0o700).create(path) {
        Err(e) if e.kind() != std::io::ErrorKind::AlreadyExists => {
            return Err(e).with_context(|| format!("create {}", path.display()));
        }
        _ => {}
    }
    let m = std::fs::symlink_metadata(path).with_context(|| format!("stat {}", path.display()))?;
    ensure!(
        m.file_type().is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & refused == 0,
        "{} must be a directory (not a symlink) owned by this user, mode {}",
        path.display(),
        if refused == 0o077 {
            "0700"
        } else {
            "0700 or 0755"
        }
    );
    Ok(())
}
fn owned_private_dir(path: &Path) -> Result<()> {
    owned_dir(path, 0o077)
}
fn xdg(var: &str, fallback: &str) -> Result<PathBuf> {
    if let Some(v) = std::env::var_os(var).filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(v));
    }
    let home = std::env::var_os("HOME").filter(|v| !v.is_empty());
    Ok(PathBuf::from(home.context("HOME is not set")?).join(fallback))
}
fn private_dir(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}
fn wipe_materials(current: &Path) -> Result<()> {
    let materials = match std::fs::read_dir(current.join("materials")) {
        Ok(materials) => materials,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e).context("list slot materials for wiping"),
    };
    for entry in materials {
        let entry = entry?;
        match std::fs::remove_file(entry.path().join("material.bin")) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => bail!("wipe material in {}: {e}", entry.path().display()),
        }
    }
    Ok(())
}
impl Layout {
    pub fn for_profile(profile: &str) -> Result<Self> {
        ensure!(valid_profile(profile), "invalid profile name");
        let tail = Path::new("agent-q/service").join(profile);
        Ok(Self {
            node: None,
            config_dir: xdg("XDG_CONFIG_HOME", ".config")?.join(&tail),
            state_root: xdg("XDG_STATE_HOME", ".local/state")?.join(&tail),
            runtime_root: default_runtime_root(profile),
        })
    }
    /// The layout `service.toml` in `config_dir` describes: its state and runtime roots.
    pub fn for_service(config_dir: &Path, config: &ServiceConfig) -> Self {
        Self {
            node: None,
            config_dir: config_dir.to_path_buf(),
            state_root: config.state_root.clone(),
            runtime_root: config.runtime_root(),
        }
    }
    /// A node keeps its legacy enrollment and slot-1 state; additional slots have no credential.
    pub fn for_node(&self, node: u32) -> Self {
        Self {
            node: Some(node),
            ..self.clone()
        }
    }
    pub fn check_slots(&self, slots: u32) -> Result<()> {
        for slot in 1..=slots {
            let launch = uuid::Uuid::nil().to_string();
            for suffix in SLOT_SOCKETS {
                let path = self.slot_runtime(slot).join(suffix.replace('*', &launch));
                ensure!(
                    path.as_os_str().len() <= MAX_SOCKET_PATH,
                    "socket path {} exceeds {MAX_SOCKET_PATH} bytes; shorten runtime_root",
                    path.display()
                );
            }
        }
        Ok(())
    }
    /// Slots with durable state, including slots above a newly lowered count.
    pub fn existing_slots(&self) -> Vec<u32> {
        let Some(node) = self.node else { return vec![] };
        let root = self
            .state_root
            .join("nodes")
            .join(node.to_string())
            .join("slots");
        let mut slots = vec![1];
        if let Ok(entries) = std::fs::read_dir(root) {
            slots.extend(
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                    .filter(|s| (2..=aq_protocol::MAX_NODE_SLOTS).contains(s)),
            );
        }
        slots
    }
    /// Enrolled nodes on disk, including nodes retired by lowering the machine's count.
    pub fn enrolled_nodes(&self) -> Vec<u32> {
        let mut nodes = vec![];
        if let Ok(entries) = std::fs::read_dir(self.config_dir.join("slots")) {
            nodes.extend(
                entries
                    .flatten()
                    .filter_map(|e| e.file_name().to_str()?.parse::<u32>().ok())
                    .filter(|n| (1..=aq_protocol::MAX_MACHINE_SLOTS).contains(n)),
            );
        }
        nodes.sort_unstable();
        nodes
    }
    /// Creates the runtime root and its parent when missing (0700) and checks both: owned by
    /// this user, the root private and the parent writable only by this user, and no symlink
    /// anywhere (the root is its own canonical path).
    pub fn prepare_runtime(&self) -> Result<()> {
        let parent = self
            .runtime_root
            .parent()
            .context("runtime_root has no parent")?;
        owned_dir(parent, 0o022)?;
        owned_private_dir(&self.runtime_root)?;
        ensure!(
            std::fs::canonicalize(&self.runtime_root)? == self.runtime_root,
            "runtime_root {} must not pass through a symlink",
            self.runtime_root.display()
        );
        Ok(())
    }
    /// A slot's runtime directory: `git.sock` and the session host root.
    pub fn slot_runtime(&self, slot: u32) -> PathBuf {
        self.runtime_root.join(match self.node {
            Some(node) if slot > 1 => format!("{node}-{slot}"),
            Some(node) => node.to_string(),
            None => slot.to_string(),
        })
    }
    pub fn git_socket(&self, slot: u32) -> PathBuf {
        self.slot_runtime(slot).join("git.sock")
    }
    /// The session host root of the slot's attempt: `current/host` for an attempt started by a
    /// build that kept it there (its journal and driver directories name that path), else
    /// `<slot runtime>/host`.
    pub fn host_root(&self, slot: u32) -> PathBuf {
        let legacy = self.current(slot).join("host");
        if legacy.is_dir() {
            legacy
        } else {
            self.slot_runtime(slot).join("host")
        }
    }
    /// The slot's runtime directory for recovery: created when missing (after a reboot), never
    /// emptied.
    pub fn slot_runtime_for_recovery(&self, slot: u32) -> Result<PathBuf> {
        self.prepare_runtime()?;
        let dir = self.slot_runtime(slot);
        owned_private_dir(&dir)?;
        Ok(dir)
    }
    fn remove_slot_runtime(&self, slot: u32) -> Result<()> {
        match std::fs::remove_dir_all(self.slot_runtime(slot)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                Err(e).with_context(|| format!("remove {}", self.slot_runtime(slot).display()))
            }
            _ => Ok(()),
        }
    }
    pub fn service_toml(&self) -> PathBuf {
        self.config_dir.join("service.toml")
    }
    pub fn slot_enrollment(&self, slot: u32) -> PathBuf {
        self.config_dir
            .join("slots")
            .join(self.node.unwrap_or(slot).to_string())
            .join("worker.toml")
    }
    pub fn slot_state(&self, slot: u32) -> PathBuf {
        match self.node {
            Some(node) if slot > 1 => self
                .state_root
                .join("nodes")
                .join(node.to_string())
                .join("slots")
                .join(slot.to_string()),
            node => self
                .state_root
                .join("slots")
                .join(node.unwrap_or(slot).to_string()),
        }
    }
    pub fn current(&self, slot: u32) -> PathBuf {
        self.slot_state(slot).join("current")
    }
    pub fn archive_dir(&self, slot: u32) -> PathBuf {
        self.slot_state(slot).join("archive")
    }
    pub fn terminal_custody(&self, slot: u32, attempt: uuid::Uuid, generation: u64) -> PathBuf {
        self.slot_state(slot)
            .join(format!("terminal-{attempt}-{generation}"))
    }
    /// Declines of attempts that failed before launch, kept until the server answers.
    pub fn slot_declines(&self, slot: u32) -> PathBuf {
        self.slot_state(slot).join("declines")
    }
    /// Reports of commits kept on this node instead of pushed, kept until the server answers.
    pub fn slot_kept(&self, slot: u32) -> PathBuf {
        self.slot_state(slot).join("kept")
    }
    /// Present only while the slot's recovery is held for the owner: the reason, which
    /// `service status` reports for the slot.
    pub fn slot_held(&self, slot: u32) -> PathBuf {
        self.slot_state(slot).join("held")
    }
    /// An owner recovery recorded a result in this particular current journal.
    pub fn recovery_recorded(&self, slot: u32) -> PathBuf {
        self.current(slot).join("owner-recovery-recorded")
    }
    /// Why the slot is held, if it is.
    pub fn held_reason(&self, slot: u32) -> Option<String> {
        std::fs::read_to_string(self.slot_held(slot)).ok()
    }
    pub fn admission_wait_reason(&self, slot: u32) -> Option<AdmissionDeferral> {
        read_wait(&self.current(slot).join(ADMISSION_WAIT_FILE))
    }
    /// The machine's sandbox admission deferral: the longest-waiting slot's of any node. A
    /// slot's `current` holds one only while it polls (an ended poll is archived).
    pub fn admission_deferral(&self) -> Option<AdmissionDeferral> {
        let slots = self.enrolled_nodes().into_iter().flat_map(|node| {
            let node = self.for_node(node);
            let slots = node.existing_slots();
            slots
                .into_iter()
                .filter_map(move |slot| node.admission_wait_reason(slot))
        });
        slots.min_by_key(|deferral| deferral.since_ms)
    }
    pub fn machine_json(&self) -> PathBuf {
        self.config_dir.join("machine.json")
    }
    /// Creates current/git and a new, empty slot runtime directory with its host root, all
    /// 0700 (refuses if current exists). What an earlier attempt left in the runtime
    /// directory is removed: its `current` was archived.
    pub fn fresh_current(&self, slot: u32) -> Result<PathBuf> {
        let state = self.slot_state(slot);
        private_dir(&state)?;
        // If a previous process stopped just after detaching current, make
        // that rename durable before this generation can poll.
        std::fs::File::open(state)?.sync_all()?;
        let current = self.current(slot);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&current)
            .with_context(|| format!("create {}", current.display()))?;
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(current.join("git"))?;
        self.prepare_runtime()?;
        self.remove_slot_runtime(slot)?;
        let runtime = self.slot_runtime(slot);
        for dir in [&runtime, &runtime.join("host")] {
            std::fs::DirBuilder::new()
                .mode(0o700)
                .create(dir)
                .with_context(|| format!("create {}", dir.display()))?;
        }
        Ok(current)
    }
    /// Wipes current/materials/*/material.bin, then renames current to
    /// archive/<UTC %Y%m%dT%H%M%SZ>-<4 hex>; writes EMPTY there when `empty`. The slot's
    /// runtime directory (sockets, and the host root with its leased files) is removed.
    pub fn archive_current(&self, slot: u32, empty: bool) -> Result<Option<PathBuf>> {
        let current = self.current(slot);
        if !current.exists() {
            self.remove_slot_runtime(slot)?;
            return Ok(None);
        }
        wipe_materials(&current)?;
        let archive = self.archive_dir(slot);
        private_dir(&archive)?;
        let stamp = chrono::Utc::now().format("%Y%m%dT%H%M%SZ");
        let tag = &uuid::Uuid::new_v4().simple().to_string()[..4];
        let target = archive.join(format!("{stamp}-{tag}"));
        std::fs::rename(&current, &target)
            .with_context(|| format!("archive {}", current.display()))?;
        if empty {
            std::fs::write(target.join("EMPTY"), b"")?;
        }
        self.remove_slot_runtime(slot)?;
        Ok(Some(target))
    }
    /// Deletes archives that contain EMPTY; keeps everything else.
    pub fn prune_empty(&self, slot: u32) -> Result<u32> {
        let Ok(entries) = std::fs::read_dir(self.archive_dir(slot)) else {
            return Ok(0);
        };
        let mut removed = 0;
        for entry in entries.flatten() {
            if entry.path().join("EMPTY").exists() {
                let bytes = crate::disk::bytes(&entry.path());
                std::fs::remove_dir_all(entry.path())?;
                tracing::info!(category="slot_archives", path=%entry.path().display(), bytes,
                    retention_receipt="no_attempt:empty_archive", "reclaimed empty slot archive");
                removed += 1;
            }
        }
        Ok(removed)
    }
    /// Deletes retention-confirmed archives older than `max_age_days`, then the oldest
    /// eligible archives toward `max_mb` MiB. Unknown custody is kept even past either limit.
    pub fn prune_kept(&self, max_age_days: u32, max_mb: u64) -> Result<u32> {
        let mut slots = dirs(&self.state_root.join("slots"));
        for node in dirs(&self.state_root.join("nodes")) {
            slots.extend(dirs(&node.join("slots")));
        }
        // An archive is named <UTC stamp>-<tag>, so names order them by age across slots.
        let mut kept: Vec<(String, PathBuf)> = slots
            .iter()
            .flat_map(|slot| dirs(&slot.join("archive")))
            .filter_map(|path| Some((path.file_name()?.to_str()?.to_owned(), path)))
            .collect();
        kept.sort();
        let cutoff = (chrono::Utc::now() - chrono::Duration::days(max_age_days.into()))
            .format("%Y%m%dT%H%M%SZ")
            .to_string();
        let sizes: Vec<u64> = kept.iter().map(|(_, path)| dir_bytes(path)).collect();
        let mut total: u64 = sizes.iter().sum();
        let mut removed = 0;
        for ((name, path), bytes) in kept.iter().zip(sizes) {
            if *name >= cutoff && total <= max_mb.saturating_mul(1 << 20) {
                break;
            }
            if crate::disk::reclaim_archive(path)? {
                total -= bytes;
                removed += 1;
            }
        }
        Ok(removed)
    }
}
fn dirs(parent: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return vec![];
    };
    entries
        .flatten()
        .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
        .map(|e| e.path())
        .collect()
}
/// Bytes of the files below `dir`; symlinks are not followed.
fn dir_bytes(dir: &Path) -> u64 {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return 0;
    };
    entries
        .flatten()
        .map(|e| match e.metadata() {
            Ok(m) if m.is_dir() => dir_bytes(&e.path()),
            Ok(m) => m.len(),
            Err(_) => 0,
        })
        .sum()
}

/// Writes {"key","label","kind":"local","host_load_file"} (0600, create-new then rename);
/// host_load_file is the Windows host-load file when `wsl`, else null. Label cut to 64 characters.
pub fn write_machine_json(path: &Path, key: &str, label: &str, wsl: bool) -> Result<()> {
    let label: String = label.chars().take(64).collect();
    let host_load_file = wsl.then_some("/mnt/c/ProgramData/agent-q/host-load.json");
    let body = serde_json::json!({"key": key, "label": label, "kind": "local", "host_load_file": host_load_file});
    write_private(path, &serde_json::to_vec_pretty(&body)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::PermissionsExt;
    fn layout(dir: &Path) -> Layout {
        Layout {
            node: None,
            config_dir: dir.join("cfg"),
            state_root: dir.join("state"),
            runtime_root: dir.join("run/p"),
        }
    }
    fn mode(p: &Path) -> u32 {
        std::fs::metadata(p).unwrap().permissions().mode() & 0o777
    }
    #[test]
    fn admission_wait_reason_clears_without_an_owner_release() {
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let current = layout.fresh_current(1).unwrap();
        let short = |available| {
            let mut d =
                AdmissionDeferral::new("sandbox_disk_headroom_unavailable", Some((available, 9)));
            d.since_ms = available;
            d
        };
        report_admission_wait(&current, Some(short(5)));
        assert_eq!(layout.admission_wait_reason(1), Some(short(5)));
        assert_eq!(layout.held_reason(1), None);
        // The same code later keeps its start and takes the new numbers.
        report_admission_wait(&current, Some(short(7)));
        let kept = layout.admission_wait_reason(1).unwrap();
        assert_eq!((kept.since_ms, kept.available_bytes), (5, Some(7)));
        report_admission_wait(&current, None);
        assert_eq!(layout.admission_wait_reason(1), None);
    }
    #[test]
    fn the_machine_deferral_is_the_longest_waiting_slot_of_any_node() {
        let dir = tempfile::tempdir().unwrap();
        let machine = layout(dir.path());
        assert_eq!(machine.admission_deferral(), None);
        for (node, slot, since) in [(1, 1, 30), (2, 2, 10), (2, 1, 20)] {
            std::fs::create_dir_all(machine.config_dir.join(format!("slots/{node}"))).unwrap();
            let current = machine.for_node(node).fresh_current(slot).unwrap();
            let mut deferral = AdmissionDeferral::new("sandbox_daemon_unavailable", None);
            deferral.since_ms = since;
            report_admission_wait(&current, Some(deferral));
        }
        assert_eq!(machine.admission_deferral().unwrap().since_ms, 10);
    }
    #[test]
    fn two_nodes_with_three_agents_have_six_isolated_roots() {
        let dir = tempfile::tempdir().unwrap();
        let machine = layout(dir.path());
        let mut roots = std::collections::HashSet::new();
        let mut sockets = std::collections::HashSet::new();
        let mut hosts = std::collections::HashSet::new();
        for node in 1..=2 {
            let l = machine.for_node(node);
            l.check_slots(3).unwrap();
            for slot in 1..=3 {
                assert_eq!(l.slot_enrollment(slot), machine.slot_enrollment(node));
                assert!(roots.insert(l.fresh_current(slot).unwrap()));
                assert!(sockets.insert(l.git_socket(slot)));
                assert!(hosts.insert(l.host_root(slot)));
            }
            assert_eq!(l.current(1), machine.current(node));
            assert_eq!(l.git_socket(1), machine.git_socket(node));
            assert_eq!(l.existing_slots().len(), 3);
            l.archive_current(2, false).unwrap();
            assert!(l.current(1).is_dir() && l.current(3).is_dir());
        }
        assert_eq!((roots.len(), sockets.len(), hosts.len()), (6, 6, 6));
    }
    #[test]
    fn legacy_nodes_are_preserved_when_machine_count_is_lowered() {
        let dir = tempfile::tempdir().unwrap();
        let machine = layout(dir.path());
        for node in 1..=8 {
            let path = machine.slot_enrollment(node);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, "legacy credential").unwrap();
            assert_eq!(
                machine.for_node(node).slot_enrollment(3),
                machine.slot_enrollment(node)
            );
        }
        assert_eq!(machine.enrolled_nodes(), (1..=8).collect::<Vec<_>>());
        assert!(machine.for_node(2).check_slots(1024).is_ok());
        let mut long = machine.for_node(2);
        long.runtime_root = PathBuf::from(format!("/tmp/{}", "x".repeat(48)));
        assert!(long.check_slots(1024).is_err());
    }
    #[test]
    fn fresh_current_is_private_and_unique() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        let current = l.fresh_current(1).unwrap();
        assert_eq!(
            (
                mode(&current),
                mode(&l.host_root(1)),
                mode(&current.join("git")),
                mode(&l.slot_runtime(1)),
                mode(&l.runtime_root),
            ),
            (0o700, 0o700, 0o700, 0o700, 0o700)
        );
        assert_eq!(l.host_root(1), dir.path().join("run/p/1/host"));
        assert_eq!(l.git_socket(1), dir.path().join("run/p/1/git.sock"));
        assert!(
            !current.join("host").exists(),
            "no socket directory in the state"
        );
        assert!(l.fresh_current(1).is_err());
    }
    /// The runtime directory belongs to `current`: archiving removes it, a fresh attempt
    /// starts with an empty one, and recovery recreates a lost one without emptying it.
    #[test]
    fn runtime_dir_follows_current() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        l.fresh_current(1).unwrap();
        std::fs::write(l.host_root(1).join("leftover"), b"").unwrap();
        l.archive_current(1, true).unwrap().unwrap();
        assert!(!l.slot_runtime(1).exists());
        std::fs::create_dir_all(l.host_root(1)).unwrap();
        std::fs::write(l.host_root(1).join("leftover"), b"").unwrap();
        l.fresh_current(1).unwrap();
        assert!(!l.host_root(1).join("leftover").exists());
        std::fs::write(l.host_root(1).join("kept"), b"").unwrap();
        l.slot_runtime_for_recovery(1).unwrap();
        assert!(l.host_root(1).join("kept").exists());
        std::fs::remove_dir_all(l.slot_runtime(1)).unwrap();
        l.slot_runtime_for_recovery(1).unwrap();
        assert!(l.slot_runtime(1).is_dir() && !l.host_root(1).exists());
        // An attempt of the earlier layout keeps its host root in current.
        std::fs::create_dir(l.current(1).join("host")).unwrap();
        assert_eq!(l.host_root(1), l.current(1).join("host"));
    }
    /// The runtime root is refused when it, or its parent, is a symlink, another mode or not
    /// a directory.
    #[test]
    fn runtime_root_must_be_private_and_real() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        l.prepare_runtime().unwrap();
        std::fs::set_permissions(&l.runtime_root, std::fs::Permissions::from_mode(0o755)).unwrap();
        let e = l.prepare_runtime().unwrap_err().to_string();
        assert!(e.contains("mode 0700"), "{e}");
        std::fs::remove_dir(&l.runtime_root).unwrap();
        std::fs::create_dir(dir.path().join("elsewhere")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("elsewhere"), &l.runtime_root).unwrap();
        let e = l.prepare_runtime().unwrap_err().to_string();
        assert!(e.contains("not a symlink"), "{e}");
        std::fs::remove_file(&l.runtime_root).unwrap();
        std::fs::set_permissions(
            dir.path().join("run"),
            std::fs::Permissions::from_mode(0o777),
        )
        .unwrap();
        assert!(l.prepare_runtime().is_err(), "a parent others can write");
        std::fs::set_permissions(
            dir.path().join("run"),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let moved = Layout {
            runtime_root: dir.path().join("link/p"),
            ..layout(dir.path())
        };
        std::os::unix::fs::symlink(dir.path().join("run"), dir.path().join("link")).unwrap();
        assert!(moved.prepare_runtime().is_err(), "a symlinked parent");
    }
    #[test]
    fn default_runtime_root_is_short_and_per_profile() {
        let root = default_runtime_root("ms1");
        assert!(
            root.ends_with("aq/ms1")
                || root.ends_with(format!("aq-{}/ms1", unsafe { libc::geteuid() }))
        );
        check_socket_paths(&root, 8).unwrap();
    }
    #[test]
    fn archive_wipes_material_and_marks_empty() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        let current = l.fresh_current(2).unwrap();
        std::fs::create_dir_all(current.join("materials/m1")).unwrap();
        std::fs::create_dir_all(current.join("materials/missing")).unwrap();
        std::fs::write(current.join("materials/m1/material.bin"), b"login").unwrap();
        std::fs::write(current.join("journal"), b"j").unwrap();
        let kept = l.archive_current(2, false).unwrap().unwrap();
        assert!(!current.exists() && kept.join("journal").exists());
        assert!(!kept.join("materials/m1/material.bin").exists() && !kept.join("EMPTY").exists());
        l.fresh_current(2).unwrap();
        let empty = l.archive_current(2, true).unwrap().unwrap();
        assert!(empty.join("EMPTY").exists());
        assert_eq!(l.archive_current(2, true).unwrap(), None);
    }
    #[test]
    fn terminal_detach_preserves_the_generation_but_wipes_grant_material() {
        const CUT_ROOT: &str = "AQ_TEST_TERMINAL_DETACH_ROOT";
        const EXIT_AFTER_DETACH: i32 = 75;
        let attempt = uuid::Uuid::from_u128(1);
        if let Some(root) = std::env::var_os(CUT_ROOT) {
            layout(Path::new(&root))
                .detach_terminal(1, attempt, 1, None)
                .unwrap();
            // No new current was created before the process stopped.
            std::process::exit(EXIT_AFTER_DETACH);
        }
        let dir = tempfile::tempdir().unwrap();
        let layout = layout(dir.path());
        let current = layout.fresh_current(1).unwrap();
        let material = "materials/m1/material.bin";
        write_private(&current.join(material), b"test material").unwrap();
        write_private(&current.join("journal/stopped"), b"original journal").unwrap();
        let target = layout.terminal_custody(1, attempt, 1);
        std::fs::create_dir(&target).unwrap();
        assert!(layout.detach_terminal(1, attempt, 1, None).is_err());
        assert!(current.join(material).exists());
        std::fs::remove_dir(&target).unwrap();
        let test_name = format!(
            "{}::terminal_detach_preserves_the_generation_but_wipes_grant_material",
            module_path!().split_once("::").unwrap().1
        );
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &test_name])
            .env(CUT_ROOT, dir.path())
            .output()
            .unwrap();
        assert_eq!(child.status.code(), Some(EXIT_AFTER_DETACH), "{child:?}");
        assert!(!current.exists());
        assert!(!target.join(material).exists());
        assert_eq!(
            std::fs::read(target.join("journal/stopped")).unwrap(),
            b"original journal"
        );
        assert_eq!(layout.fresh_current(1).unwrap(), current);
        assert_eq!(layout.prune_empty(1).unwrap(), 0);
        assert!(target.join("journal/stopped").exists());
    }
    #[test]
    fn archive_stops_before_rename_when_material_wipe_fails() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        let current = l.fresh_current(1).unwrap();
        // A directory at the material path makes remove_file fail even when running as root.
        std::fs::create_dir_all(current.join("materials/m1/material.bin")).unwrap();

        let error = l.archive_current(1, true).unwrap_err();

        assert!(error.to_string().contains("wipe material in"));
        assert!(current.join("materials/m1/material.bin").is_dir());
        assert!(l.slot_runtime(1).is_dir());
        assert!(!l.archive_dir(1).exists());
    }
    #[test]
    fn kept_archives_are_deleted_oldest_first_past_the_age_or_size_limit() {
        let d = tempfile::tempdir().unwrap();
        let l = layout(d.path());
        let archive = |slot: &str, name: &str| {
            let dir = d.path().join("state").join(slot).join("archive").join(name);
            std::fs::create_dir_all(dir.join("git")).unwrap();
            std::fs::write(dir.join("git/pack"), vec![0u8; 1 << 20]).unwrap();
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700)).unwrap();
            crate::disk::seal_archive(
                &dir,
                &[crate::disk::RetainedSource {
                    attempt: uuid::Uuid::new_v4(),
                    receipt: serde_json::json!({"receipt_id":uuid::Uuid::new_v4()}),
                }],
            )
            .unwrap();
            dir
        };
        let old = archive("slots/1", "20200101T000000Z-aaaa");
        let a = archive("nodes/1/slots/3", "29990101T000000Z-bbbb");
        let b = archive("slots/2", "29990102T000000Z-cccc");
        let c = archive("slots/1", "29990103T000000Z-dddd");
        // Within the size limit only the one past the age limit goes.
        assert_eq!(l.prune_kept(14, 100).unwrap(), 1);
        assert!(!old.exists() && a.exists() && b.exists() && c.exists());
        // Three of 1 MiB plus receipt markers exceed 3 MiB: the oldest goes.
        assert_eq!(l.prune_kept(14, 3).unwrap(), 1);
        assert!(!a.exists() && b.exists() && c.exists());
        assert_eq!(l.prune_kept(14, 3).unwrap(), 0);
    }
    #[test]
    fn prune_deletes_only_empty_archives() {
        let dir = tempfile::tempdir().unwrap();
        let l = layout(dir.path());
        l.fresh_current(1).unwrap();
        let kept = l.archive_current(1, false).unwrap().unwrap();
        l.fresh_current(1).unwrap();
        let empty = l.archive_current(1, true).unwrap().unwrap();
        assert_eq!(l.prune_empty(1).unwrap(), 1);
        assert!(kept.exists() && !empty.exists());
    }
    #[test]
    fn machine_json_is_a_machine_config() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("machine.json");
        write_machine_json(&path, "desk", &"x".repeat(80), true).unwrap();
        assert_eq!(mode(&path), 0o600);
        let c = aq_machine_load::MachineConfig::load_optional(&path).unwrap();
        assert_eq!(c.key.as_deref(), Some("desk"));
        assert_eq!(c.label.as_deref().map(str::len), Some(64));
        assert_eq!(
            c.host_load_file.as_deref(),
            Some(Path::new("/mnt/c/ProgramData/agent-q/host-load.json"))
        );
        write_machine_json(&path, "desk", "Desk", false).unwrap();
        assert!(
            aq_machine_load::MachineConfig::load_optional(&path)
                .unwrap()
                .host_load_file
                .is_none()
        );
    }
}
