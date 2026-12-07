// Included in `recovery/tests.rs`. Task a52a7ecc (2026-12-06): the dashboard benchmark's
// stopped attempt could not be salvaged. Its project ignores `node_modules/`; its stopped
// `/aq/work` holds a real source edit and a top-level `node_modules` link to an install tree
// outside the checkout, which the copy-back refused (`copy_back_refused`). Salvage now copies
// the edit back and drops the link (never following it); anything ambiguous is still held,
// naming the path.
use aq_node_git::{Pushed, test_support as node_git};
use std::os::unix::fs::PermissionsExt;

const LINK_TARGET: &str = "/tmp/aq-dashboard-node_modules";

fn work_file(path: &str, data: &[u8]) -> TreeEntry {
    TreeEntry::File {
        path: path.into(),
        mode: 0o644,
        data: data.to_vec(),
    }
}
/// The stopped `/aq/work`: the project's files, one edited, and the install link.
fn stopped_work(edited: (&str, &[u8])) -> Vec<TreeEntry> {
    let link = TreeEntry::Symlink {
        path: "node_modules".into(),
        target: LINK_TARGET.into(),
    };
    vec![
        work_file(".gitignore", b"node_modules/\n"),
        work_file(edited.0, edited.1),
        link,
    ]
}

/// Through the attempt's real node Git worktree: the salvage keeps the original pending
/// submission (the agent's own result), its commit holds the edit and no `node_modules`,
/// and repeated salvages change nothing and cannot record a second result.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_disposable_node_modules_link_is_dropped_and_the_edit_committed() {
    let central = node_git::Central::start();
    let main = central.head("refs/heads/main").unwrap();
    central.commit("refs/heads/main", &main, ".gitignore", "node_modules/\n");
    let state = tempfile::tempdir().unwrap();
    let node = node_git::node(&state.path().join("repositories"));
    let remote = node_git::remote(&central);
    let checkout = node_git::at(state.path(), 1);
    let grant = central.grant("dashboard", None);
    let worktree = node
        .start(&remote, &grant, Uuid::from_u128(1), &checkout)
        .unwrap();
    let edit = ("a.txt", &b"one\ntwo\n"[..]);
    // The refusal the attempt met: the generic checks refuse the absolute link.
    let refused = aq_sandbox_archive::workspace::check_tree(&stopped_work(edit)).unwrap_err();
    let hold = aq_sandbox_archive::workspace::salvage_hold(&refused);
    assert_eq!(
        hold,
        Some(("copy_back_refused", Some("node_modules".into())))
    );

    let (_dir, mut h, a) = salvage_fixture();
    h.scope.workspace.path = checkout.clone();
    let (_channel, original) = crate::native::result::tests::pending_submission(&mut h);
    let mut sandbox = StoppedArchive::new(&h).await;
    let stopped = tempfile::tempdir().unwrap();
    std::fs::write(stopped.path().join(".gitignore"), b"node_modules/\n").unwrap();
    std::fs::write(stopped.path().join(edit.0), edit.1).unwrap();
    for path in [".gitignore", edit.0] {
        std::fs::set_permissions(
            stopped.path().join(path),
            std::fs::Permissions::from_mode(0o644),
        )
        .unwrap();
    }
    std::os::unix::fs::symlink(LINK_TARGET, stopped.path().join("node_modules")).unwrap();
    for _ in 0..3 {
        // Each retry reads the same stopped sandbox (kept stopped) and claims the same result.
        let saved = sandbox
            .claim(&h, async |_| {
                use aq_sandbox_archive::{tar, workspace::collect_tree};
                let entries = collect_tree(stopped.path(), 1 << 20)?;
                let archive = tar::tree_archive("work", &entries)?;
                Ok(tar::read_named_tree(&archive, 1 << 20, "work")?)
            })
            .await;
        assert_eq!(
            saved.unwrap().unwrap(),
            original,
            "the original source receipt"
        );
        assert_eq!(std::fs::read(checkout.join("a.txt")).unwrap(), edit.1);
        assert!(std::fs::symlink_metadata(checkout.join("node_modules")).is_err());
        assert_eq!(
            std::fs::read_link(stopped.path().join("node_modules")).unwrap(),
            std::path::Path::new(LINK_TARGET)
        );
        assert_eq!(std::fs::read(stopped.path().join(edit.0)).unwrap(), edit.1);
    }
    let status = node_git::git(&checkout, &["status", "--porcelain", "--ignored"]);
    assert_eq!(
        status, "M a.txt",
        "only the edit, nothing ignored or untracked"
    );

    // The journal records exactly one result: a replay is the same, another claim refused.
    let mut first = h.clone();
    salvage_history(&a, &mut first, Some(original.clone()), 5).unwrap();
    let mut again = first.clone();
    salvage_history(&a, &mut again, Some(original.clone()), 6).unwrap();
    assert_eq!(again.digest().unwrap(), first.digest().unwrap());
    assert_eq!(
        first.claim.as_ref().unwrap().submission().unwrap(),
        original
    );
    let (_other_dir, other_history, _) = salvage_fixture(); // another workspace's note
    let other = claim(&other_history, &[]).await.unwrap();
    let mut second = first.clone();
    (second.salvaged, second.stop) = (None, None);
    assert!(salvage_history(&a, &mut second, Some(other), 7).is_err());

    // The result commit (`source::push` finishes the worktree this way).
    let Pushed::Pushed { commit, task_ref } =
        node.finish(&remote, &worktree, "AQ attempt").unwrap()
    else {
        panic!("push conflicted")
    };
    assert_eq!(central.head(&task_ref), Some(commit.clone()));
    let tree = node_git::git(
        &central.remote(),
        &["ls-tree", "-r", "--name-only", &commit],
    );
    assert_eq!(tree, ".gitignore\na.txt", "the edit, no node_modules");
    let shown = node_git::git(&central.remote(), &["show", &format!("{commit}:a.txt")]);
    assert_eq!(shown, "one\ntwo");
    assert!(node_git::git(&checkout, &["status", "--porcelain"]).is_empty());
    // The double's own runtime cannot be dropped on an async worker thread.
    tokio::task::block_in_place(move || drop(central));
}

/// Without a pending submission the salvage note lists the edit and not the link; a
/// checkout that holds `node_modules` (perhaps tracked) or a project that does not ignore it
/// is held, naming the path, and nothing is written.
#[tokio::test]
async fn the_salvage_note_omits_the_link_and_ambiguous_links_are_held() {
    let (dir, h, _) = salvage_fixture();
    let work = dir.path().join("work");
    node_git::git(&work, &["init", "-q"]);
    let gitignore = work.join(".gitignore");
    std::fs::write(&gitignore, b"node_modules/\n").unwrap();
    std::fs::set_permissions(&gitignore, std::fs::Permissions::from_mode(0o644)).unwrap();
    node_git::git(&work, &["add", "."]);
    node_git::git(&work, &["commit", "--quiet", "-m", "base"]);
    let edit = ("kept.txt", &b"edited"[..]);
    let note = claim_archive(&h, async |_| Ok(stopped_work(edit)))
        .await
        .unwrap();
    let conclusion = note.unwrap().conclusion;
    let c = conclusion.as_str();
    assert!(
        c.contains("Changed: kept.txt.") && !c.contains("node_modules"),
        "{c}"
    );

    let held = Some(("copy_back_refused", Some("node_modules".to_owned())));
    let edit = ("kept.txt", &b"again"[..]);
    std::fs::write(work.join("node_modules"), b"tracked\n").unwrap();
    let refused = claim_archive(&h, async |_| Ok(stopped_work(edit))).await;
    assert_eq!(refused.unwrap().err(), held);
    std::fs::remove_file(work.join("node_modules")).unwrap();
    // A tracked path remains protected even if absent from the node's worktree.
    std::fs::write(work.join("node_modules"), b"source\n").unwrap();
    node_git::git(&work, &["add", "--force", "node_modules"]);
    node_git::git(&work, &["commit", "--quiet", "-m", "tracked source"]);
    node_git::git(&work, &["rm", "--quiet", "node_modules"]);
    let refused = claim_archive(&h, async |_| Ok(stopped_work(edit))).await;
    assert_eq!(refused.unwrap().err(), held);
    assert_eq!(std::fs::read(work.join("kept.txt")).unwrap(), b"edited");
    std::fs::write(&gitignore, b"dist/\n").unwrap();
    let mut unignored = stopped_work(edit);
    unignored[0] = work_file(".gitignore", b"dist/\n");
    let refused = claim_archive(&h, async |_| Ok(unignored)).await;
    assert_eq!(refused.unwrap().err(), held);
    assert_eq!(std::fs::read(work.join("kept.txt")).unwrap(), b"edited");
    assert_eq!(std::fs::read(&gitignore).unwrap(), b"dist/\n");
}

/// AQ a3e62332 (attempts e04d9995, b1aa518c, fd5982f7 on 93ac319a): the attempt's node
/// worktree itself holds an untracked top-level `node_modules` link, the same one its stopped
/// `/aq/work` returns, and the project ignores only `node_modules/` (a directory-only rule Git
/// does not apply to a link; `ignored_paths` is unchanged, without the 341735b1 fix). On
/// 93ac319a the salvage refused `node_modules` ("the source checkout holds node_modules"),
/// so the slot stayed held and the source was never retained. Git's HEAD and index prove the
/// link untracked: the salvage now copies the edit back, removes the worktree's own link
/// (never following it) and the result commit reaches the task ref with the edit and no link.
/// The stopped sandbox keeps its tree.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_worktree_install_link_under_a_directory_only_rule_is_retained_as_source() {
    retains_source_without_the_worktree_link("node_modules").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_dist_link_is_omitted_and_the_original_edit_reaches_the_task_ref() {
    retains_source_without_the_worktree_link("dist").await;
}

async fn retains_source_without_the_worktree_link(name: &str) {
    let central = node_git::Central::start();
    let main = central.head("refs/heads/main").unwrap();
    let rules = format!("{name}/\n");
    central.commit("refs/heads/main", &main, ".gitignore", &rules);
    let state = tempfile::tempdir().unwrap();
    let node = node_git::node(&state.path().join("repositories"));
    let remote = node_git::remote(&central);
    let checkout = node_git::at(state.path(), 1);
    let grant = central.grant("dashboard", None);
    let worktree = node
        .start(&remote, &grant, Uuid::from_u128(1), &checkout)
        .unwrap();
    std::os::unix::fs::symlink(LINK_TARGET, checkout.join(name)).unwrap();
    // Git does not ignore the link (`node_modules/` names only a directory), and tracks nothing.
    let untracked = node_git::git(&checkout, &["status", "--porcelain", "--ignored"]);
    assert_eq!(untracked, format!("?? {name}"));

    let (_dir, mut h, _) = salvage_fixture();
    h.scope.workspace.path = checkout.clone();
    let (_channel, original) = crate::native::result::tests::pending_submission(&mut h);
    let mut sandbox = StoppedArchive::new(&h).await;
    let edit = ("a.txt", &b"agent edit\n"[..]);
    for _ in 0..2 {
        let mut entries = stopped_work(edit);
        entries[0] = work_file(".gitignore", rules.as_bytes());
        *entries.last_mut().unwrap() = TreeEntry::Symlink {
            path: name.to_owned(),
            target: LINK_TARGET.to_owned(),
        };
        let saved = sandbox.claim(&h, async |_| Ok(entries)).await;
        assert_eq!(saved.unwrap().unwrap(), original, "the agent's own result");
        assert_eq!(std::fs::read(checkout.join("a.txt")).unwrap(), edit.1);
        assert!(std::fs::symlink_metadata(checkout.join(name)).is_err());
    }
    let status = node_git::git(&checkout, &["status", "--porcelain", "--ignored"]);
    assert_eq!(status, "M a.txt", "only the edit");

    // Retention: the result commit (`source::push`) reaches the task ref.
    let Pushed::Pushed { commit, task_ref } =
        node.finish(&remote, &worktree, "AQ attempt").unwrap()
    else {
        panic!("push conflicted")
    };
    assert_eq!(central.head(&task_ref), Some(commit.clone()));
    let tree = node_git::git(
        &central.remote(),
        &["ls-tree", "-r", "--name-only", &commit],
    );
    assert_eq!(tree, ".gitignore\na.txt", "the edit, no disposable link");
    let shown = node_git::git(&central.remote(), &["show", &format!("{commit}:a.txt")]);
    assert_eq!(shown, "agent edit");
    tokio::task::block_in_place(move || drop(central));
}
