//! Staging a submodule parent (M5). The authorized children's gitlinks and
//! the committed `.gitmodules` are the trusted baseline: an ordinary commit
//! never changes them. Each gitlink path is excluded literally from the root,
//! so an empty or missing placeholder never stages a deletion, and the staged
//! pins are verified before anything is committed. A deliberate pin update is
//! not made here; it needs its own trusted path.
use super::*;
use std::collections::BTreeSet;
use workspaces::{PinUpdateEnvelope, SubmoduleSource};
#[cfg(test)]
mod tests;

/// The staged tree would change an authorized child's gitlink (mode 160000 at
/// the exact OID) or the committed `.gitmodules` declaration. Nothing is
/// committed, the index is restored exactly as it was, and the worktree's
/// files (the attempt's edits) stay for the owner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinsChanged(pub String);
impl std::fmt::Display for PinsChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "submodule pins changed: {}", self.0)
    }
}
impl std::error::Error for PinsChanged {}

/// One literal pathspec per child: `:(top,exclude,literal)<path>`. Passed as
/// its own argument (never through a shell); `literal` keeps glob or magic
/// characters in a path from matching anything but that path, and `top`
/// anchors it at the root whatever the working directory.
pub fn exclusions(children: &[SubmoduleSource]) -> Vec<String> {
    (children.iter())
        .map(|c| format!(":(top,exclude,literal){}", c.path))
        .collect()
}

/// The authorized direct children and optional active pin update targeting
/// `repository` for constructing an outgoing ordinary source commit.
pub(crate) struct ProtectedPins {
    pub(crate) children: Vec<SubmoduleSource>,
    pub(crate) pin_update: Option<PinUpdateEnvelope>,
}

/// The authorized direct children whose gitlinks `repository` records, from
/// the attempt's sealed plan beside `primary` (none for an ordinary
/// repository). Keeps the outgoing baseline pin `A` even when the live build
/// holds an authorized delivered update `C`, after verifying `C` was applied.
pub(crate) fn protected(primary: &Path, repository: Uuid) -> Result<Vec<SubmoduleSource>> {
    Ok(protected_source(primary, repository)?.children)
}

pub(crate) fn protected_source(primary: &Path, repository: Uuid) -> Result<ProtectedPins> {
    let plan = workspaces::load(primary)?;
    let applied = pin_update::require_applied(primary, &plan)?;
    let children = plan
        .children_of(repository)
        .into_iter()
        .cloned()
        .collect();
    let pin_update = applied
        .map(|journal| journal.envelope)
        .filter(|envelope| envelope.payload.parent_repository_id == repository);
    Ok(ProtectedPins {
        children,
        pin_update,
    })
}

impl NodeGit {
    /// Stage the whole tree at `dir`. Without children this is exactly
    /// `git add --all`, as before. With children, their gitlink paths are left
    /// out of staging and the result is verified ([`PinsChanged`]); a refused
    /// staging puts the index back byte for byte.
    pub(crate) fn stage(&self, dir: &Path, children: &[SubmoduleSource]) -> Result<()> {
        self.stage_with_index(dir, children, None)
    }

    pub(crate) fn stage_with_index(
        &self,
        dir: &Path,
        children: &[SubmoduleSource],
        index_override: Option<&Path>,
    ) -> Result<()> {
        if children.is_empty() {
            self.ok_with_index(dir, &["add", "--all"], None, index_override)?;
            if self.staged_attributes_changed_with_index(dir, index_override)? {
                self.ok_with_index(
                    dir,
                    &["add", "--renormalize", "--", "."],
                    None,
                    index_override,
                )?;
            }
            return Ok(());
        }
        let excluded = exclusions(children);
        let mut args = vec!["add", "--all", "--", "."];
        args.extend(excluded.iter().map(String::as_str));
        let stage_tree = || -> Result<()> {
            self.ok_with_index(dir, &args, None, index_override)?;
            if self.staged_attributes_changed_with_index(dir, index_override)? {
                let mut renormalize = vec!["add", "--renormalize", "--", "."];
                renormalize.extend(excluded.iter().map(String::as_str));
                self.ok_with_index(dir, &renormalize, None, index_override)?;
            }
            self.verify_pins_with_index(dir, children, index_override)
        };
        if index_override.is_some() {
            return stage_tree();
        }
        let index = self.ok(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            None,
        )?;
        let index = PathBuf::from(index);
        let kept = index.with_extension("aq-pins");
        let had_index = index.is_file();
        if had_index {
            std::fs::copy(&index, &kept).context("keep the index before staging")?;
        }
        let staged = stage_tree();
        if staged.is_err() {
            if had_index {
                std::fs::rename(&kept, &index).context("restore the index")?;
            } else {
                let _ = std::fs::remove_file(&index);
            }
        } else if had_index {
            std::fs::remove_file(&kept)?;
        }
        staged
    }

    fn staged_attributes_changed_with_index(
        &self,
        dir: &Path,
        index_override: Option<&Path>,
    ) -> Result<bool> {
        let out = self.run_as_with_index(
            dir,
            &[
                "diff",
                "--cached",
                "--name-only",
                "-z",
                "--",
                ":(glob)**/.gitattributes",
            ],
            None,
            None,
            index_override,
        )?;
        Ok(out.ok && !out.stdout.is_empty())
    }

    /// The staged gitlinks are exactly the authorized children (path and OID,
    /// mode 160000) and the staged `.gitmodules` is the committed blob each
    /// child was granted with.
    pub(crate) fn verify_pins(&self, dir: &Path, children: &[SubmoduleSource]) -> Result<()> {
        self.verify_pins_with_index(dir, children, None)
    }

    pub(crate) fn verify_pins_with_index(
        &self,
        dir: &Path,
        children: &[SubmoduleSource],
        index_override: Option<&Path>,
    ) -> Result<()> {
        let staged =
            self.ok_with_index(dir, &["ls-files", "--stage", "-z"], None, index_override)?;
        let gitlinks: BTreeSet<&str> = (staged.split('\0'))
            .filter(|entry| entry.starts_with("160000 "))
            .collect();
        let wanted: BTreeSet<String> = (children.iter())
            .map(|c| format!("160000 {} 0\t{}", c.gitlink_oid, c.path))
            .collect();
        if gitlinks.len() != wanted.len() || !gitlinks.iter().all(|g| wanted.contains(*g)) {
            return Err(
                PinsChanged("staged gitlinks differ from the authorized pins".into()).into(),
            );
        }
        let modules = self.run_as_with_index(
            dir,
            &["rev-parse", "--verify", "--quiet", ":.gitmodules"],
            None,
            None,
            index_override,
        )?;
        let blob = modules.ok.then(|| modules.stdout.trim());
        if children
            .iter()
            .any(|c| blob != Some(c.modules_blob_oid.as_str()))
        {
            return Err(
                PinsChanged(".gitmodules differs from the committed declaration".into()).into(),
            );
        }
        Ok(())
    }
}
