use super::*;
use crate::docker_engine::{DaemonStorage, FsStats, Statvfs};
use std::sync::{
    Arc, RwLock,
    atomic::{AtomicU64, Ordering},
};

struct Space {
    reads: AtomicU64,
    short_reads: u64,
}

impl Space {
    fn until(short_reads: u64) -> Self {
        Self {
            reads: AtomicU64::new(0),
            short_reads,
        }
    }
}

impl Statvfs for Space {
    fn statvfs(&self, _: &Path) -> std::io::Result<FsStats> {
        let read = self.reads.fetch_add(1, Ordering::SeqCst);
        Ok(FsStats {
            free_bytes: if read < self.short_reads { 31 } else { 32 },
            ..Default::default()
        })
    }
}

struct Project {
    root: tempfile::TempDir,
    work: tempfile::TempDir,
    config: BuildCacheConfig,
    id: Uuid,
}

impl Project {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let id = Uuid::new_v4();
        let mut config = config(root.path(), id, u64::MAX);
        config.with_node_limits(LiveLimits(Arc::new(RwLock::new(Some(
            aq_protocol::NodeLimits {
                sandbox_headroom_bytes: 32,
                build_cache_keys_kept: 2,
                recovery_pass_limit: None,
            },
        )))));
        Self {
            root,
            id,
            config,
            work: tempfile::tempdir().unwrap(),
        }
    }
    fn open(&self, now: u64) -> Opened {
        self.config
            .slot(self.id, Uuid::new_v4(), "aa")
            .unwrap()
            .open_at(self.work.path(), now)
            .unwrap()
    }
    fn warm(&self) -> (PathBuf, PathBuf) {
        let opened = self.open(1000);
        opened.stamp_at(&[file("a.rs", "main")], 1000).unwrap();
        let generation = subdirs(&opened.variant.join("gen")).unwrap().pop().unwrap();
        (opened.slot.clone(), generation)
    }
    fn sweep(&self, stats: &dyn Statvfs) -> u64 {
        let storage = DaemonStorage {
            graph: self.work.path().into(),
            volumes: None,
        };
        self.config.relieve_pressure(&storage, stats)
    }
}

#[test]
fn one_key_evicts_oldest_idle_first_and_stops_at_the_real_floor() {
    let project = Project::new();
    let oldest = project.open(1000).slot.clone();
    let next = project.open(2000).slot.clone();
    let active = project.open(3000);
    let stats = Space::until(1);
    assert_eq!(project.sweep(&stats), 1);
    assert_eq!(stats.reads.load(Ordering::SeqCst), 2);
    assert!(!oldest.exists());
    assert!(next.exists() && active.slot.exists());
    assert_eq!(project.sweep(&stats), 0);
    assert!(next.exists());
    assert_eq!(project.sweep(&Space::until(10)), 1);
    assert!(active.slot.exists());
}

#[test]
fn only_sealed_unpinned_generations_are_reclaimable_even_in_the_last_key() {
    let project = Project::new();
    let (slot, generation) = project.warm();
    assert_eq!(project.sweep(&Space::until(10)), 1);
    assert!(
        !slot.exists() && generation.exists(),
        "never remove the warm job"
    );
    seal(project.root.path());
    let live = project.open(2000);
    assert_eq!(live.generation.as_ref(), Some(&generation));
    let idle = project.open(3000).slot.clone();
    assert_eq!(project.sweep(&Space::until(10)), 1);
    assert!(!idle.exists() && generation.exists() && live.slot.exists());
    drop(live);
    assert_eq!(project.sweep(&Space::until(10)), 2);
    assert!(!generation.exists());
    let fresh = project.open(4000);
    assert!(fresh.generation.is_none());
}

#[test]
fn pressure_skips_busy_projects_and_contending_sweeps_without_waiting() {
    let project = Project::new();
    let slot = project.open(1000).slot.clone();
    let dir = project.root.path().join(project.id.to_string());
    let guard = lock(&dir.join("lock"), false).unwrap();
    assert_eq!(project.sweep(&Space::until(10)), 0);
    drop(guard);
    let root = project.root.path();
    let guard = lock_file(fs::File::open(root).unwrap(), root, false).unwrap();
    assert_eq!(project.sweep(&Space::until(10)), 0);
    assert!(slot.exists());
    drop(guard);
    assert_eq!(project.sweep(&Space::until(10)), 1);
}

#[test]
fn invalid_overlay_or_missing_or_foreign_lock_cannot_release_a_slot_or_its_base() {
    for case in [
        "traversal",
        "missing",
        "unknown",
        "symlink",
        "unreadable",
        "lock_link",
    ] {
        let project = Project::new();
        let (first, generation) = project.warm();
        seal(project.root.path());
        fs::remove_dir_all(first).unwrap();
        let slot = project.open(2000).slot.clone();
        let pointer = slot.join("gen");
        let lock = slot.join("lock");
        match case {
            "traversal" => fs::write(&pointer, "../../outside").unwrap(),
            "unknown" => fs::write(&pointer, "1234567890000-0123456789abcdef").unwrap(),
            "missing" => fs::remove_file(&lock).unwrap(),
            "symlink" | "lock_link" => {
                let entry = if case == "symlink" { &pointer } else { &lock };
                fs::remove_file(entry).unwrap();
                let external = project.work.path().join("foreign");
                fs::write(&external, "").unwrap();
                std::os::unix::fs::symlink(external, entry).unwrap();
            }
            _ => fs::set_permissions(&lock, fs::Permissions::from_mode(0o000)).unwrap(),
        }
        assert_eq!(project.sweep(&Space::until(10)), 0, "{case}");
        assert!(slot.exists() && generation.exists(), "{case}");
    }
}

#[test]
fn unknown_limits_or_unmeasurable_storage_preserve_caches() {
    struct Failure;
    impl Statvfs for Failure {
        fn statvfs(&self, _: &Path) -> std::io::Result<FsStats> {
            Err(std::io::Error::other("unavailable"))
        }
    }
    let mut project = Project::new();
    let slot = project.open(1000).slot.clone();
    let storage = DaemonStorage {
        graph: project.work.path().join("missing"),
        volumes: None,
    };
    assert_eq!(
        project.config.relieve_pressure(&storage, &Space::until(10)),
        0
    );
    assert_eq!(project.sweep(&Failure), 0);
    project.config.with_node_limits(LiveLimits::default());
    assert_eq!(project.sweep(&Space::until(10)), 0);
    assert!(slot.exists());
}

#[tokio::test]
async fn native_shortfall_rechecks_storage_after_reclaiming_from_a_kept_key() {
    use crate::docker_engine::{DaemonCache, HostStatvfs, PlacementRefusal, admit_reclaiming};
    let mut project = Project::new();
    let slot = project.open(1000).slot.clone();
    project
        .config
        .with_node_limits(LiveLimits(Arc::new(RwLock::new(Some(
            aq_protocol::NodeLimits {
                sandbox_headroom_bytes: u64::MAX,
                build_cache_keys_kept: 2,
                recovery_pass_limit: None,
            },
        )))));
    let daemon = DaemonCache::default();
    let path = project.work.path();
    let storage = DaemonStorage {
        graph: "/proc".into(),
        volumes: Some(path.into()),
    };
    // Real statvfs on the temporary cache volume must still report a shortfall.
    // The initial admission uses the same cached daemon storage with fake stats.
    let stats = Space::until(1);
    let check = || daemon.admit(path, async { Ok(storage.clone()) }, &stats, 32);
    let reclaimed = || daemon.reclaim_build_cache(Some(project.config.clone()));
    assert_eq!(admit_reclaiming(check, reclaimed).await, Ok(()));
    assert!(!slot.exists());
    assert_eq!(stats.reads.load(Ordering::SeqCst), 4);
    let fresh = project.open(2000).slot.clone();
    let broken = DaemonStorage {
        graph: path.join("not-mounted"),
        volumes: Some(path.into()),
    };
    assert_eq!(project.config.relieve_pressure(&broken, &stats), 0);
    let daemon = DaemonCache::default();
    let check = || daemon.admit(path, async { Ok(broken.clone()) }, &HostStatvfs, 32);
    let reclaimed = || daemon.reclaim_build_cache(Some(project.config.clone()));
    assert_eq!(
        admit_reclaiming(check, reclaimed).await,
        Err(PlacementRefusal::StorageUnmeasurable)
    );
    assert!(fresh.exists());
}
