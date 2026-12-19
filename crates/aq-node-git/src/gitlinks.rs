//! Staging a submodule parent (M5). The authorized children's gitlinks and
//! the committed `.gitmodules` are the trusted baseline: an ordinary commit
//! never changes them. Each gitlink path is excluded literally from the root,
//! so an empty or missing placeholder never stages a deletion, and the staged
//! pins are verified before anything is committed. A deliberate pin update is
//! not made here; it needs its own trusted path.
use super::*;
use std::collections::BTreeSet;
use workspaces::SubmoduleSource;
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

/// The authorized direct children whose gitlinks `repository` records, from
/// the attempt's sealed plan beside `primary` (none for an ordinary
/// repository). The declaration supplies no authority: only the plan does.
pub(crate) fn protected(primary: &Path, repository: Uuid) -> Result<Vec<SubmoduleSource>> {
    let plan = workspaces::load(primary)?;
    let applied = pin_update::require_applied(primary, &plan)?;
    Ok(plan
        .children_of(repository)
        .into_iter()
        .map(|child| {
            let mut expected = child.clone();
            if let Some(journal) = &applied
                && journal.envelope.targets(child)
            {
                expected.gitlink_oid = journal.envelope.payload.delivered_oid.clone();
            }
            expected
        })
        .collect())
}

impl NodeGit {
    /// Stage the whole tree at `dir`. Without children this is exactly
    /// `git add --all`, as before. With children, their gitlink paths are left
    /// out of staging and the result is verified ([`PinsChanged`]); a refused
    /// staging puts the index back byte for byte.
    pub(crate) fn stage(&self, dir: &Path, children: &[SubmoduleSource]) -> Result<()> {
        if children.is_empty() {
            self.ok(dir, &["add", "--all"], None)?;
            if self.staged_attributes_changed(dir)? {
                self.ok(dir, &["add", "--renormalize", "--", "."], None)?;
            }
            return Ok(());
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
        let excluded = exclusions(children);
        let mut args = vec!["add", "--all", "--", "."];
        args.extend(excluded.iter().map(String::as_str));
        let staged = self
            .ok(dir, &args, None)
            .and_then(|_| {
                if self.staged_attributes_changed(dir)? {
                    let mut renormalize = vec!["add", "--renormalize", "--", "."];
                    renormalize.extend(excluded.iter().map(String::as_str));
                    self.ok(dir, &renormalize, None)?;
                }
                Ok(())
            })
            .and_then(|_| self.verify_pins(dir, children));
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

    fn staged_attributes_changed(&self, dir: &Path) -> Result<bool> {
        let out = self.run(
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
        )?;
        Ok(out.ok && !out.stdout.is_empty())
    }

    /// The staged gitlinks are exactly the authorized children (path and OID,
    /// mode 160000) and the staged `.gitmodules` is the committed blob each
    /// child was granted with.
    pub(crate) fn verify_pins(&self, dir: &Path, children: &[SubmoduleSource]) -> Result<()> {
        let staged = self.ok(dir, &["ls-files", "--stage", "-z"], None)?;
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
        let modules = self.run(
            dir,
            &["rev-parse", "--verify", "--quiet", ":.gitmodules"],
            None,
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
