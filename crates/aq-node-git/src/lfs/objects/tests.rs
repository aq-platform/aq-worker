use super::*;
use crate::workspaces::LfsEntry;
use std::sync::{
    Arc, Barrier,
    atomic::{AtomicBool, AtomicUsize, Ordering},
};

struct Peer {
    expected: SourceIdentity,
    payload: Vec<u8>,
    downloads: AtomicUsize,
    checks: AtomicUsize,
    revoked: AtomicBool,
    revoke_on_read: bool,
}
impl ObjectTransport for Peer {
    fn authorize(&self, request: &ObjectRequest) -> Result<()> {
        self.checks.fetch_add(1, Ordering::SeqCst);
        ensure!(
            !self.revoked.load(Ordering::SeqCst) && request.source == self.expected,
            "refused"
        );
        Ok(())
    }
    fn open(&self, request: &ObjectRequest) -> Result<Box<dyn Read + '_>> {
        self.authorize(request)?;
        self.downloads.fetch_add(1, Ordering::SeqCst);
        if self.revoke_on_read {
            self.revoked.store(true, Ordering::SeqCst);
        }
        Ok(Box::new(std::io::Cursor::new(&self.payload)))
    }
}
fn fixture() -> (SourceIdentity, LfsManifest, Peer) {
    let source = SourceIdentity {
        repository_id: Uuid::from_u128(1),
        binding_generation: 2,
        checkout_head: "a".repeat(40),
    };
    let payload: Vec<_> = (0..=255u8).cycle().take(1048576).collect();
    let entry = LfsEntry {
        path: "design/brand logo.bin".into(),
        mode: "100644".into(),
        blob_oid: "b".repeat(40),
        sha256: format!("{:x}", Sha256::digest(&payload)),
        size: payload.len() as u64,
    };
    let peer = Peer {
        expected: source.clone(),
        payload,
        downloads: AtomicUsize::new(0),
        checks: AtomicUsize::new(0),
        revoked: AtomicBool::new(false),
        revoke_on_read: false,
    };
    (
        source,
        LfsManifest {
            entries: vec![entry],
        },
        peer,
    )
}
fn repo(root: &Path, source: &SourceIdentity) -> PathBuf {
    root.join(format!("{}.git", source.repository_id))
}
fn acquire_fixture(
    root: &Path,
    source: &SourceIdentity,
    manifest: &LfsManifest,
    peer: &Peer,
) -> Result<VerifiedObjects> {
    acquire(
        &repo(root, source),
        Uuid::from_u128(9),
        source,
        manifest,
        peer,
    )
}

#[test]
fn concurrent_attempts_transfer_once_and_warm_hits_reauthorize() {
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let barrier = Arc::new(Barrier::new(3));
    std::thread::scope(|scope| {
        let mut jobs = Vec::new();
        for attempt in [9, 10] {
            let barrier = barrier.clone();
            let (source, manifest, peer, root) = (&source, &manifest, &peer, root.path());
            jobs.push(scope.spawn(move || {
                barrier.wait();
                let lease = acquire(
                    &repo(root, source),
                    Uuid::from_u128(attempt),
                    source,
                    manifest,
                    peer,
                )
                .unwrap();
                assert_eq!(lease.unique_bytes().unwrap(), 1048576);
                lease.transferred_bytes
            }));
        }
        barrier.wait();
        assert_eq!(
            jobs.into_iter().map(|j| j.join().unwrap()).sum::<u64>(),
            1048576
        );
    });
    let warm = acquire_fixture(root.path(), &source, &manifest, &peer).unwrap();
    let second = acquire_fixture(root.path(), &source, &manifest, &peer).unwrap();
    assert_eq!(second.transferred_bytes, 0);
    assert_eq!(peer.downloads.load(Ordering::SeqCst), 1);
    peer.revoked.store(true, Ordering::SeqCst);
    assert!(acquire_fixture(root.path(), &source, &manifest, &peer).is_err());
    assert!(peer.checks.load(Ordering::SeqCst) >= 6);
    drop(warm);
}

#[test]
fn repository_binding_revision_and_attempt_are_not_cache_authority() {
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    drop(acquire_fixture(root.path(), &source, &manifest, &peer).unwrap());
    for changed in [
        SourceIdentity {
            repository_id: Uuid::from_u128(2),
            ..source.clone()
        },
        SourceIdentity {
            binding_generation: 3,
            ..source.clone()
        },
        SourceIdentity {
            checkout_head: "c".repeat(40),
            ..source.clone()
        },
    ] {
        assert!(acquire_fixture(root.path(), &changed, &manifest, &peer).is_err());
    }
    assert!(
        acquire(
            &repo(root.path(), &source),
            Uuid::nil(),
            &source,
            &manifest,
            &peer
        )
        .is_err()
    );
    assert_eq!(peer.downloads.load(Ordering::SeqCst), 1);
}

#[test]
fn bad_partial_excess_and_revoked_transfers_never_publish() {
    let (source, manifest, _) = fixture();
    for case in 0..4 {
        let root = tempfile::tempdir().unwrap();
        let (_, _, mut peer) = fixture();
        match case {
            0 => peer.payload[0] ^= 1,
            1 => {
                peer.payload.pop();
            }
            2 => peer.payload.push(0),
            _ => peer.revoke_on_read = true,
        }
        assert!(acquire_fixture(root.path(), &source, &manifest, &peer).is_err());
        let repository = repo(root.path(), &source);
        assert!(
            !object_path(&repository, &manifest.entries[0].sha256)
                .unwrap()
                .exists()
        );
        assert_eq!(
            fs::read_dir(repository.join("lfs/incoming"))
                .unwrap()
                .count(),
            0
        );
    }
}

#[test]
fn restart_ignores_incomplete_files_and_corruption_fails_closed() {
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let repository = repo(root.path(), &source);
    directory(&repository.join("lfs/incoming")).unwrap();
    fs::write(repository.join("lfs/incoming/interrupted"), "partial").unwrap();
    drop(acquire_fixture(root.path(), &source, &manifest, &peer).unwrap());
    let path = object_path(&repository, &manifest.entries[0].sha256).unwrap();
    fs::write(&path, vec![0; 1048576]).unwrap();
    assert!(acquire_fixture(root.path(), &source, &manifest, &peer).is_err());
    assert_eq!(peer.downloads.load(Ordering::SeqCst), 1);
    assert_eq!(
        fs::read(repository.join("lfs/incoming/interrupted")).unwrap(),
        b"partial"
    );
}

#[test]
fn eviction_preserves_active_retained_and_unknown_data() {
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let repository = repo(root.path(), &source);
    let lease = acquire_fixture(root.path(), &source, &manifest, &peer).unwrap();
    let candidates = BTreeSet::from([manifest.entries[0].sha256.clone()]);
    assert_eq!(
        evict(&repository, &candidates, &BTreeSet::new()).unwrap(),
        0
    );
    drop(lease);
    assert_eq!(evict(&repository, &candidates, &candidates).unwrap(), 0);
    assert_eq!(
        evict(&repository, &BTreeSet::new(), &BTreeSet::new()).unwrap(),
        0
    );
    assert_eq!(
        evict(&repository, &candidates, &BTreeSet::new()).unwrap(),
        1048576
    );
    assert_eq!(
        evict(&repository, &candidates, &BTreeSet::new()).unwrap(),
        0
    );
}

#[test]
fn eviction_can_proceed_after_lease_drop_while_fork_child_is_alive() {
    use std::{net::Shutdown, os::fd::AsRawFd, os::unix::net::UnixStream};

    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let repository = repo(root.path(), &source);
    let lease = acquire_fixture(root.path(), &source, &manifest, &peer).unwrap();
    let candidates = BTreeSet::from([manifest.entries[0].sha256.clone()]);
    let (parent, child) = UnixStream::pair().unwrap();
    let (parent_fd, child_fd) = (parent.as_raw_fd(), child.as_raw_fd());

    // Hold the inherited descriptor open across both eviction attempts, as in
    // the interval between fork and exec in a parallel subprocess launch.
    let pid = unsafe { libc::fork() };
    assert!(pid >= 0, "fork: {}", std::io::Error::last_os_error());
    if pid == 0 {
        // Only async-signal-safe operations are allowed in this forked child.
        unsafe {
            libc::close(parent_fd);
            let mut byte = 0u8;
            let count = libc::read(child_fd, (&raw mut byte).cast(), 1);
            libc::_exit(i32::from(count != 0));
        }
    }
    drop(child);

    let while_active = evict(&repository, &candidates, &BTreeSet::new());
    drop(lease);
    let after_release = evict(&repository, &candidates, &BTreeSet::new());

    parent.shutdown(Shutdown::Write).unwrap();
    let mut status = 0;
    loop {
        if unsafe { libc::waitpid(pid, &mut status, 0) } == pid {
            break;
        }
        assert_eq!(
            std::io::Error::last_os_error().kind(),
            std::io::ErrorKind::Interrupted
        );
    }
    assert!(libc::WIFEXITED(status) && libc::WEXITSTATUS(status) == 0);
    assert_eq!(while_active.unwrap(), 0);
    assert_eq!(after_release.unwrap(), 1048576);
}

#[test]
fn object_paths_and_conflicting_sizes_are_rejected() {
    let (source, mut manifest, _) = fixture();
    for digest in ["", "../escape", &"F".repeat(64), &"0".repeat(63)] {
        assert!(object_path(Path::new("/unused"), digest).is_err());
    }
    let mut entry = manifest.entries[0].clone();
    entry.path = "second.bin".into();
    entry.size += 1;
    manifest.entries.push(entry);
    assert!(manifest.validate().is_err());
    assert!(
        object_path(
            &repo(Path::new("/unused"), &source),
            &manifest.entries[0].sha256
        )
        .unwrap()
        .ends_with(format!(
            "lfs/objects/{}/{}/{}",
            &manifest.entries[0].sha256[..2],
            &manifest.entries[0].sha256[2..4],
            manifest.entries[0].sha256
        ))
    );
}

#[test]
fn allocation_failure_has_specific_evidence_and_no_published_object() {
    let root = tempfile::tempdir().unwrap();
    let (source, mut manifest, peer) = fixture();
    manifest.entries[0].size = u64::MAX;
    let result = acquire_fixture(root.path(), &source, &manifest, &peer);
    assert!(format!("{:#}", result.err().unwrap()).contains("insufficient space for LFS object"));
    assert!(
        !object_path(&repo(root.path(), &source), &manifest.entries[0].sha256)
            .unwrap()
            .exists()
    );
}

#[test]
fn another_missing_object_can_arrive_while_an_existing_object_is_active() {
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let active = acquire_fixture(root.path(), &source, &manifest, &peer).unwrap();
    let (_, mut other, mut other_peer) = fixture();
    other_peer.payload.push(7);
    other.entries[0].sha256 = format!("{:x}", Sha256::digest(&other_peer.payload));
    other.entries[0].size += 1;
    let arriving = acquire_fixture(root.path(), &source, &other, &other_peer).unwrap();
    assert_eq!(arriving.transferred_bytes, 1048577);
    active.verify(&manifest).unwrap();
    let repository = repo(root.path(), &source);
    let digests = BTreeSet::from([
        manifest.entries[0].sha256.clone(),
        other.entries[0].sha256.clone(),
    ]);
    std::thread::scope(|s| {
        assert_eq!(
            s.spawn(|| evict(&repository, &digests, &BTreeSet::new()).unwrap())
                .join()
                .unwrap(),
            0
        );
    });
}

#[test]
fn interrupted_reader_drops_partial_file_and_retry_recovers() {
    struct Interrupted;
    impl Read for Interrupted {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::new(
                std::io::ErrorKind::ConnectionReset,
                "disconnected",
            ))
        }
    }
    struct Broken<'a>(&'a Peer);
    impl ObjectTransport for Broken<'_> {
        fn authorize(&self, request: &ObjectRequest) -> Result<()> {
            self.0.authorize(request)
        }
        fn open(&self, _: &ObjectRequest) -> Result<Box<dyn Read + '_>> {
            Ok(Box::new(
                std::io::Cursor::new(&self.0.payload[..123]).chain(Interrupted),
            ))
        }
    }
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let repository = repo(root.path(), &source);
    let result = acquire(
        &repository,
        Uuid::from_u128(9),
        &source,
        &manifest,
        &Broken(&peer),
    );
    assert!(format!("{:#}", result.err().unwrap()).contains("LFS object stream interrupted"));
    assert_eq!(
        fs::read_dir(repository.join("lfs/incoming"))
            .unwrap()
            .count(),
        0
    );
    assert!(
        !object_path(&repository, &manifest.entries[0].sha256)
            .unwrap()
            .exists()
    );
    acquire_fixture(root.path(), &source, &manifest, &peer)
        .unwrap()
        .verify(&manifest)
        .unwrap();
}

#[test]
fn cache_aliases_cannot_be_read_or_evicted() {
    use std::os::unix::fs::symlink;
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let repository = repo(root.path(), &source);
    drop(acquire_fixture(root.path(), &source, &manifest, &peer).unwrap());
    let path = object_path(&repository, &manifest.entries[0].sha256).unwrap();
    let outside = root.path().join("outside");
    fs::write(&outside, &peer.payload).unwrap();
    let candidates = BTreeSet::from([manifest.entries[0].sha256.clone()]);
    let verify_alias = || {
        let error = acquire_fixture(root.path(), &source, &manifest, &peer)
            .err()
            .expect("an alias cannot become a cache hit");
        assert!(
            error.to_string().contains("LFS object storage alias"),
            "{error:#}"
        );
        assert!(fs::symlink_metadata(&path).is_ok(), "alias was removed");
        assert_eq!(fs::read(&outside).unwrap(), peer.payload);
    };
    for hard_link in [false, true] {
        fs::remove_file(&path).unwrap();
        if hard_link {
            fs::hard_link(&outside, &path).unwrap();
        } else {
            symlink(&outside, &path).unwrap();
        }
        let lease = RepositoryLock::shared(&repository).unwrap();
        assert_eq!(
            evict(&repository, &candidates, &BTreeSet::new()).unwrap(),
            0
        );
        verify_alias();
        drop(lease);
        let error = evict(&repository, &candidates, &BTreeSet::new()).unwrap_err();
        assert!(
            error.to_string().contains("LFS object storage alias"),
            "{error:#}"
        );
        verify_alias();
    }
}

#[test]
fn durable_pending_pins_survive_restart_and_fail_closed_when_corrupt() {
    let root = tempfile::tempdir().unwrap();
    let (source, manifest, peer) = fixture();
    let repository = repo(root.path(), &source);
    let digest = manifest.entries[0].sha256.clone();
    drop(acquire_fixture(root.path(), &source, &manifest, &peer).unwrap());

    let owner = Uuid::from_u128(42);
    let candidates = BTreeSet::from([digest.clone()]);
    pin_pending(&repository, owner, &candidates).unwrap();
    assert_eq!(pending_pins(&repository).unwrap(), candidates);
    // Even with no active lease and an empty caller pin set, eviction keeps pending copies.
    assert_eq!(
        evict(&repository, &candidates, &BTreeSet::new()).unwrap(),
        0
    );
    assert!(object_path(&repository, &digest).unwrap().is_file());

    // A corrupt pin file fails closed so cleanup cannot remove protected objects.
    let bad_pin = repository.join("lfs/pending/corrupt.json");
    fs::write(&bad_pin, b"not-json").unwrap();
    assert!(evict(&repository, &candidates, &BTreeSet::new()).is_err());
    assert!(object_path(&repository, &digest).unwrap().is_file());
    fs::remove_file(&bad_pin).unwrap();

    // After explicit release, reconstructible objects can be evicted.
    unpin_pending(&repository, owner).unwrap();
    assert!(pending_pins(&repository).unwrap().is_empty());
    assert_eq!(
        evict(&repository, &candidates, &BTreeSet::new()).unwrap(),
        1048576
    );
}
