//! The node driver's workspace copy: a worktree as archive entries (copy-in) and
//! applying the sandbox's entries back onto it (copy-out). Moved from
//! `aq-worker`'s `sandbox_driver`, unchanged.
use crate::tar::TreeEntry;
use anyhow::{Context, Result, bail, ensure};
use aq_handoff_note::{CopyBackIncomplete, Secrets};
use std::{
    collections::{BTreeMap, BTreeSet},
    io::Write,
    os::unix::fs::{OpenOptionsExt, PermissionsExt},
    path::{Component, Path},
};

fn relative(path: &Path, root: &Path) -> Result<String> {
    let rel = path.strip_prefix(root)?;
    let text = rel.to_str().context("workspace path UTF-8")?;
    ensure!(
        rel.components().all(|c| matches!(c, Component::Normal(_))),
        "workspace path shape"
    );
    Ok(text.to_owned())
}

/// The worktree as archive entries, without `.git` at its root.
pub fn collect_tree(root: &Path, max_bytes: u64) -> Result<Vec<TreeEntry>> {
    collect(root, max_bytes, false)
}
/// Worker workspace snapshot. File payloads live in private temporary storage;
/// there is no aggregate workspace byte ceiling.
pub fn collect_streamed(root: &Path) -> Result<Vec<TreeEntry>> {
    collect(root, u64::MAX, true)
}
fn collect(root: &Path, max_bytes: u64, streamed: bool) -> Result<Vec<TreeEntry>> {
    use std::os::unix::fs::MetadataExt;
    let mut entries = Vec::new();
    let mut total = 0u64;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let mut children: Vec<_> = std::fs::read_dir(&dir)?.collect::<std::io::Result<_>>()?;
        children.sort_by_key(|e| e.file_name());
        for child in children {
            let path = child.path();
            if dir == root && child.file_name() == ".git" {
                continue;
            }
            let rel = relative(&path, root)?;
            let meta = std::fs::symlink_metadata(&path)?;
            let mode = meta.mode() & 0o777;
            if meta.file_type().is_symlink() {
                let target = std::fs::read_link(&path)?;
                entries.push(TreeEntry::Symlink {
                    path: rel,
                    target: target.to_str().context("symlink UTF-8")?.into(),
                });
            } else if meta.is_dir() {
                entries.push(TreeEntry::Dir { path: rel, mode });
                stack.push(path);
            } else if meta.is_file() {
                total = total.saturating_add(meta.len());
                ensure!(
                    total <= max_bytes,
                    "workspace exceeds the sandbox copy bound"
                );
                if streamed {
                    let file = std::fs::OpenOptions::new()
                        .read(true)
                        .custom_flags(libc::O_NOFOLLOW)
                        .open(&path)?;
                    let data = crate::tar::spool::Spool::capture(file)?;
                    entries.push(TreeEntry::SpoolFile {
                        path: rel,
                        mode,
                        data,
                    });
                } else {
                    entries.push(TreeEntry::File {
                        path: rel,
                        mode,
                        data: std::fs::read(&path)?,
                    });
                }
            } else {
                bail!("workspace holds an unsupported file type");
            }
        }
    }
    Ok(entries)
}

pub(crate) fn git_path(path: &str) -> bool {
    path == ".git" || path.starts_with(".git/")
}

/// A copy-back the sandbox's own entries refuse: a path that is not a plain relative path,
/// a symlink leaving the workspace or an entry below a symlink. It is decided before any
/// write, so the workspace is unchanged, and the same entries are refused again on every
/// retry: recovery holds the slot for the owner instead of retrying it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CopyBackRefused;
impl std::fmt::Display for CopyBackRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("copy-back refused")
    }
}
/// The stopped sandbox's trees hold a credential-shaped file
/// ([`crate::projects::refuse_credentials`]): it is never copied back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CredentialRefused;
impl std::fmt::Display for CredentialRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("credential check refused the stopped sandbox")
    }
}
/// The path a refused copy-back names ([`CopyBackRefused`]), bounded for a slot's hold reason:
/// at most [`RefusedPath::BOUND`] bytes of printable ASCII, anything else shown as `?`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RefusedPath(String);
impl RefusedPath {
    pub const BOUND: usize = 160;
    pub fn new(path: &str) -> Self {
        let shown = path
            .chars()
            .map(|c| if c.is_ascii_graphic() { c } else { '?' });
        let mut shown: String = shown.take(Self::BOUND + 1).collect();
        if shown.len() > Self::BOUND {
            shown.truncate(Self::BOUND - 3);
            shown.push_str("...");
        }
        Self(shown)
    }
    pub fn as_str(&self) -> &str {
        &self.0
    }
}
impl std::fmt::Display for RefusedPath {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "refused path {}", self.0)
    }
}
/// The bounded path a copy-back refusal names, if it names one.
pub fn refused_path(e: &anyhow::Error) -> Option<&str> {
    e.downcast_ref::<RefusedPath>().map(RefusedPath::as_str)
}
/// The hold reason for a salvage the stopped sandbox's own content refuses
/// ([`CredentialRefused`], [`CopyBackRefused`]): a retry reads the same content and refuses
/// it again, so recovery holds the slot instead. `None`: any other error, which is retried
/// (the runtime, a changed container, a partial copy-back).
pub fn refusal_code(e: &anyhow::Error) -> Option<&'static str> {
    if e.downcast_ref::<CredentialRefused>().is_some() {
        Some("credential_in_workspace")
    } else if e.downcast_ref::<CopyBackRefused>().is_some() {
        Some("copy_back_refused")
    } else {
        None
    }
}

/// Why a salvage is held: its code and, for a refused copy-back path, that path (bounded).
pub type Hold = (&'static str, Option<String>);
/// A salvage the stopped sandbox's own content refuses is unsalvageable, held with its reason:
/// the copy-back's checks ([`refusal_code`], all before the first write, with the path they
/// name) or a tree the backend refuses to read (`ArchiveRefused`: its archive shape, a path,
/// its size). `None`: any other error, which is retried.
pub fn salvage_hold(e: &anyhow::Error) -> Option<Hold> {
    use crate::placement_api::BackendError;
    let unread = matches!(e.downcast_ref(), Some(BackendError::ArchiveRefused(_)));
    let code = refusal_code(e).or(unread.then_some("copy_back_refused"))?;
    Some((code, refused_path(e).map(str::to_owned)))
}

/// Make `root` (except `.git`) hold exactly `entries`. Writes never follow an
/// existing symlink; removed paths are deleted. Returns the changed paths.
///
/// An entry the path checks refuse at a path `root`'s Git ignores and does not track (an
/// install tree such as pnpm's `node_modules`) is left out, and `root`'s own paths there are
/// left as they are ([`crate::ignored_paths`]); any other refused entry refuses the whole
/// copy-back before any write.
pub fn sync_tree(root: &Path, entries: &[TreeEntry]) -> Result<Vec<String>> {
    let (wanted, omitted) = planned(root, entries)?;
    if !omitted.is_empty() {
        let first: Vec<_> = omitted.iter().take(3).collect();
        tracing::warn!(
            count = omitted.len(),
            ?first,
            "copy-back omits refused links at untracked, Git-ignored paths (not followed)"
        );
    }
    // From here the worktree changes: a failure leaves part of the tree behind.
    apply_tree(root, entries, &wanted, &omitted).context(CopyBackIncomplete)
}

/// Compare with the tree uploaded at launch, not the live node copy. A repeated
/// copy-back may already have copied the sandbox's edits onto that node copy.
pub(crate) fn changes_since(root: &Path, original: &[TreeEntry]) -> Result<Vec<String>> {
    let current = collect_streamed(root).context(CopyBackIncomplete)?;
    fn index(entries: &[TreeEntry]) -> BTreeMap<&str, &TreeEntry> {
        entries
            .iter()
            .filter(|e| !git_path(e.path()))
            .map(|e| (e.path(), e))
            .collect()
    }
    let (before, after) = (index(original), index(&current));
    Ok(before
        .keys()
        .chain(after.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter(|p| match (before.get(*p), after.get(*p)) {
            (Some(a), Some(b)) => !crate::tar::spool::same(a, b),
            _ => true,
        })
        .map(|p| (*p).to_owned())
        .collect())
}
/// The path checks of `sync_tree` into `root`, without writing: an error carrying
/// [`CopyBackRefused`] when `sync_tree` would refuse `entries`.
pub fn check_tree_in(root: &Path, entries: &[TreeEntry]) -> Result<()> {
    planned(root, entries).map(drop)
}
/// The paths a copy-back into `root` writes, and the refused ones it leaves out.
fn planned(root: &Path, entries: &[TreeEntry]) -> Result<(BTreeSet<String>, BTreeSet<String>)> {
    let mut omitted = crate::ignored_paths::omissible(root, entries);
    crate::dependency_links::prove_install_links(root, entries, &mut omitted);
    let wanted = checked_paths(entries, &omitted).context(CopyBackRefused)?;
    Ok((wanted, omitted))
}
/// The path checks of `sync_tree` without a worktree (nothing is left out): the paths it
/// would keep, or an error carrying [`CopyBackRefused`].
pub fn check_tree(entries: &[TreeEntry]) -> Result<BTreeSet<String>> {
    checked_paths(entries, &BTreeSet::new()).context(CopyBackRefused)
}
fn checked_paths(entries: &[TreeEntry], omitted: &BTreeSet<String>) -> Result<BTreeSet<String>> {
    let mut wanted = BTreeSet::new();
    let kept = || entries.iter().filter(|e| !omitted.contains(e.path()));
    for entry in entries {
        let rel = entry.path();
        check_result_directory_path(rel).with_context(|| RefusedPath::new(rel))?;
        if omitted.contains(rel) {
            continue;
        }
        checked_entry(entry).with_context(|| RefusedPath::new(rel))?;
        if !git_path(rel) {
            wanted.insert(rel.to_owned());
        }
    }
    // No entry may sit below a path the archive itself makes a symlink: a
    // later write would otherwise go through that link.
    let links = archive_links(entries);
    if let Some(entry) = kept().find(|e| below_link(e.path(), &links)) {
        let below = anyhow::anyhow!(
            "copy-back entry below a symlinked parent (only an untracked, Git-ignored path is left out)"
        );
        return Err(below.context(RefusedPath::new(entry.path())));
    }
    Ok(wanted)
}

fn check_result_directory_path(rel: &str) -> Result<()> {
    ensure!(
        !rel.split('/')
            .any(|part| matches!(part, "$AQ_AGENT_RESULT_DIR" | "${AQ_AGENT_RESULT_DIR}")),
        "result submissions belong outside the checkout; unexpanded result directory"
    );
    Ok(())
}

pub(crate) fn checked_entry(entry: &TreeEntry) -> Result<()> {
    let rel = entry.path();
    ensure!(plain_path(rel), "copy-back path shape");
    if git_path(rel) {
        return Ok(());
    }
    ensure!(
        !escaping_link(entry),
        "copy-back symlink target must be relative and stay inside the workspace (only an untracked, Git-ignored path is left out)"
    );
    Ok(())
}
/// A path of plain components only.
pub(crate) fn plain_path(rel: &str) -> bool {
    (Path::new(rel).components()).all(|c| matches!(c, Component::Normal(_)))
}
/// A link that does not point inside the workspace, relatively and without `..`.
pub(crate) fn escaping_link(entry: &TreeEntry) -> bool {
    let TreeEntry::Symlink { target, .. } = entry else {
        return false;
    };
    let target = Path::new(target);
    target.is_absolute()
        || !(target.components()).all(|c| matches!(c, Component::Normal(_) | Component::CurDir))
}
/// The paths the archive makes symlinks.
pub(crate) fn archive_links(entries: &[TreeEntry]) -> BTreeSet<&str> {
    (entries.iter())
        .filter(|e| matches!(e, TreeEntry::Symlink { .. }))
        .map(TreeEntry::path)
        .collect()
}
/// Whether `rel` sits below one of the archive's `links`.
pub(crate) fn below_link(rel: &str, links: &BTreeSet<&str>) -> bool {
    let mut parents =
        (Path::new(rel).ancestors().skip(1)).take_while(|path| !path.as_os_str().is_empty());
    parents.any(|path| links.contains(path.to_str().unwrap_or_default()))
}

fn remove_entry(path: &Path, meta: &std::fs::Metadata) -> std::io::Result<()> {
    if meta.is_dir() {
        std::fs::remove_dir_all(path)
    } else {
        std::fs::remove_file(path)
    }
}

/// Whether `rel` is one of the `omitted` paths or below one.
fn left_out(rel: &str, omitted: &BTreeSet<String>) -> bool {
    !omitted.is_empty()
        && (Path::new(rel).ancestors()).any(|p| omitted.contains(p.to_str().unwrap_or_default()))
}

fn remove_stale(
    root: &Path,
    wanted: &BTreeSet<String>,
    omitted: &BTreeSet<String>,
) -> Result<Vec<String>> {
    // Remove what the sandbox no longer has (deepest first); a path left out stays as it is.
    let current = collect_streamed(root)?;
    let mut stale: Vec<_> = current
        .iter()
        .map(|e| e.path().to_owned())
        .filter(|p| !wanted.contains(p) && !left_out(p, omitted))
        .collect();
    stale.sort_by_key(|p| std::cmp::Reverse(p.len()));
    for rel in &stale {
        let path = root.join(rel);
        remove_entry(&path, &std::fs::symlink_metadata(&path)?)?;
    }
    Ok(stale)
}

fn apply_tree(
    root: &Path,
    entries: &[TreeEntry],
    wanted: &BTreeSet<String>,
    omitted: &BTreeSet<String>,
) -> Result<Vec<String>> {
    let mut changed = remove_stale(root, wanted, omitted)?;
    let current: BTreeMap<String, TreeEntry> = collect_streamed(root)?
        .into_iter()
        .map(|e| (e.path().to_owned(), e))
        .collect();
    for entry in entries {
        let rel = entry.path();
        if git_path(rel) || omitted.contains(rel) {
            continue;
        }
        let path = root.join(rel);
        let existing = current.get(rel);
        if existing.is_some_and(|e| already_applied(e, entry)) {
            continue;
        }
        write_entry(&path, entry, existing)?;
        changed.push(rel.to_owned());
    }
    Ok(changed)
}

/// Compare against the permissions copy-back actually installs. Worker access
/// bits are retained by the existing policy; they must not cause every recovery
/// retry to rewrite an otherwise identical read-only file or directory.
fn already_applied(current: &TreeEntry, desired: &TreeEntry) -> bool {
    if current.path() != desired.path() {
        return false;
    }
    match (current, desired) {
        (
            TreeEntry::Dir { mode: actual, .. },
            TreeEntry::Dir {
                mode: requested, ..
            },
        ) => *actual == (*requested | 0o700),
        (
            TreeEntry::File { mode: actual, .. } | TreeEntry::SpoolFile { mode: actual, .. },
            TreeEntry::File {
                mode: requested, ..
            }
            | TreeEntry::SpoolFile {
                mode: requested, ..
            },
        ) => {
            *actual == (*requested | 0o600)
                && crate::tar::spool::file_digest(current)
                    == crate::tar::spool::file_digest(desired)
        }
        _ => current == desired,
    }
}

fn write_entry(path: &Path, entry: &TreeEntry, existing: Option<&TreeEntry>) -> Result<()> {
    // Replace any differing kind; never write through a symlink.
    if let Ok(meta) = std::fs::symlink_metadata(path) {
        let same_kind = matches!(
            (entry, existing),
            (TreeEntry::Dir { .. }, Some(TreeEntry::Dir { .. }))
                | (
                    TreeEntry::File { .. } | TreeEntry::SpoolFile { .. },
                    Some(TreeEntry::File { .. } | TreeEntry::SpoolFile { .. })
                )
        );
        if !same_kind {
            remove_entry(path, &meta)?;
        }
    }
    match entry {
        TreeEntry::Dir { mode, .. } => {
            std::fs::create_dir_all(path)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode | 0o700))?;
        }
        TreeEntry::File { mode, data, .. } => {
            let mut file = std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .custom_flags(libc::O_NOFOLLOW)
                .mode(*mode)
                .open(path)?;
            file.write_all(data)?;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(*mode | 0o600))?;
        }
        TreeEntry::SpoolFile { mode, data, .. } => {
            // Write beside the destination, then rename: ENOSPC leaves this file intact.
            let mut pending =
                tempfile::NamedTempFile::new_in(path.parent().context("workspace file parent")?)?;
            std::io::copy(&mut data.reader()?, &mut pending)
                .context("copy workspace file (check available checkout storage)")?;
            pending
                .as_file()
                .set_permissions(std::fs::Permissions::from_mode(*mode | 0o600))?;
            pending.persist(path).map_err(|e| e.error)?;
        }
        TreeEntry::Symlink { target, .. } => {
            std::os::unix::fs::symlink(target, path)?;
        }
    }
    Ok(())
}

/// An entry's path and its in-memory content or link target. Spool payloads
/// must additionally pass the fallible streaming scanners below.
pub fn tree_bytes(e: &TreeEntry) -> [&[u8]; 2] {
    let held: &[u8] = match e {
        TreeEntry::File { data, .. } => data,
        TreeEntry::Symlink { target, .. } => target.as_bytes(),
        TreeEntry::Dir { .. } | TreeEntry::SpoolFile { .. } => b"",
    };
    [e.path().as_bytes(), held]
}

/// Baseline allowance includes complete credential identities from streamed files.
pub fn secrets_of_trees<'a>(
    tokens: Vec<&'a [u8]>,
    trees: impl IntoIterator<Item = &'a TreeEntry>,
) -> Result<Secrets<'a>> {
    let entries: Vec<_> = trees.into_iter().collect();
    let mut secrets = Secrets::of_tokens(tokens, entries.iter().flat_map(|e| tree_bytes(e)));
    for entry in entries {
        if let TreeEntry::SpoolFile { data, .. } = entry {
            secrets.extend_base_reader(data.reader()?)?;
        }
    }
    Ok(secrets)
}

/// MS1 review S3b: the agent's tools can read the token from the claude environment. Refuse the
/// copy-back when a copied-back entry or the transcript holds a secret the base tree did not.
pub fn token_leak(entries: &[TreeEntry], stream: &[u8], by: &Secrets) -> Option<&'static str> {
    try_token_leak(entries, stream, by).unwrap_or_else(|error| {
        tracing::warn!(%error,"workspace credential scan failed");
        Some("workspace credential scan failed")
    })
}
/// Fallible worker scan: temporary storage errors are retried, never labeled
/// as credential content refusals.
pub fn try_token_leak(
    entries: &[TreeEntry],
    stream: &[u8],
    by: &Secrets,
) -> Result<Option<&'static str>> {
    let mut leaked = entries.iter().flat_map(tree_bytes).any(|b| by.holds(b));
    for entry in entries {
        if let TreeEntry::SpoolFile { data, .. } = entry {
            leaked |= by
                .holds_reader(data.reader()?)
                .context("scan staged workspace credentials")?;
        }
    }
    Ok(if leaked {
        Some("a secret (login token or AQ credential) appeared in the workspace")
    } else if by.holds(stream) {
        Some("a secret (login token or AQ credential) appeared in the Claude transcript")
    } else {
        None
    })
}

/// The credential scanner's shape-only pattern scan (no login token): a path,
/// file or link target that holds an AQ agent credential or a Claude token
/// shape. Salvage and the `aq environment try` checkpoint refuse on it.
pub fn credential_shaped(entries: &[TreeEntry]) -> bool {
    try_credential_shaped(entries).unwrap_or_else(|error| {
        tracing::warn!(%error,"workspace credential scan failed");
        true
    })
}
pub fn try_credential_shaped(entries: &[TreeEntry]) -> Result<bool> {
    let secret = |b: &[u8]| {
        aq_agent_channel::holds_agent_credential(b) || aq_agent_channel::holds_claude_token_shape(b)
    };
    for entry in entries {
        if tree_bytes(entry).into_iter().any(secret) {
            return Ok(true);
        }
        if let TreeEntry::SpoolFile { data, .. } = entry {
            let mut leaked = false;
            data.scan(256, |bytes| leaked |= secret(bytes))
                .context("scan staged workspace credentials")?;
            if leaked {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_handoff_note::preserved_claim;

    #[test]
    fn literal_result_directory_is_refused_before_any_checkout_write() {
        let root = tempfile::tempdir().unwrap();
        std::fs::write(root.path().join("keep.txt"), "original").unwrap();
        for variable in ["$AQ_AGENT_RESULT_DIR", "${AQ_AGENT_RESULT_DIR}"] {
            let entries = [TreeEntry::File {
                path: format!("{variable}/submissions/request.json"),
                mode: 0o600,
                data: b"{}".to_vec(),
            }];
            let error = sync_tree(root.path(), &entries).unwrap_err();
            assert_eq!(refusal_code(&error), Some("copy_back_refused"));
            assert_eq!(refused_path(&error), Some(entries[0].path()));
            assert_eq!(
                std::fs::read_to_string(root.path().join("keep.txt")).unwrap(),
                "original"
            );
            assert!(!root.path().join(variable).exists());
        }
    }

    #[test]
    fn copy_back_refuses_symlinked_parents_and_escaping_links() {
        let root = tempfile::tempdir().unwrap();
        let link = |path: &str, target: &str| TreeEntry::Symlink {
            path: path.into(),
            target: target.into(),
        };
        let file = |path: &str| TreeEntry::File {
            path: path.into(),
            mode: 0o644,
            data: b"x".to_vec(),
        };
        for bad in [
            vec![link("out", "/etc")],
            vec![link("out", "../outside")],
            vec![link("out", "sub/../../x")],
            vec![link("d", "sub"), file("d/escape.txt")],
            vec![file("../outside.txt")],
        ] {
            // A typed refusal, decided before any write: recovery holds instead of retrying.
            let refused = sync_tree(root.path(), &bad).unwrap_err();
            assert_eq!(refusal_code(&refused), Some("copy_back_refused"));
            assert!(refused.downcast_ref::<CopyBackIncomplete>().is_none());
            assert!(check_tree(&bad).is_err());
        }
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 0);
        assert!(!root.path().join("d").exists() && !root.path().join("out").exists());
        sync_tree(
            root.path(),
            &[file("a.txt"), link("b", "a.txt"), link("c", "./a.txt")],
        )
        .unwrap();
        assert!(root.path().join("b").is_symlink());
    }

    /// Review #8: a copy-back that fails after it began writing is marked incomplete and
    /// claims nothing; a refusal before any write still claims the preserved sandbox.
    #[test]
    fn partial_copy_back_is_never_claimed() {
        let root = tempfile::tempdir().unwrap();
        let file = |path: &str| TreeEntry::File {
            path: path.into(),
            mode: 0o644,
            data: b"x".to_vec(),
        };
        let partial = sync_tree(root.path(), &[file("a.txt"), file("missing/b.txt")]).unwrap_err();
        assert_eq!(refusal_code(&partial), None, "not a refusal: retried");
        assert!(
            root.path().join("a.txt").exists(),
            "a.txt was already written"
        );
        let config = tempfile::tempdir().unwrap();
        let config = config.path().join("driver.json");
        assert_eq!(preserved_claim(&partial, "sb", &config), None);
        let link = TreeEntry::Symlink {
            path: "out".into(),
            target: "/etc".into(),
        };
        let refused = sync_tree(root.path(), &[link]).unwrap_err();
        assert!(
            preserved_claim(&refused, "sb", &config)
                .unwrap()
                .starts_with("Sandbox sb preserved;")
        );
    }

    /// A stopped sandbox can no longer compare against a trusted baseline. Even
    /// unchanged examples and evidence logs must pass its credential check.
    #[test]
    fn tracked_worker_files_pass_the_salvage_credential_check() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
        if !root.join(".git").exists() {
            return; // Source archives have no Git index. CI runs in a checkout.
        }
        // Tokens cannot span lines. Keep the scan bounded to candidate lines
        // and never include their contents in assertion output.
        let candidates = std::process::Command::new("git")
            .current_dir(root)
            .args(["grep", "--cached", "--no-color", "-ahF", "-e"])
            .arg(aq_agent_channel::CREDENTIAL_PREFIX)
            .args(["-e", "sk-ant-", "--"])
            .output()
            .unwrap();
        assert!(
            candidates.status.success(),
            "expected public prefix examples"
        );
        let sample = TreeEntry::File {
            path: "tracked examples".into(),
            mode: 0o644,
            data: candidates.stdout,
        };
        assert!(
            !credential_shaped(&[sample]),
            "assemble mock credentials at runtime and redact evidence"
        );
    }

    /// MS1 2026-12-05: recovery holds a salvage its own content refuses (a credential, a
    /// refused copy-back path, under any added context) and retries every other error.
    #[test]
    fn refusal_codes_hold_content_refusals_and_retry_the_rest() {
        let held = |e: anyhow::Error| refusal_code(&e.context("copy-back of project 1"));
        let credential =
            anyhow::anyhow!("credential in stopped workspace").context(CredentialRefused);
        assert_eq!(held(credential), Some("credential_in_workspace"));
        let path = anyhow::anyhow!("archive exceeds read cap").context(CopyBackRefused);
        assert_eq!(held(path), Some("copy_back_refused"));
        for retried in [
            anyhow::anyhow!("sandbox container changed during salvage"),
            anyhow::anyhow!("disk").context(CopyBackIncomplete),
        ] {
            assert_eq!(held(retried), None);
        }
    }

    /// A salvage hold names the path a copy-back refused, bounded and printable; an unread
    /// archive holds without a path; anything else is retried.
    #[test]
    fn salvage_holds_name_the_refused_path() {
        let link = |path: &str| TreeEntry::Symlink {
            path: path.into(),
            target: "/tmp/aq-dashboard-node_modules".into(),
        };
        let refused = check_tree(&[link("node_modules")]).unwrap_err();
        let hold = salvage_hold(&refused.context("copy-back of project 1"));
        assert_eq!(
            hold,
            Some(("copy_back_refused", Some("node_modules".into())))
        );
        let long = format!("a\nb {}", "x".repeat(400));
        let (_, shown) = salvage_hold(&check_tree(&[link(&long)]).unwrap_err()).unwrap();
        let shown = shown.unwrap();
        assert!(
            shown.starts_with("a?b?xxx") && shown.ends_with("..."),
            "{shown}"
        );
        assert_eq!(shown.len(), RefusedPath::BOUND);
        let unread = anyhow::Error::from(crate::placement_api::BackendError::ArchiveRefused("cap"));
        assert_eq!(salvage_hold(&unread), Some(("copy_back_refused", None)));
        let credential = anyhow::anyhow!("credential").context(CredentialRefused);
        assert_eq!(
            salvage_hold(&credential),
            Some(("credential_in_workspace", None))
        );
        assert_eq!(
            salvage_hold(&anyhow::anyhow!("sandbox container changed")),
            None
        );
    }

    #[test]
    fn copy_back_applies_adds_edits_and_deletes_but_never_touches_git() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::write(root.join(".git/HEAD"), "ref").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/lib.rs"), "old").unwrap();
        std::fs::write(root.join("gone.txt"), "x").unwrap();
        let mut entries = collect_tree(root, 1 << 20).unwrap();
        assert!(entries.iter().all(|e| !e.path().starts_with(".git")));
        entries.retain(|e| e.path() != "gone.txt");
        for e in &mut entries {
            if let TreeEntry::File { path, data, .. } = e
                && path == "src/lib.rs"
            {
                *data = b"new".to_vec();
            }
        }
        entries.push(TreeEntry::File {
            path: "README.md".into(),
            mode: 0o644,
            data: b"hello".to_vec(),
        });
        entries.push(TreeEntry::File {
            path: ".git/HEAD".into(),
            mode: 0o644,
            data: b"evil".to_vec(),
        });
        let mut changed = sync_tree(root, &entries).unwrap();
        changed.sort();
        assert_eq!(changed, ["README.md", "gone.txt", "src/lib.rs"]);
        assert_eq!(std::fs::read(root.join("src/lib.rs")).unwrap(), b"new");
        assert!(!root.join("gone.txt").exists());
        assert_eq!(std::fs::read(root.join(".git/HEAD")).unwrap(), b"ref");
        assert!(sync_tree(root, &entries).unwrap().is_empty(), "idempotent");
    }

    /// MS1 review S3b: copy-back and success are refused when the token's
    /// exact bytes appear in a copied-back file, path or link, the transcript
    /// or a pane line (which is then withheld).
    #[test]
    fn token_in_workspace_transcript_or_pane_is_refused() {
        let token: Vec<u8> = [b"fixture-login-", &b"0123456789abcdef"[..]].concat();
        let file = |path: &str, data: &[u8]| TreeEntry::File {
            path: path.into(),
            mode: 0o644,
            data: data.to_vec(),
        };
        let clean = vec![file("src/lib.rs", b"pub fn hello() {}\n")];
        let by = &Secrets::new(&token, None);
        assert_eq!(token_leak(&clean, b"{\"type\":\"result\"}", by), None);
        let mut leaked = token.clone();
        leaked.splice(0..0, b"export TOKEN=".iter().copied());
        assert!(token_leak(&[file("notes.txt", &leaked)], b"", by).is_some());
        let name = format!("x{}", String::from_utf8(token.clone()).unwrap());
        assert!(token_leak(&[file(&name, b"ok")], b"", by).is_some());
        let link = TreeEntry::Symlink {
            path: "l".into(),
            target: String::from_utf8(token.clone()).unwrap(),
        };
        assert!(token_leak(&[link], b"", by).is_some());
        assert!(token_leak(&clean, &leaked, by).is_some_and(|w| w.contains("transcript")));
        // A near miss is not the token.
        assert_eq!(token_leak(&clean, &token[..token.len() - 1], by), None);
    }
}
