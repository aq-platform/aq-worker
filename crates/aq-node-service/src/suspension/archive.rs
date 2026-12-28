//! Final-source snapshot of a stopped workspace, including the git directory,
//! dirty tracked files and untracked files. This is the worker-side snapshot
//! format until aq-git publishes a dirty/untracked snapshot operation; the
//! suspender only consumes it through `SourceArchive::capture`/`restore`.
use anyhow::{Context, Result, bail};
use base64::Engine as _;
use serde::{Deserialize, Serialize};
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Component, Path};

pub const FORMAT: &str = "aq-hibernation-source-v1";
/// Snapshots larger than this are an explicit hold, never a silent drop.
pub const MAX_SOURCE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct Entry {
    pub path: String,
    pub mode: u32,
    pub data: String,
}
#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct SourceArchive {
    pub format: String,
    pub entries: Vec<Entry>,
}

/// Why a snapshot cannot be taken: always reported as a hold.
#[derive(Debug)]
pub struct Unsupported(pub &'static str);

struct Capture<'a> {
    root: &'a Path,
    entries: Vec<Entry>,
    total: u64,
    directories: Vec<std::path::PathBuf>,
}

impl Capture<'_> {
    fn visit(&mut self, child: std::fs::DirEntry) -> Result<Option<Unsupported>> {
        let path = child.path();
        let kind = child.file_type()?;
        if kind.is_dir() {
            self.directories.push(path);
            return Ok(None);
        }
        if kind.is_symlink() {
            return Ok(Some(Unsupported("unsupported snapshot content: symlink")));
        }
        if !kind.is_file() {
            return Ok(Some(Unsupported(
                "unsupported snapshot content: special file",
            )));
        }
        let meta = child.metadata()?;
        self.total += meta.len();
        if self.total > MAX_SOURCE_BYTES {
            return Ok(Some(Unsupported("source snapshot exceeds size bound")));
        }
        let rel = path
            .strip_prefix(self.root)?
            .to_str()
            .context("non-UTF-8 path")?;
        self.entries.push(Entry {
            path: rel.to_owned(),
            mode: meta.permissions().mode() & 0o777,
            data: base64::engine::general_purpose::STANDARD.encode(std::fs::read(&path)?),
        });
        Ok(None)
    }
}

impl SourceArchive {
    pub fn capture(root: &Path) -> Result<std::result::Result<Self, Unsupported>> {
        let mut capture = Capture {
            root,
            entries: Vec::new(),
            total: 0,
            directories: vec![root.to_owned()],
        };
        while let Some(dir) = capture.directories.pop() {
            let mut children: Vec<_> = std::fs::read_dir(&dir)
                .with_context(|| format!("read {}", dir.display()))?
                .collect::<std::io::Result<_>>()?;
            children.sort_by_key(|child| child.file_name());
            for child in children {
                if let Some(reason) = capture.visit(child)? {
                    return Ok(Err(reason));
                }
            }
        }
        capture.entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Ok(Self {
            format: FORMAT.to_owned(),
            entries: capture.entries,
        }))
    }

    pub fn from_sandbox(
        tree: Vec<aq_sandbox_archive::tar::TreeEntry>,
        contains_credential: impl Fn(&[u8]) -> bool,
    ) -> Result<std::result::Result<Self, Unsupported>> {
        use aq_sandbox_archive::tar::TreeEntry;
        aq_sandbox_archive::workspace::check_tree(&tree)?;
        let mut entries = Vec::new();
        let mut total: u64 = 0;
        for member in tree {
            if contains_credential(member.path().as_bytes()) {
                return Ok(Err(Unsupported("stopped source contains a credential")));
            }
            total = total
                .saturating_add(aq_sandbox_archive::tar::spool::file_len(&member).unwrap_or(0));
            if total > MAX_SOURCE_BYTES {
                return Ok(Err(Unsupported("source snapshot exceeds size bound")));
            }
            let (path, mode, data) = match member {
                TreeEntry::File { path, mode, data } => (path, mode, data),
                TreeEntry::SpoolFile { path, mode, data } => {
                    let mut bytes = Vec::new();
                    data.reader()?
                        .take(MAX_SOURCE_BYTES + 1)
                        .read_to_end(&mut bytes)?;
                    (path, mode, bytes)
                }
                TreeEntry::Dir { .. } => continue,
                TreeEntry::Symlink { .. } => {
                    return Ok(Err(Unsupported("unsupported snapshot content: symlink")));
                }
            };
            if contains_credential(&data) {
                return Ok(Err(Unsupported("stopped source contains a credential")));
            }
            entries.push(Entry {
                path,
                mode,
                data: base64::engine::general_purpose::STANDARD.encode(data),
            });
        }
        entries.sort_by(|a, b| a.path.cmp(&b.path));
        Ok(Ok(Self {
            format: FORMAT.to_owned(),
            entries,
        }))
    }

    pub fn decoded(&self) -> Result<Vec<(&str, Vec<u8>)>> {
        self.entries
            .iter()
            .map(|e| {
                Ok((
                    e.path.as_str(),
                    base64::engine::general_purpose::STANDARD.decode(&e.data)?,
                ))
            })
            .collect()
    }

    pub fn to_bytes(&self) -> Result<Vec<u8>> {
        Ok(serde_json::to_vec(self)?)
    }

    pub fn from_bytes(bytes: &[u8]) -> Result<Self> {
        let value: Self = serde_json::from_slice(bytes).context("source archive")?;
        if value.format != FORMAT {
            bail!("unsupported source archive format");
        }
        Ok(value)
    }

    /// Restore into an empty (or absent) directory of a fresh sandbox.
    pub fn restore(&self, root: &Path) -> Result<()> {
        std::fs::create_dir_all(root)?;
        if std::fs::read_dir(root)?.next().is_some() {
            bail!("continuation workspace is not empty");
        }
        for (path, bytes) in self.decoded()? {
            let rel = Path::new(path);
            if rel.components().any(|c| !matches!(c, Component::Normal(_))) {
                bail!("source archive path escapes workspace");
            }
            let target = root.join(rel);
            std::fs::create_dir_all(target.parent().context("entry parent")?)?;
            std::fs::write(&target, bytes)?;
            let mode = self
                .entries
                .iter()
                .find(|e| e.path == path)
                .map_or(0o644, |e| e.mode);
            std::fs::set_permissions(&target, std::fs::Permissions::from_mode(mode))?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn stopped_spooled_files_preserve_content_modes_and_credential_checks() {
        use aq_sandbox_archive::tar::{TreeEntry, spool::Spool};
        let bytes = b"#!/bin/sh\necho retained\n";
        let spooled = |path: &str| TreeEntry::SpoolFile {
            path: path.into(),
            mode: 0o755,
            data: Spool::capture(bytes.as_slice()).unwrap(),
        };
        let archive = SourceArchive::from_sandbox(vec![spooled("run.sh")], |_| false)
            .unwrap()
            .unwrap();
        let in_memory = SourceArchive::from_sandbox(
            vec![TreeEntry::File {
                path: "run.sh".into(),
                mode: 0o755,
                data: bytes.to_vec(),
            }],
            |_| false,
        )
        .unwrap()
        .unwrap();
        assert_eq!(archive, in_memory);
        let dst = tempfile::tempdir().unwrap();
        archive.restore(dst.path()).unwrap();
        assert_eq!(std::fs::read(dst.path().join("run.sh")).unwrap(), bytes);
        assert_eq!(
            std::fs::metadata(dst.path().join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        for secret in [bytes.as_slice(), b"run.sh".as_slice()] {
            let held = SourceArchive::from_sandbox(vec![spooled("run.sh")], |value| {
                value.windows(secret.len()).any(|window| window == secret)
            })
            .unwrap()
            .unwrap_err();
            assert_eq!(held.0, "stopped source contains a credential");
        }
    }

    #[test]
    fn archive_round_trips_and_refuses_escape_and_symlink() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("src");
        std::fs::create_dir_all(src.join("a/b")).unwrap();
        std::fs::write(src.join("a/b/f.txt"), b"hello").unwrap();
        std::fs::write(src.join("run.sh"), b"#!/bin/sh").unwrap();
        std::fs::set_permissions(src.join("run.sh"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let archive = SourceArchive::capture(&src).unwrap().unwrap();
        let back = SourceArchive::from_bytes(&archive.to_bytes().unwrap()).unwrap();
        let dst = dir.path().join("dst");
        back.restore(&dst).unwrap();
        assert_eq!(std::fs::read(dst.join("a/b/f.txt")).unwrap(), b"hello");
        assert_eq!(
            std::fs::metadata(dst.join("run.sh"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        let mut evil = back.clone();
        evil.entries[0].path = "../x".into();
        assert!(evil.restore(&dir.path().join("evil")).is_err());
        std::os::unix::fs::symlink("/etc/passwd", src.join("link")).unwrap();
        assert!(SourceArchive::capture(&src).unwrap().is_err());
    }
}
