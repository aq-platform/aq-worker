//! Private, automatically removed storage for worker workspace transfers.
//! Payload memory is constant; only paths and content digests stay in memory.
use super::{BLOCK, Member, TreeEntry, padded};
use anyhow::{Context, Result, ensure};
use sha2::{Digest, Sha256};
use std::{
    io::{Read, Seek, SeekFrom, Write},
    sync::Arc,
};

#[derive(Clone, Debug)]
pub struct Spool {
    file: Arc<tempfile::TempPath>,
    len: u64,
    sha: [u8; 32],
}
impl PartialEq for Spool {
    fn eq(&self, other: &Self) -> bool {
        self.len == other.len && self.sha == other.sha
    }
}
impl Eq for Spool {}
impl Spool {
    pub fn capture(mut input: impl Read) -> Result<Self> {
        let mut file = tempfile::NamedTempFile::new()
            .context("create workspace staging file (check temporary storage)")?;
        let mut hash = Sha256::new();
        let mut len = 0;
        let mut buf = [0; 64 * 1024];
        loop {
            let n = input.read(&mut buf).context("read workspace transfer")?;
            if n == 0 {
                break;
            }
            file.write_all(&buf[..n])
                .context("write workspace staging file (check available temporary storage)")?;
            hash.update(&buf[..n]);
            len += n as u64;
        }
        Ok(Self {
            file: Arc::new(file.into_temp_path()),
            len,
            sha: hash.finalize().into(),
        })
    }
    pub fn reader(&self) -> std::io::Result<std::fs::File> {
        std::fs::File::open(&*self.file)
    }
    pub fn len(&self) -> u64 {
        self.len
    }
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }
    pub fn digest(&self) -> [u8; 32] {
        self.sha
    }
    /// Overlapping windows preserve matches that straddle transport boundaries.
    pub fn scan(&self, overlap: usize, mut visit: impl FnMut(&[u8])) -> Result<()> {
        let mut input = self.reader()?;
        let mut buf = vec![0; 64 * 1024 + overlap];
        let mut held = 0;
        loop {
            let n = input.read(&mut buf[held..])?;
            if n == 0 {
                break;
            }
            let end = held + n;
            visit(&buf[..end]);
            held = end.min(overlap);
            buf.copy_within(end - held..end, 0);
        }
        Ok(())
    }
}

/// Digest of either representation, for copy-back and build-cache identity.
pub fn file_digest(entry: &TreeEntry) -> Option<[u8; 32]> {
    match entry {
        TreeEntry::File { data, .. } => Some(Sha256::digest(data).into()),
        TreeEntry::SpoolFile { data, .. } => Some(data.digest()),
        _ => None,
    }
}
pub fn file_len(entry: &TreeEntry) -> Option<u64> {
    match entry {
        TreeEntry::File { data, .. } => Some(data.len() as u64),
        TreeEntry::SpoolFile { data, .. } => Some(data.len()),
        _ => None,
    }
}
pub fn same(a: &TreeEntry, b: &TreeEntry) -> bool {
    let mode = |e: &TreeEntry| match e {
        TreeEntry::File { mode, .. } | TreeEntry::SpoolFile { mode, .. } => Some(*mode),
        _ => None,
    };
    if let (Some(a_hash), Some(b_hash)) = (file_digest(a), file_digest(b)) {
        a.path() == b.path() && mode(a) == mode(b) && a_hash == b_hash
    } else {
        a == b
    }
}

fn member(out: &mut impl Write, name: &str, value: Member<'_>) -> Result<()> {
    // Reuse the existing writer's GNU long-name policy and headers.
    let mut prefix = Vec::new();
    super::push_member(&mut prefix, name, value);
    out.write_all(&prefix)?;
    Ok(())
}
/// Worker upload archive, kept on disk rather than in an HTTP body buffer.
pub fn archive(
    prefix: &str,
    entries: &[TreeEntry],
    mtime: &dyn Fn(&str) -> u64,
) -> Result<tempfile::NamedTempFile> {
    ensure!(
        !prefix.split('/').any(|p| matches!(p, "" | "..")),
        "tree archive path unsupported"
    );
    let mut out = tempfile::NamedTempFile::new().context("create workspace upload staging file")?;
    let mut acc = String::new();
    for part in prefix.split('/') {
        if !acc.is_empty() {
            acc.push('/');
        }
        acc.push_str(part);
        member(&mut out, &format!("{acc}/"), Member::directory(0o755))?;
    }
    for e in entries {
        ensure!(
            super::valid_relative(e.path()),
            "tree archive path unsupported"
        );
        let name = format!("{prefix}/{}", e.path());
        match e {
            TreeEntry::Dir { mode, .. } => {
                member(&mut out, &format!("{name}/"), Member::directory(*mode))?
            }
            TreeEntry::Symlink { target, .. } => {
                ensure!(target.len() < 100, "tree archive link unsupported");
                member(&mut out, &name, Member::link(0o777, b'2', target))?;
            }
            TreeEntry::File { mode, data, .. } => {
                member(
                    &mut out,
                    &name,
                    Member::file(*mode, data.len(), mtime(e.path())),
                )?;
                out.write_all(data)?;
                out.write_all(&[0; BLOCK][..padded(data.len()) - data.len()])?;
            }
            TreeEntry::SpoolFile { mode, data, .. } => {
                member(
                    &mut out,
                    &name,
                    Member::file(*mode, data.len().try_into()?, mtime(e.path())),
                )?;
                std::io::copy(&mut data.reader()?, &mut out)?;
                out.write_all(
                    &[0; BLOCK]
                        [..((BLOCK as u64 - data.len() % BLOCK as u64) % BLOCK as u64) as usize],
                )?;
            }
        }
    }
    out.write_all(&[0; 2 * BLOCK])?;
    out.seek(SeekFrom::Start(0))?;
    Ok(out)
}

/// Read a complete worker directory archive. Metadata goes through the existing
/// parser; regular payloads are spooled without allocating a file-sized buffer.
pub fn read(
    mut input: impl Read,
    container: bool,
    directory: Option<&str>,
) -> Result<Vec<TreeEntry>> {
    use super::reader::{MALFORMED, ReadHeader, TreeReader};
    let mut reader = TreeReader {
        entries: Vec::new(),
        long_name: None,
        remaining: u64::MAX,
        container_root: container,
        expected_directory: directory,
        saw_directory: false,
        skip: |_: &str| false,
    };
    loop {
        let mut block = [0; BLOCK];
        input
            .read_exact(&mut block)
            .context("truncated workspace archive")?;
        if block.iter().all(|b| *b == 0) {
            input
                .read_exact(&mut block)
                .context("truncated workspace archive terminator")?;
            ensure!(
                block.iter().all(|b| *b == 0),
                "invalid workspace archive terminator"
            );
            ensure!(
                directory.is_none() || reader.saw_directory,
                "workspace archive root absent"
            );
            return Ok(reader.entries);
        }
        let h = ReadHeader(&block);
        let size = h.size().ok_or(MALFORMED)?;
        if matches!(h.kind(), b'0' | 0) {
            // Parse the path and mode before accepting payload, including expected root.
            reader.read_entry(&h, &[])?;
            let data = Spool::capture((&mut input).take(size))?;
            ensure!(data.len() == size, "truncated workspace file");
            if let Some(TreeEntry::File { path, mode, .. }) = reader.entries.last() {
                let entry = TreeEntry::SpoolFile {
                    path: path.clone(),
                    mode: *mode,
                    data,
                };
                *reader.entries.last_mut().unwrap() = entry;
            } else {
                anyhow::bail!("workspace archive file outside root");
            }
        } else {
            ensure!(size <= 1024 * 1024, "workspace archive metadata too large");
            let mut data = vec![0; size as usize];
            input
                .read_exact(&mut data)
                .context("truncated workspace metadata")?;
            reader.read_entry(&h, &data)?;
        }
        let padding = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        let copied = std::io::copy(&mut (&mut input).take(padding), &mut std::io::sink())?;
        ensure!(copied == padding, "truncated workspace padding");
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::{
        check_tree_in, collect_streamed, secrets_of_trees, sync_tree, token_leak,
    };
    use std::os::unix::fs::PermissionsExt;

    #[test]
    fn stopped_podman_and_docker_archives_read_as_the_same_tree() {
        // `GET /containers/{id}/archive?path=/aq/work`: Docker (and a running Podman
        // container) name members "work/...", a stopped Podman container "/...".
        fn shaped(root: &str, dir: &str, names: &[&str]) -> Vec<u8> {
            let mut out = Vec::new();
            member(&mut out, root, Member::directory(0o755)).unwrap();
            member(&mut out, &format!("{dir}notes/"), Member::directory(0o700)).unwrap();
            for name in names {
                member(&mut out, &format!("{dir}{name}"), Member::file(0o600, 3, 0)).unwrap();
                out.extend_from_slice(b"hi\n");
                out.extend_from_slice(&[0; BLOCK - 3]);
            }
            out.extend_from_slice(&[0; 2 * BLOCK]);
            out
        }
        let names = ["notes/a.txt", "value.txt"];
        let docker = read(&shaped("work/", "work/", &names)[..], true, Some("work")).unwrap();
        let podman = read(&shaped("/", "/", &names)[..], true, Some("work")).unwrap();
        let paths = |t: &[TreeEntry]| t.iter().map(|e| e.path().to_owned()).collect::<Vec<_>>();
        assert_eq!(paths(&podman), ["notes", "notes/a.txt", "value.txt"]);
        assert_eq!(paths(&podman), paths(&docker));
        for (a, b) in docker.iter().zip(&podman) {
            assert!(same(a, b));
        }
        // The same checks still apply: no escape, no second root.
        for names in [&["../escape"][..], &["notes/../../escape"]] {
            assert!(read(&shaped("/", "/", names)[..], true, Some("work")).is_err());
        }
        let mut twice = shaped("work/", "work/", &names);
        twice.truncate(twice.len() - 2 * BLOCK);
        twice.extend(shaped("/", "/", &names));
        assert!(read(&twice[..], true, Some("work")).is_err());
    }

    #[test]
    fn streamed_copy_back_checks_all_entries_before_writing_and_retries_idempotently() {
        let source = tempfile::tempdir().unwrap();
        std::fs::create_dir(source.path().join("tree")).unwrap();
        for i in 0..8 {
            std::fs::write(source.path().join(format!("tree/{i}")), vec![i; 4096]).unwrap();
        }
        std::fs::write(source.path().join("single"), vec![7; 128 * 1024]).unwrap();
        std::fs::set_permissions(
            source.path().join("single"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        let original = collect_streamed(source.path()).unwrap();
        let encoded = archive("work", &original, &|_| 0).unwrap();
        let mut decoded = read(encoded.as_file(), true, Some("work")).unwrap();
        for (a, b) in original.iter().zip(&decoded) {
            assert!(same(a, b));
        }
        let target = tempfile::tempdir().unwrap();
        std::fs::write(target.path().join("deleted"), "remove me").unwrap();
        decoded.push(TreeEntry::Symlink {
            path: "late".into(),
            target: "/outside".into(),
        });
        assert!(check_tree_in(target.path(), &decoded).is_err());
        assert!(sync_tree(target.path(), &decoded).is_err());
        assert_eq!(
            std::fs::read_to_string(target.path().join("deleted")).unwrap(),
            "remove me"
        );
        assert!(!target.path().join("single").exists());
        decoded.pop();
        let changed = sync_tree(target.path(), &decoded).unwrap();
        assert!(changed.contains(&"deleted".into()));
        assert!(!target.path().join("deleted").exists());
        assert_eq!(
            std::fs::metadata(target.path().join("single"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        let after = collect_streamed(target.path()).unwrap();
        for (a, b) in original.iter().zip(&after) {
            assert!(same(a, b));
        }
        assert!(sync_tree(target.path(), &decoded).unwrap().is_empty());
        // Partial payload, padding and terminators must never yield a usable tree.
        let len = encoded.as_file().metadata().unwrap().len();
        for cutoff in [511, 2049, len - 513, len - 1] {
            assert!(read(encoded.reopen().unwrap().take(cutoff), true, Some("work")).is_err());
        }
    }

    #[test]
    fn streamed_permissions_keep_worker_access_without_rewriting_on_retry() {
        use std::os::unix::fs::MetadataExt;
        let root = tempfile::tempdir().unwrap();
        let entries = [
            TreeEntry::Dir {
                path: "readonly".into(),
                mode: 0o555,
            },
            TreeEntry::SpoolFile {
                path: "readonly/file".into(),
                mode: 0o444,
                data: Spool::capture(&b"retained"[..]).unwrap(),
            },
        ];
        sync_tree(root.path(), &entries).unwrap();
        let file = root.path().join("readonly/file");
        let first = std::fs::metadata(&file).unwrap();
        assert_eq!(
            first.mode() & 0o777,
            0o644,
            "existing worker read/write policy"
        );
        assert_eq!(
            std::fs::metadata(root.path().join("readonly"))
                .unwrap()
                .mode()
                & 0o777,
            0o755
        );
        assert!(sync_tree(root.path(), &entries).unwrap().is_empty());
        let retried = std::fs::metadata(file).unwrap();
        assert_eq!(first.ino(), retried.ino(), "retry did not replace the file");
        assert_eq!(first.modified().unwrap(), retried.modified().unwrap());
    }

    #[test]
    fn streamed_secrets_keep_complete_baseline_identity_across_boundaries() {
        let root = tempfile::tempdir().unwrap();
        let prefix = aq_agent_channel::CREDENTIAL_PREFIX;
        let baseline = format!("{prefix}{}", "a".repeat(150_000));
        let mut bytes = vec![b' '; 64 * 1024 - 2];
        bytes.extend_from_slice(baseline.as_bytes());
        std::fs::write(root.path().join("fixture"), &bytes).unwrap();
        let original = collect_streamed(root.path()).unwrap();
        let login = b"fixture-login-value";
        let secrets = secrets_of_trees(vec![login], original.iter()).unwrap();
        assert!(token_leak(&original, &[], &secrets).is_none());
        let mut new = bytes.clone();
        new.push(b'b');
        std::fs::write(root.path().join("fixture"), new).unwrap();
        assert!(token_leak(&collect_streamed(root.path()).unwrap(), &[], &secrets).is_some());
        let mut exact = vec![b' '; 64 * 1024 - 5];
        exact.extend_from_slice(login);
        std::fs::write(root.path().join("fixture"), exact).unwrap();
        assert!(token_leak(&collect_streamed(root.path()).unwrap(), &[], &secrets).is_some());
        assert!(crate::workspace::credential_shaped(&original));
    }

    #[test]
    fn streamed_hardlinks_share_earlier_payload_and_unsafe_late_paths_are_refused() {
        let mut bytes = super::super::tree_archive(
            "work",
            &[TreeEntry::File {
                path: "first".into(),
                mode: 0o644,
                data: b"hello".to_vec(),
            }],
        )
        .unwrap();
        bytes.truncate(bytes.len() - 1024);
        super::super::push_member(
            &mut bytes,
            "work/second",
            Member::link(0o644, b'1', "work/first"),
        );
        bytes.extend_from_slice(&[0; 1024]);
        let tree = read(bytes.as_slice(), true, Some("work")).unwrap();
        assert_eq!(file_digest(&tree[0]), file_digest(&tree[1]));
        bytes.truncate(bytes.len() - 1024);
        super::super::push_member(&mut bytes, "work/../late", Member::file(0o644, 0, 0));
        bytes.extend_from_slice(&[0; 1024]);
        assert!(read(bytes.as_slice(), true, Some("work")).is_err());
    }

    /// Run separately so the file-size limit never affects another test. The
    /// child simulates ENOSPC using the kernel's per-process output limit.
    #[test]
    fn insufficient_staging_storage_cleans_temporary_files() {
        const CHILD: &str = "AQ_STREAM_STORAGE_CHILD";
        if let Some(dir) = std::env::var_os(CHILD) {
            unsafe {
                libc::signal(libc::SIGXFSZ, libc::SIG_IGN);
                let limit = libc::rlimit {
                    rlim_cur: 4096,
                    rlim_max: 4096,
                };
                assert_eq!(libc::setrlimit(libc::RLIMIT_FSIZE, &limit), 0);
            }
            let failure = Spool::capture(std::io::repeat(7).take(128 * 1024)).unwrap_err();
            assert!(format!("{failure:#}").contains("storage"));
            assert_eq!(std::fs::read_dir(dir).unwrap().count(), 0);
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "tar::spool::tests::insufficient_staging_storage_cleans_temporary_files",
                "--nocapture",
            ])
            .env(CHILD, dir.path())
            .env("TMPDIR", dir.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 0);
    }
}
