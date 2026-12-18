//! Trusted worker path for child-first submodule pin updates (M6).
//!
//! A server-authorized [`PinUpdateEnvelope`] transitions exactly one registered
//! direct child's mode `160000` gitlink from its committed pin `A` (`old_oid`)
//! to a protected delivered commit `C` (`delivered_oid`) verified by
//! `delivery_receipt_id`.
//!
//! - Ordinary work still requires `checkout_head == gitlink_oid`.
//! - Only a validated transition can prepare and mount `C`.
//! - `.gitmodules` and every other gitlink remain byte-identical.
//! - Both source receipts (`A` and `C`) are preserved in the durable journal
//!   beside the primary worktree (`<primary>.pin-update.json`) while either
//!   revision can be restored.
//! - The child repository is fetched read-only and is never published or
//!   modified from the parent task.
use super::*;
use std::collections::BTreeSet;
use workspaces::{
    Access, PinSourceReceipt, PinUpdateAuthorization, PinUpdateEnvelope, PinUpdateJournal,
    PinUpdatePhase, Project, SubmoduleSource, Workspaces, checkout_path, write_record,
};

#[cfg(test)]
mod tests;

/// Result of applying an authorized pin update transition.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PinUpdateOutcome {
    /// Applied `git update-index --cacheinfo 160000,<delivered_oid>,<path>` to the trusted index.
    Applied,
    /// Restart reused the already-verified transition without re-editing the index.
    Reused,
}

/// Actionable conflict when the parent index or tree no longer holds the
/// authorized `old_oid` (for example a conflicting newer pin `D`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PinConflict {
    pub path: String,
    pub expected_old_oid: String,
    pub actual_oid: Option<String>,
    pub requested_oid: String,
    pub detail: String,
}

impl std::fmt::Display for PinConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "submodule pin conflict at {}: expected old pin {}, observed {}, requested delivered pin {} ({})",
            self.path,
            self.expected_old_oid,
            self.actual_oid.as_deref().unwrap_or("<absent>"),
            self.requested_oid,
            self.detail
        )
    }
}

impl std::error::Error for PinConflict {}

/// Actionable conflict when merging `main` into a task branch produces
/// conflicting mode `160000` gitlinks, exposing both revisions explicitly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GitlinkMergeConflict {
    pub path: String,
    pub base_oid: Option<String>,
    pub ours_oid: Option<String>,
    pub theirs_oid: Option<String>,
}

impl std::fmt::Display for GitlinkMergeConflict {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "conflicting submodule pin merge at {}: base={}, ours={}, theirs={}",
            self.path,
            self.base_oid.as_deref().unwrap_or("<absent>"),
            self.ours_oid.as_deref().unwrap_or("<absent>"),
            self.theirs_oid.as_deref().unwrap_or("<absent>"),
        )
    }
}

impl std::error::Error for GitlinkMergeConflict {}

/// Durable transition journal path beside the primary worktree (outside `/aq/work`).
pub fn journal_path(primary: &Path) -> PathBuf {
    primary.with_extension("pin-update.json")
}

/// Load and validate the durable pin-update journal beside `primary`, if present.
pub fn load_journal(primary: &Path) -> Result<Option<PinUpdateJournal>> {
    let bytes = match std::fs::read(journal_path(primary)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    ensure!(bytes.len() <= 32_768, "pin update journal too large");
    let journal: PinUpdateJournal = serde_json::from_slice(&bytes)
        .map_err(|_| anyhow::anyhow!("invalid pin update journal"))?;
    journal.validate()?;
    Ok(Some(journal))
}

/// Verify that any pin update authorized by `plan` has completed its trusted
/// index edit (`PinUpdatePhase::IndexUpdated`) and matches the sealed grant and
/// child checkout record. For ordinary plans without a pin update, refuses any
/// stray pin-update journal.
pub fn require_applied(primary: &Path, plan: &Workspaces) -> Result<Option<PinUpdateJournal>> {
    let journal = load_journal(primary)?;
    let Some(update) = &plan.submodule_pin_update_v1 else {
        ensure!(
            journal.is_none(),
            "unexpected pin update journal without an authorized transition"
        );
        return Ok(None);
    };
    update.validate()?;
    let journal = journal.context(
        "authorized submodule pin update has not been applied to the trusted parent index",
    )?;
    ensure!(
        journal.envelope == *update,
        "pin update journal differs from sealed authorization"
    );
    ensure!(
        journal.phase == PinUpdatePhase::IndexUpdated,
        "submodule pin update is incomplete (interrupted before index update); replay before mounting"
    );
    let child = find_child(plan, update)?;
    ensure!(
        journal.child_project_id == child.project_id,
        "pin update journal child project differs from grant"
    );
    let child_path = checkout_path(primary, child.project_id);
    if record(&child_path).is_file() {
        let tree = NodeGit::open(&child_path)?;
        ensure!(
            tree.attempt == update.attempt_id
                && tree.grant.repository_id == update.payload.child_repository_id
                && tree.start == update.payload.delivered_oid,
            "child checkout differs from authorized delivered commit"
        );
    }
    Ok(Some(journal))
}

/// Deadline-checked authority used by `Node::start_siblings` for a server-supplied
/// supplemental grant.
pub(crate) struct DeadlinePinAuthority<'a> {
    pub(crate) expected: &'a PinUpdateEnvelope,
    pub(crate) deadline: Instant,
}

impl PinUpdateAuthorization for DeadlinePinAuthority<'_> {
    fn check_current(&self, request: &PinUpdateEnvelope) -> Result<()> {
        ensure!(
            Instant::now() < self.deadline,
            "submodule pin update authority expired"
        );
        ensure!(
            request == self.expected,
            "submodule pin update differs from current server authorization"
        );
        Ok(())
    }
}

fn find_child<'a>(plan: &'a Workspaces, update: &PinUpdateEnvelope) -> Result<&'a Project> {
    let mut matches = plan
        .workspaces
        .iter()
        .filter(|p| p.submodule_v1.as_ref().is_some_and(|c| update.targets(c)));
    let child = matches
        .next()
        .context("submodule pin update child absent from workspace grant")?;
    ensure!(
        matches.next().is_none(),
        "submodule pin update matched multiple children"
    );
    ensure!(
        child.access == Access::Read
            && child.git.repository_id == update.payload.child_repository_id
            && child.binding_generation == update.payload.child_binding_generation
            && child.checkout_head == update.payload.delivered_oid
            && child.git.base == update.payload.delivered_oid
            && child.git.lease.is_none(),
        "submodule pin update child grant differs from authorized payload"
    );
    Ok(child)
}

fn resolve_parent_root(
    primary: &Path,
    plan: &Workspaces,
    update: &PinUpdateEnvelope,
) -> Result<PathBuf> {
    if let Some(sibling) = plan
        .workspaces
        .iter()
        .find(|p| p.git.repository_id == update.payload.parent_repository_id)
    {
        ensure!(
            sibling.access == Access::Write
                && sibling.submodule_v1.is_none()
                && sibling.binding_generation == update.parent_binding_generation
                && sibling.checkout_head == update.payload.parent_commit,
            "submodule pin update parent sibling differs from authorized payload"
        );
        return Ok(checkout_path(primary, sibling.project_id));
    }
    let tree = NodeGit::open(primary).context("primary parent checkout record unavailable")?;
    ensure!(
        tree.grant.repository_id == update.payload.parent_repository_id,
        "submodule pin update parent repository differs from primary grant"
    );
    Ok(primary.to_owned())
}

fn make_journal(
    envelope: &PinUpdateEnvelope,
    child_project_id: Uuid,
    phase: PinUpdatePhase,
) -> PinUpdateJournal {
    PinUpdateJournal {
        envelope: envelope.clone(),
        child_project_id,
        phase,
        original_pin_receipt: PinSourceReceipt {
            repository_id: envelope.payload.child_repository_id,
            binding_generation: envelope.payload.child_binding_generation,
            commit_oid: envelope.payload.old_oid.clone(),
            delivery_receipt_id: None,
        },
        delivered_pin_receipt: PinSourceReceipt {
            repository_id: envelope.payload.child_repository_id,
            binding_generation: envelope.payload.child_binding_generation,
            commit_oid: envelope.payload.delivered_oid.clone(),
            delivery_receipt_id: Some(envelope.payload.delivery_receipt_id),
        },
    }
}

struct StagedSnapshot {
    gitlinks: Vec<(String, String)>,
    non_gitlinks: Vec<String>,
    modules_blob: Option<String>,
}

impl NodeGit {
    fn inspect_staged(&self, dir: &Path) -> Result<StagedSnapshot> {
        let staged = self.ok(dir, &["ls-files", "--stage", "-z"], None)?;
        let mut gitlinks = Vec::new();
        let mut non_gitlinks = Vec::new();
        for entry in staged.split('\0').filter(|e| !e.is_empty()) {
            if let Some(rest) = entry.strip_prefix("160000 ") {
                let (meta, path) = rest.split_once('\t').context("invalid staged gitlink")?;
                let mut parts = meta.split(' ');
                let oid = parts.next().context("missing gitlink oid")?;
                let stage = parts.next().context("missing gitlink stage")?;
                ensure!(
                    stage == "0" && parts.next().is_none(),
                    "unmerged or malformed gitlink entry at {path}"
                );
                gitlinks.push((path.to_owned(), oid.to_owned()));
            } else {
                non_gitlinks.push(entry.to_owned());
            }
        }
        let modules = self.run(
            dir,
            &["rev-parse", "--verify", "--quiet", ":.gitmodules"],
            None,
        )?;
        let modules_blob = modules.ok.then(|| modules.stdout.trim().to_owned());
        Ok(StagedSnapshot {
            gitlinks,
            non_gitlinks,
            modules_blob,
        })
    }

    fn verify_parent_baseline(
        &self,
        parent_root: &Path,
        plan: &Workspaces,
        envelope: &PinUpdateEnvelope,
    ) -> Result<Vec<SubmoduleSource>> {
        let tree = NodeGit::open(parent_root)?;
        ensure!(
            tree.attempt == envelope.attempt_id
                && tree.grant.repository_id == envelope.payload.parent_repository_id
                && tree.repository == self.repository(envelope.payload.parent_repository_id),
            "parent worktree differs from authorized pin update source"
        );
        self.verified_link(&tree.repository, parent_root)?;
        let head = self.ok(parent_root, &["rev-parse", "HEAD"], None)?;
        ensure!(
            head == envelope.payload.parent_commit,
            "parent HEAD ({head}) differs from authorized parent_commit ({})",
            envelope.payload.parent_commit
        );
        let children: Vec<_> = plan
            .children_of(envelope.payload.parent_repository_id)
            .into_iter()
            .cloned()
            .collect();
        let refs: Vec<&SubmoduleSource> = children.iter().collect();
        self.require_authorized_checkout(parent_root, &refs)?;
        Ok(children)
    }

    fn verify_child_checkout(
        &self,
        child_path: &Path,
        child: &Project,
        attempt: Uuid,
    ) -> Result<()> {
        let tree = NodeGit::open(child_path)?;
        ensure!(
            tree.attempt == attempt
                && tree.grant == child.git
                && tree.start == child.checkout_head
                && tree.repository == self.repository(child.git.repository_id),
            "child checkout record differs from authorized delivered commit"
        );
        self.verified_link(&tree.repository, child_path)?;
        let head = self.ok(child_path, &["rev-parse", "HEAD"], None)?;
        ensure!(
            head == child.checkout_head,
            "child checkout HEAD ({head}) differs from authorized delivered_oid ({})",
            child.checkout_head
        );
        self.require_authorized_checkout(child_path, &[])?;
        let status = self.ok(
            child_path,
            &[
                "status",
                "--porcelain=v1",
                "--untracked-files=all",
                "--ignore-submodules=none",
            ],
            None,
        )?;
        ensure!(status.is_empty(), "child checkout has unexpected changes");
        Ok(())
    }

    fn check_staged_pins(
        &self,
        parent_root: &Path,
        children: &[SubmoduleSource],
        envelope: &PinUpdateEnvelope,
        expected_target_oid: &str,
        allow_already_delivered: bool,
    ) -> Result<(StagedSnapshot, bool)> {
        let snap = self.inspect_staged(parent_root)?;
        ensure!(
            snap.modules_blob.as_deref() == Some(envelope.payload.modules_blob_oid.as_str()),
            "staged .gitmodules differs from authorized modules_blob_oid"
        );
        let mut actual_target: Option<String> = None;
        let mut other_actual: BTreeSet<(String, String)> = BTreeSet::new();
        for (p, o) in &snap.gitlinks {
            if p == &envelope.payload.path {
                actual_target = Some(o.clone());
            } else {
                other_actual.insert((p.clone(), o.clone()));
            }
        }
        let other_expected: BTreeSet<(String, String)> = children
            .iter()
            .filter(|c| c.path != envelope.payload.path)
            .map(|c| (c.path.clone(), c.gitlink_oid.clone()))
            .collect();
        ensure!(
            other_actual == other_expected,
            "unrelated submodule pins in the parent index differ from the authorized baseline"
        );
        match actual_target.as_deref() {
            Some(actual) if actual == expected_target_oid => Ok((snap, false)),
            Some(actual) if allow_already_delivered && actual == envelope.payload.delivered_oid => {
                Ok((snap, true))
            }
            actual => Err(PinConflict {
                path: envelope.payload.path.clone(),
                expected_old_oid: expected_target_oid.to_owned(),
                actual_oid: actual.map(str::to_owned),
                requested_oid: envelope.payload.delivered_oid.clone(),
                detail: "parent index gitlink does not match expected pin".into(),
            }
            .into()),
        }
    }

    /// Phase 1 of an authorized pin update: verify authority, parent tree and
    /// actual index old pin `A`, fetch and verify the exact delivered child
    /// commit `C` through existing authenticated sibling machinery, re-check
    /// authority, and durably journal [`PinUpdatePhase::ChildFetched`].
    ///
    /// Leaves the parent index completely unchanged.
    pub fn prepare_pin_update_child(
        &self,
        remote: &Remote,
        primary: &Path,
        plan: &Workspaces,
        envelope: &PinUpdateEnvelope,
        authority: &impl PinUpdateAuthorization,
    ) -> Result<PinUpdateJournal> {
        envelope.validate()?;
        plan.validate()?;
        ensure!(
            plan.submodule_pin_update_v1.as_ref() == Some(envelope),
            "pin update envelope differs from sealed workspace plan"
        );
        authority.check_current(envelope)?;

        let child = find_child(plan, envelope)?;
        let parent_root = resolve_parent_root(primary, plan, envelope)?;
        let children = self.verify_parent_baseline(&parent_root, plan, envelope)?;

        let existing = load_journal(primary)?;
        if let Some(existing) = &existing {
            ensure!(
                existing.envelope == *envelope && existing.child_project_id == child.project_id,
                "existing pin update journal belongs to a different operation or transition"
            );
        }
        let existing_phase = existing.as_ref().map(|j| j.phase);
        match existing_phase {
            Some(PinUpdatePhase::IndexUpdated) => {
                self.check_staged_pins(
                    &parent_root,
                    &children,
                    envelope,
                    &envelope.payload.delivered_oid,
                    false,
                )?;
            }
            Some(PinUpdatePhase::ChildFetched) => {
                self.check_staged_pins(
                    &parent_root,
                    &children,
                    envelope,
                    &envelope.payload.old_oid,
                    true,
                )?;
            }
            None => {
                self.check_staged_pins(
                    &parent_root,
                    &children,
                    envelope,
                    &envelope.payload.old_oid,
                    false,
                )?;
            }
        }

        let child_path = checkout_path(primary, child.project_id);
        let child_ready = self
            .verify_child_checkout(&child_path, child, envelope.attempt_id)
            .is_ok();
        if !child_ready {
            let tree = self
                .start(remote, &child.git, envelope.attempt_id, &child_path)
                .with_context(|| {
                    format!(
                        "missing or unavailable delivered child commit {} in child repository {}",
                        envelope.payload.delivered_oid, envelope.payload.child_repository_id
                    )
                })?;
            ensure!(
                tree.start == envelope.payload.delivered_oid,
                "fetched child revision ({}) differs from authorized delivered_oid ({})",
                tree.start,
                envelope.payload.delivered_oid
            );
            self.verify_child_checkout(&child_path, child, envelope.attempt_id)?;
        }

        // Authority must still be current after the network fetch.
        authority.check_current(envelope)?;

        if let Some(existing) = existing
            && existing.phase == PinUpdatePhase::IndexUpdated
        {
            return Ok(existing);
        }
        let journal = make_journal(envelope, child.project_id, PinUpdatePhase::ChildFetched);
        write_record(&journal_path(primary), &journal)?;
        Ok(journal)
    }

    /// Phase 2 of an authorized pin update: re-check current authority, verify
    /// the [`PinUpdatePhase::ChildFetched`] journal, child checkout `C`, parent
    /// `HEAD` (`A`), and actual parent index pin (`A`), apply
    /// `git update-index --cacheinfo 160000,<delivered_oid>,<path>` with safe
    /// argument handling, verify that only the selected gitlink changed, and
    /// persist [`PinUpdatePhase::IndexUpdated`].
    ///
    /// On restart after `IndexUpdated`, verifies the transition and returns
    /// [`PinUpdateOutcome::Reused`] without re-editing the index.
    pub fn commit_pin_update_index(
        &self,
        primary: &Path,
        plan: &Workspaces,
        envelope: &PinUpdateEnvelope,
        authority: &impl PinUpdateAuthorization,
    ) -> Result<PinUpdateOutcome> {
        envelope.validate()?;
        plan.validate()?;
        ensure!(
            plan.submodule_pin_update_v1.as_ref() == Some(envelope),
            "pin update envelope differs from sealed workspace plan"
        );
        authority.check_current(envelope)?;

        let child = find_child(plan, envelope)?;
        let journal = load_journal(primary)?
            .context("submodule pin update child snapshot has not been prepared")?;
        ensure!(
            journal.envelope == *envelope && journal.child_project_id == child.project_id,
            "pin update journal differs from authorized transition"
        );

        let parent_root = resolve_parent_root(primary, plan, envelope)?;
        let children = self.verify_parent_baseline(&parent_root, plan, envelope)?;
        let child_path = checkout_path(primary, child.project_id);
        self.verify_child_checkout(&child_path, child, envelope.attempt_id)?;

        if journal.phase == PinUpdatePhase::IndexUpdated {
            self.check_staged_pins(
                &parent_root,
                &children,
                envelope,
                &envelope.payload.delivered_oid,
                false,
            )?;
            return Ok(PinUpdateOutcome::Reused);
        }

        let (before, already_delivered) = self.check_staged_pins(
            &parent_root,
            &children,
            envelope,
            &envelope.payload.old_oid,
            true,
        )?;
        if already_delivered {
            let done = make_journal(envelope, child.project_id, PinUpdatePhase::IndexUpdated);
            write_record(&journal_path(primary), &done)?;
            return Ok(PinUpdateOutcome::Reused);
        }

        let index = PathBuf::from(self.ok(
            &parent_root,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
            None,
        )?);
        let kept = index.with_extension("aq-pin-update");
        std::fs::copy(&index, &kept).context("keep the parent index before pin update")?;

        let cacheinfo = format!(
            "160000,{},{}",
            envelope.payload.delivered_oid, envelope.payload.path
        );
        let edited = self
            .ok(
                &parent_root,
                &["update-index", "--cacheinfo", &cacheinfo],
                None,
            )
            .and_then(|_| {
                let (after, _) = self.check_staged_pins(
                    &parent_root,
                    &children,
                    envelope,
                    &envelope.payload.delivered_oid,
                    false,
                )?;
                ensure!(
                    after.non_gitlinks == before.non_gitlinks,
                    "pin update unexpectedly altered non-gitlink index entries"
                );
                Ok(())
            });
        if let Err(error) = edited {
            std::fs::rename(&kept, &index)
                .context("restore parent index after failed pin update")?;
            return Err(error);
        }
        std::fs::remove_file(&kept)?;

        let done = make_journal(envelope, child.project_id, PinUpdatePhase::IndexUpdated);
        write_record(&journal_path(primary), &done)?;
        Ok(PinUpdateOutcome::Applied)
    }

    /// Execute or resume a complete authorized pin update transition (`A -> C`).
    pub fn apply_pin_update(
        &self,
        remote: &Remote,
        primary: &Path,
        plan: &Workspaces,
        envelope: &PinUpdateEnvelope,
        authority: &impl PinUpdateAuthorization,
    ) -> Result<PinUpdateOutcome> {
        self.prepare_pin_update_child(remote, primary, plan, envelope, authority)?;
        self.commit_pin_update_index(primary, plan, envelope, authority)
    }

    /// Apply a verified `IndexUpdated` pin transition into a temporary snapshot
    /// worktree (`<path>.try`) when its `HEAD` still records `parent_commit` (`A`).
    #[cfg(feature = "environment-try")]
    pub(crate) fn apply_verified_pin_to_snapshot(
        &self,
        primary: &Path,
        snapshot_dir: &Path,
        repository: Uuid,
        snapshot_head: &str,
    ) -> Result<()> {
        let plan = workspaces::load(primary)?;
        let Some(journal) = require_applied(primary, &plan)? else {
            return Ok(());
        };
        let update = &journal.envelope;
        if update.payload.parent_repository_id != repository
            || snapshot_head != update.payload.parent_commit
        {
            return Ok(());
        }
        let children: Vec<_> = plan.children_of(repository).into_iter().cloned().collect();
        self.check_staged_pins(
            snapshot_dir,
            &children,
            update,
            &update.payload.old_oid,
            false,
        )?;
        let cacheinfo = format!(
            "160000,{},{}",
            update.payload.delivered_oid, update.payload.path
        );
        self.ok(
            snapshot_dir,
            &["update-index", "--cacheinfo", &cacheinfo],
            None,
        )?;
        Ok(())
    }

    /// Inspect unmerged index entries for a mode `160000` gitlink merge conflict
    /// so callers receive both conflicting revisions (`ours` and `theirs`).
    pub(crate) fn find_gitlink_merge_conflict(
        &self,
        dir: &Path,
    ) -> Result<Option<GitlinkMergeConflict>> {
        #[derive(Default)]
        struct Stages {
            base: Option<String>,
            ours: Option<String>,
            theirs: Option<String>,
        }
        let unmerged = self.ok(dir, &["ls-files", "-u", "-z"], None)?;
        let mut by_path: std::collections::BTreeMap<String, Stages> =
            std::collections::BTreeMap::new();
        for entry in unmerged.split('\0').filter(|e| !e.is_empty()) {
            let Some(rest) = entry.strip_prefix("160000 ") else {
                continue;
            };
            let (meta, path) = rest.split_once('\t').context("invalid unmerged gitlink")?;
            let mut parts = meta.split(' ');
            let oid = parts.next().context("missing unmerged gitlink oid")?;
            let stage = parts.next().context("missing unmerged gitlink stage")?;
            let slot = by_path.entry(path.to_owned()).or_default();
            match stage {
                "1" => slot.base = Some(oid.to_owned()),
                "2" => slot.ours = Some(oid.to_owned()),
                "3" => slot.theirs = Some(oid.to_owned()),
                _ => {}
            }
        }
        Ok(by_path
            .into_iter()
            .next()
            .map(|(path, stages)| GitlinkMergeConflict {
                path,
                base_oid: stages.base,
                ours_oid: stages.ours,
                theirs_oid: stages.theirs,
            }))
    }
}
