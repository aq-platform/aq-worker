//! Against the local double of the server's git routes (`test_support`).
use crate::test_support::*;
use crate::*;
use std::sync::{Arc, atomic::Ordering};

#[test]
fn first_attempt_clones_later_attempts_fetch_and_push_under_the_lease() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let path = at(state.path(), 1);
    let first = node
        .start(
            &remote,
            &central.grant("t1", None),
            Uuid::from_u128(1),
            &path,
        )
        .unwrap();
    assert_eq!(first.synced, Synced::Cloned);
    assert_eq!(first.start, central.head("refs/heads/main").unwrap());
    std::fs::write(path.join("b.txt"), "two\n").unwrap();
    let Pushed::Pushed { task_ref, commit } = node.finish(&remote, &first, "attempt 1").unwrap()
    else {
        panic!("first push conflicted")
    };
    assert_eq!(task_ref, "refs/heads/aq/t1");
    assert_eq!(central.head("refs/heads/aq/t1").as_ref(), Some(&commit));
    // A handoff successor can start before the predecessor's local cleanup.
    // It reuses the repository and starts at the task branch's leased head.
    let repo = node.repository(Uuid::from_u128(7));
    std::fs::write(repo.join("kept"), "").unwrap();
    let returned = central.grant("t1", Some(commit.clone()));
    let path = at(state.path(), 2);
    let second = node
        .start(&remote, &returned, Uuid::from_u128(2), &path)
        .unwrap();
    node.end(&NodeGit::open(&first.path).unwrap()).unwrap();
    assert!(!first.path.exists() && !record(&first.path).exists());
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), commit);
    assert_eq!(second.synced, Synced::Fetched);
    assert!(repo.join("kept").exists());
    assert_eq!(second.start, commit);
    assert_eq!(
        std::fs::read_to_string(path.join("b.txt")).unwrap(),
        "two\n"
    );
    std::fs::remove_file(path.join("a.txt")).unwrap();
    let Pushed::Pushed { commit: next, .. } = node.finish(&remote, &second, "attempt 2").unwrap()
    else {
        panic!("second push conflicted")
    };
    assert_eq!(
        git(&central.remote(), &["rev-parse", &format!("{next}^")]),
        commit
    );
    node.end(&second).unwrap();

    // Every request carried the node credential and named its attempt.
    let seen = central.seen.lock().unwrap().clone();
    let attempts = [Uuid::from_u128(1), Uuid::from_u128(2)];
    assert!(
        seen.iter().all(|l| attempts
            .iter()
            .any(|a| l.ends_with(&format!("Bearer node-secret {a}")))),
        "{seen:?}"
    );
    assert!(seen.iter().any(|l| l.starts_with("POST git-upload-pack")));
}

#[test]
fn two_slots_work_in_separate_worktrees_of_one_repository_concurrently() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let tasks: Vec<_> = (0..2)
        .map(|n| {
            let (root, grant) = (
                state.path().to_owned(),
                central.grant(&format!("s{n}"), None),
            );
            let remote = remote(&central);
            std::thread::spawn(move || {
                // Each slot is its own process with its own NodeGit on the node's repositories.
                let node = node(&root.join("repositories"));
                let path = at(&root.join(format!("slot{n}")), 10 + n);
                let wt = node
                    .start(&remote, &grant, Uuid::from_u128(10 + n), &path)
                    .unwrap();
                std::fs::write(path.join(format!("slot{n}.txt")), "x").unwrap();
                let pushed = node.finish(&remote, &wt, "slot").unwrap();
                (wt, pushed)
            })
        })
        .collect();
    let done: Vec<_> = tasks.into_iter().map(|t| t.join().unwrap()).collect();
    assert_ne!(done[0].0.path, done[1].0.path);
    assert_eq!(done[0].0.repository, done[1].0.repository);
    let synced: Vec<_> = done.iter().map(|(w, _)| &w.synced).collect();
    assert!(synced.contains(&&Synced::Cloned) && synced.contains(&&Synced::Fetched));
    for (n, (_, pushed)) in done.iter().enumerate() {
        let Pushed::Pushed { commit, .. } = pushed else {
            panic!("conflict")
        };
        assert_eq!(
            central.head(&format!("refs/heads/aq/s{n}")).as_ref(),
            Some(commit)
        );
    }
    let node = node(&state.path().join("repositories"));
    for (wt, _) in &done {
        node.end(wt).unwrap();
        assert!(!wt.path.exists());
    }
    let repo = &done[0].0.repository;
    assert_eq!(
        git(repo, &["worktree", "list", "--porcelain"])
            .matches("worktree ")
            .count(),
        1
    );
    assert_eq!(
        git(repo, &["for-each-ref", "--format=%(refname)", "refs/heads"]),
        ""
    );
    let repositories = std::fs::read_dir(state.path().join("repositories")).unwrap();
    assert_eq!(
        repositories
            .filter(|e| e.as_ref().unwrap().path().is_dir())
            .count(),
        1
    );
}

#[test]
fn a_push_whose_connection_dropped_is_retried_with_the_same_lease() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let path = at(state.path(), 3);
    let wt = node
        .start(
            &remote,
            &central.grant("r1", None),
            Uuid::from_u128(3),
            &path,
        )
        .unwrap();
    std::fs::write(path.join("c.txt"), "three\n").unwrap();
    central.drop_push.store(true, Ordering::SeqCst);
    let Pushed::Pushed { commit, .. } = node.finish(&remote, &wt, "retried").unwrap() else {
        panic!("a retry after a lost reply must see its own push, not a conflict")
    };
    assert_eq!(central.head("refs/heads/aq/r1").as_ref(), Some(&commit));
    // Two push runs; the second found the ref already at its commit.
    assert_eq!(
        central.requests("GET info/refs?service=git-receive-pack"),
        2
    );
    node.end(&wt).unwrap();
}

#[test]
fn stopped_result_push_reuses_the_frozen_commit_after_a_lost_reply() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let mut config = config(state.path());
    config.push_attempts = 1;
    let node = config.node(remote(&central));
    let (attempt, path) = (Uuid::from_u128(34), at(state.path(), 34));
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let tree = runtime
        .block_on(node.start(attempt, path.clone(), central.grant("r2", None)))
        .unwrap();
    std::fs::write(path.join("result.txt"), "stopped source").unwrap();
    let mut frozen = None;
    central.drop_push.store(true, Ordering::SeqCst);
    let result =
        runtime.block_on(
            node.finish_result(path.clone(), attempt, None, None, async |commit| {
                assert!(central.head(&tree.grant.task_ref).is_none());
                frozen = Some(commit);
                Ok(())
            }),
        );
    assert!(result.is_err(), "the first push's reply is lost");
    let frozen = frozen.unwrap();
    assert_eq!(
        central.head(&tree.grant.task_ref).as_deref(),
        Some(frozen.hex.as_str())
    );
    let publication_requests = central.requests("POST git-receive-pack");
    let push_advertisements = central.requests("GET info/refs?service=git-receive-pack");
    let reads = central.requests("GET info/refs?service=git-upload-pack");
    assert!(publication_requests > 0);
    let retry = || {
        node.finish_result(
            path.clone(),
            attempt,
            None,
            Some(frozen.clone()),
            async |_| panic!("the original commit must be reused"),
        )
    };
    let pushed = runtime.block_on(retry()).unwrap();
    assert_eq!(
        pushed,
        Pushed::Pushed {
            commit: frozen.hex.clone(),
            task_ref: tree.grant.task_ref
        }
    );
    assert_eq!(
        central.requests("GET info/refs?service=git-upload-pack"),
        reads + 1
    );
    assert_eq!(
        central.requests("GET info/refs?service=git-receive-pack"),
        push_advertisements
    );
    assert_eq!(
        central.requests("POST git-receive-pack"),
        publication_requests
    );
    assert_eq!(git(&path, &["rev-parse", "HEAD^"]), tree.start);
    git(&path, &["reset", "--hard", "HEAD^"]);
    let changed = runtime.block_on(retry()).unwrap_err();
    assert!(changed.is::<client::WorkspaceChanged>());
    assert_eq!(
        central.requests("POST git-receive-pack"),
        publication_requests
    );
}

/// Another writer's head on the task ref refuses the push with its reason. It
/// is never forced, and the commit stays on the attempt's HEAD for a later push,
/// which lands once the ref is back at a head the attempt may write from.
#[test]
fn a_task_ref_another_writer_moved_is_refused_never_forced_and_the_commit_kept() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let other = git(
        &central.remote(),
        &["commit-tree", "main^{tree}", "-p", "main", "-m", "other"],
    );
    let main = central.head("refs/heads/main");
    // No lease (the offer saw no branch), and a stale lease.
    for (n, lease) in [None, main.clone()].into_iter().enumerate() {
        git(
            &central.remote(),
            &["update-ref", "refs/heads/aq/c1", &other],
        );
        let grant = central.grant("c1", lease.clone());
        let path = at(state.path(), 20 + n as u128);
        let wt = node
            .start(&remote, &grant, Uuid::from_u128(20 + n as u128), &path)
            .unwrap();
        std::fs::write(path.join("d.txt"), "four\n").unwrap();
        let refused = node.finish(&remote, &wt, "conflict").unwrap_err();
        assert!(
            format!("{refused:#}").contains(&format!("is at {other}")),
            "{refused:#}"
        );
        assert_eq!(central.head("refs/heads/aq/c1"), Some(other.clone()));
        let kept = git(&path, &["rev-parse", "HEAD"]);
        assert_eq!(git(&path, &["show", "HEAD:d.txt"]), "four");
        // The ref is back where the grant leased it: the same commit lands.
        match &lease {
            Some(lease) => git(
                &central.remote(),
                &["update-ref", "refs/heads/aq/c1", lease],
            ),
            None => git(&central.remote(), &["update-ref", "-d", "refs/heads/aq/c1"]),
        };
        let Pushed::Pushed { commit, .. } = node.finish(&remote, &wt, "retry").unwrap() else {
            panic!("the retried push conflicted")
        };
        assert_eq!(commit, kept);
        assert_eq!(central.head("refs/heads/aq/c1"), Some(kept));
        node.end(&wt).unwrap();
    }
}

/// A handoff of two changed files: the push is confirmed only when central's
/// task ref is at the commit, and the successor starts with both edits. A push
/// central never confirms is an error (no `Pushed`), and the edits stay in the
/// worktree for the retry, which confirms the same commit.
#[test]
fn a_handoff_of_two_changed_files_is_confirmed_and_the_successor_reads_both() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let path = at(state.path(), 50);
    let first = node
        .start(
            &remote,
            &central.grant("h2", None),
            Uuid::from_u128(50),
            &path,
        )
        .unwrap();
    std::fs::create_dir_all(path.join(".github/workflows")).unwrap();
    std::fs::write(path.join(".github/workflows/ci.yml"), "on: push\n").unwrap();
    std::fs::write(path.join("README.md"), "# handoff\n").unwrap();
    central.refuse.store(true, Ordering::SeqCst);
    assert!(node.finish(&remote, &first, "handoff").is_err());
    assert_eq!(central.head("refs/heads/aq/h2"), None, "not confirmed");
    assert!(path.join("README.md").exists() && path.join(".github/workflows/ci.yml").exists());
    central.refuse.store(false, Ordering::SeqCst);
    let Pushed::Pushed { task_ref, commit } = node.finish(&remote, &first, "handoff").unwrap()
    else {
        panic!("the retried handoff push conflicted")
    };
    assert_eq!(central.head(&task_ref).as_ref(), Some(&commit));
    let changed = git(
        &central.remote(),
        &["diff", "--name-only", &format!("{commit}^"), &commit],
    );
    assert_eq!(changed, ".github/workflows/ci.yml\nREADME.md");
    node.end(&first).unwrap();
    let next = at(state.path(), 51);
    let successor = node
        .start(
            &remote,
            &central.grant("h2", Some(commit.clone())),
            Uuid::from_u128(51),
            &next,
        )
        .unwrap();
    assert_eq!(successor.start, commit);
    assert_eq!(
        std::fs::read_to_string(next.join("README.md")).unwrap(),
        "# handoff\n"
    );
    assert_eq!(
        std::fs::read_to_string(next.join(".github/workflows/ci.yml")).unwrap(),
        "on: push\n"
    );
    node.end(&successor).unwrap();
}

#[test]
fn a_grant_that_is_not_a_task_branch_is_refused_before_git_runs() {
    let central = Central::start();
    let mut grant = central.grant("v1", None);
    grant.validate().unwrap();
    for bad in [
        "refs/heads/main",
        "refs/heads/aq/",
        "refs/heads/aq/a/../b",
        "refs/heads/aq/-x y",
    ] {
        grant.task_ref = bad.into();
        assert!(grant.validate().is_err(), "{bad}");
    }
    let mut grant = central.grant("v1", None);
    grant.endpoint = "/v1/git/other".into();
    assert!(grant.validate().is_err());
    let mut grant = central.grant("v1", None);
    grant.base = "--upload-pack=touch".into();
    assert!(grant.validate().is_err());
}

fn creator() -> GitAuthor {
    GitAuthor {
        name: "Zoë Creator".into(),
        email: "Zoë+AQ@example.invalid".into(),
    }
}

fn identities(dir: &Path, commit: &str) -> String {
    git(
        dir,
        &["show", "--no-patch", "--format=%an <%ae>|%cn <%ce>", commit],
    )
}

/// The async face: the grant comes from the server, and a later call (a later
/// boot) finishes and ends the worktree from its record alone.
#[test]
fn a_node_reads_its_grant_then_finishes_and_ends_from_the_worktree_record() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let attempt = Uuid::from_u128(40);
    central
        .grants
        .lock()
        .unwrap()
        .insert(attempt, central.grant("n1", None));
    let node = config(state.path()).node(remote(&central));
    let path = at(state.path(), 40);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let grant = runtime
        .block_on(node.grant(attempt, Duration::from_secs(5)))
        .unwrap()
        .unwrap();
    let wt = runtime
        .block_on(node.start(attempt, path.clone(), grant))
        .unwrap();
    assert_eq!(wt.grant.task_ref, "refs/heads/aq/n1");
    git(&path, &["commit", "--allow-empty", "-m", "pre-authored"]);
    let preauthored = git(&path, &["rev-parse", "HEAD"]);
    let verify = |id, repository, head: &str| {
        runtime.block_on(node.verify_checkout(
            id,
            path.clone(),
            repository,
            wt.grant.task_ref.clone(),
            head.to_owned(),
        ))
    };
    let repository = wt.grant.repository_id;
    verify(attempt, repository, &preauthored).unwrap();
    assert!(verify(Uuid::new_v4(), repository, &preauthored).is_err());
    assert!(verify(attempt, Uuid::new_v4(), &preauthored).is_err());
    assert!(verify(attempt, repository, &wt.start).is_err());
    let dot_git = path.join(".git");
    let moved = state.path().join("checkout-metadata");
    std::fs::rename(&dot_git, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &dot_git).unwrap();
    assert!(verify(attempt, repository, &preauthored).is_err());
    std::fs::remove_file(&dot_git).unwrap();
    std::fs::rename(moved, dot_git).unwrap();
    let preauthored_identity = identities(&path, &preauthored);
    std::fs::write(path.join("e.txt"), "five\n").unwrap();
    assert!(
        verify(attempt, repository, &preauthored).is_err(),
        "untracked file"
    );
    let again = config(state.path()).node(remote(&central));
    let (_, pushed) = runtime
        .block_on(again.finish_as(path.clone(), "done".into(), Some(creator())))
        .unwrap();
    let Pushed::Pushed { commit, .. } = pushed else {
        panic!("conflict")
    };
    assert_eq!(central.head("refs/heads/aq/n1"), Some(commit.clone()));
    let expected = format!(
        "{} <{}>|{} <{}>",
        creator().name,
        creator().email,
        config(state.path()).author_name,
        config(state.path()).author_email
    );
    assert_eq!(identities(&path, &commit), expected);
    assert_eq!(git(&path, &["rev-parse", "HEAD^"]), preauthored);
    assert_eq!(identities(&path, &preauthored), preauthored_identity);
    let (_, retry) = runtime
        .block_on(again.finish_as(path.clone(), "done".into(), Some(creator())))
        .unwrap();
    assert!(matches!(retry, Pushed::Pushed { commit: oid, .. } if oid == commit));
    runtime.block_on(again.end(path.clone())).unwrap();
    assert!(!path.exists() && !record(&path).exists());
    runtime.block_on(again.end(path.clone())).unwrap();
    let absent = runtime.block_on(node.grant(Uuid::from_u128(41), Duration::from_secs(5)));
    assert_eq!(absent.unwrap(), None);
}

#[tokio::test]
async fn only_not_found_means_the_attempt_has_no_grant() {
    use axum::{Router, http::StatusCode, routing::get};

    let app = Router::new().route(
        "/v1/git/grants/{status}",
        get(
            async |axum::extract::Path(status): axum::extract::Path<Uuid>| {
                (StatusCode::from_u16(status.as_u128() as u16).unwrap(), "{}")
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async { axum::serve(listener, app).await.unwrap() });
    let remote = Remote::new(&origin, "node-secret", None);
    let lookup = |code| remote.grant(Uuid::from_u128(code), Duration::from_secs(2));
    assert_eq!(lookup(404).await.unwrap(), None);
    for status in [302, 401, 403, 429, 500, 503] {
        assert!(
            lookup(status)
                .await
                .unwrap_err()
                .to_string()
                .contains(&status.to_string())
        );
    }
    assert!(
        lookup(200)
            .await
            .unwrap_err()
            .to_string()
            .contains("git grant shape")
    );
    server.abort();
    assert!(server.await.unwrap_err().is_cancelled());
    assert!(
        lookup(404)
            .await
            .unwrap_err()
            .to_string()
            .contains("git grant request failed")
    );
}

/// A returned task: its branch has `b.txt` (and, when `clash`, its own `a.txt`);
/// main has moved on with a new `a.txt` since. The grant's base stays the
/// replaced attempt's, so a merge of `base` would bring in nothing.
fn returned_task(central: &Central, task: &str, clash: bool, update: bool) -> Grant {
    let base = central.head("refs/heads/main").unwrap();
    let task_ref = format!("refs/heads/aq/{task}");
    let mut head = central.commit(&task_ref, &base, "b.txt", "branch\n");
    if clash {
        head = central.commit(&task_ref, &head, "a.txt", "branch\n");
    }
    central.commit("refs/heads/main", &base, "a.txt", "main\n");
    let mut grant = central.grant(task, Some(head));
    (grant.base, grant.update_from_main) = (base, update);
    grant
}

#[test]
fn a_returned_task_starts_from_its_branch_head_without_main() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let grant = returned_task(&central, "w1", false, false);
    let path = at(state.path(), 30);
    let wt = node
        .start(&remote, &grant, Uuid::from_u128(30), &path)
        .unwrap();
    assert_eq!(
        git(&path, &["rev-parse", "HEAD"]),
        grant.lease.clone().unwrap()
    );
    assert_eq!(
        std::fs::read_to_string(path.join("a.txt")).unwrap(),
        "one\n"
    );
    assert!(wt.conflicts.is_empty());
    let note = checkout_note(&path).unwrap();
    assert!(note.contains(wt.grant.lease.as_deref().unwrap()));
    assert!(note.contains("did not integrate current main"));
    node.end(&wt).unwrap();
}

/// The sandbox's `/aq/main`: central main as fetched, beside the task's own
/// checkout, recorded, replaced by a later start and removed with the attempt.
#[test]
fn the_main_view_checks_out_current_main_beside_the_worktree_and_ends_with_it() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let grant = returned_task(&central, "w9", false, false);
    let path = at(state.path(), 39);
    let mut wt = node
        .start(&remote, &grant, Uuid::from_u128(39), &path)
        .unwrap();
    let main = central.head("refs/heads/main").unwrap();
    assert_eq!(wt.main.as_deref(), Some(main.as_str()));
    git(
        &wt.repository,
        &["update-ref", "refs/remotes/central/main", &wt.start],
    );
    assert_eq!(main_note(&path), None);
    node.add_main_view(&remote, &mut wt).unwrap();
    let main = central.head("refs/heads/main").unwrap();
    assert_eq!(wt.main.as_deref(), Some(main.as_str()));
    assert_eq!(NodeGit::open(&path).unwrap().main, wt.main);
    let view = main_view(&path);
    assert_eq!(
        std::fs::read_to_string(view.join("a.txt")).unwrap(),
        "main\n"
    );
    assert!(
        !view.join("b.txt").exists(),
        "the view is main, not the task branch"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("b.txt")).unwrap(),
        "branch\n"
    );
    let note = main_note(&path).unwrap();
    assert!(note.contains(&main) && note.contains(SANDBOX_MAIN));
    std::fs::write(view.join("stale.txt"), "x").unwrap();
    node.add_main_view(&remote, &mut wt).unwrap();
    assert!(
        !view.join("stale.txt").exists(),
        "a later start replaces the view"
    );
    node.end(&wt).unwrap();
    assert!(!view.exists() && !path.exists());
}

#[test]
fn update_from_main_commits_a_clean_merge_of_the_main_head() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let grant = returned_task(&central, "w2", false, true);
    let path = at(state.path(), 31);
    let author = creator();
    let wt = node
        .start_as(
            &remote,
            &grant,
            Uuid::from_u128(31),
            &path,
            Some(author.identity()),
        )
        .unwrap();
    let worker = config(state.path());
    assert_eq!(
        identities(&path, "HEAD"),
        format!(
            "{} <{}>|{} <{}>",
            author.name, author.email, worker.author_name, worker.author_email
        )
    );
    let parents = git(&path, &["rev-list", "--parents", "-n1", "HEAD"]);
    assert_eq!(wt.prepared.as_deref(), parents.split_whitespace().next());
    let (lease, main) = (
        grant.lease.clone().unwrap(),
        central.head("refs/heads/main").unwrap(),
    );
    assert_eq!(
        parents.split(' ').skip(1).collect::<Vec<_>>(),
        [lease.as_str(), &main]
    );
    assert!(wt.conflicts.is_empty());
    let note = checkout_note(&path).unwrap();
    assert!(note.contains("The merge was clean") && note.contains("AQ handles Git publication"));
    assert_eq!(
        std::fs::read_to_string(path.join("a.txt")).unwrap(),
        "main\n"
    );
    assert_eq!(
        std::fs::read_to_string(path.join("b.txt")).unwrap(),
        "branch\n"
    );
    assert_eq!(git(&path, &["status", "--porcelain"]), "");
    let Pushed::Pushed { commit, .. } = node.finish(&remote, &wt, "repair").unwrap() else {
        panic!("conflict")
    };
    assert_eq!(central.head("refs/heads/aq/w2"), Some(commit));
    node.end(&wt).unwrap();
}

#[test]
fn update_from_main_leaves_conflict_markers_committed_and_lists_the_paths() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let grant = returned_task(&central, "w3", true, true);
    let path = at(state.path(), 32);
    let wt = node
        .start(&remote, &grant, Uuid::from_u128(32), &path)
        .unwrap();
    assert_eq!(wt.conflicts, ["a.txt"]);
    let text = std::fs::read_to_string(path.join("a.txt")).unwrap();
    assert!(
        text.contains("<<<<<<<") && text.contains(">>>>>>>"),
        "{text}"
    );
    let parents = git(&path, &["rev-list", "--parents", "-n1", "HEAD"]);
    assert_eq!(wt.prepared.as_deref(), parents.split_whitespace().next());
    assert_eq!(parents.split(' ').count(), 3, "the merge is committed");
    assert_eq!(git(&path, &["status", "--porcelain"]), "");
    assert!(checkout_note(&path).unwrap().contains("a.txt"));
    node.end(&wt).unwrap();
}

#[cfg(feature = "environment-job")]
#[test]
fn an_environment_job_fetches_its_commit_into_the_existing_repository_with_the_job_header() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let id = Uuid::from_u128(7);
    let attempt = at(state.path(), 1);
    let first = node
        .start(
            &remote,
            &central.grant("t1", None),
            Uuid::from_u128(1),
            &attempt,
        )
        .unwrap();
    node.end(&first).unwrap();
    let repo = node.repository(id);
    std::fs::write(repo.join("kept"), "").unwrap();
    // Pushed after the node's last fetch.
    let main = central.head("refs/heads/main").unwrap();
    let commit = central.commit("refs/heads/aq/t2", &main, "b.txt", "two\n");
    let job = Uuid::from_u128(9);
    let path = state.path().join("jobs").join(job.to_string());

    let synced = node.checkout(&remote, job, id, &commit, &path).unwrap();
    assert_eq!(synced, Synced::Fetched);
    assert!(repo.join("kept").exists(), "never re-cloned");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), commit);
    assert_eq!(
        std::fs::read_to_string(path.join("b.txt")).unwrap(),
        "two\n"
    );
    let seen = central.seen.lock().unwrap().clone();
    let tagged: Vec<_> = seen
        .iter()
        .filter(|l| l.contains(&format!("job={job}")))
        .collect();
    assert!(!tagged.is_empty(), "{seen:?}");
    // The job header alone, no attempt, and only fetches.
    assert!(
        tagged
            .iter()
            .all(|l| l.contains("Bearer node-secret  job=") && !l.contains("receive-pack")),
        "{seen:?}"
    );
    node.discard(id, &path).unwrap();
    assert!(!path.exists());
    assert!(git(&repo, &["worktree", "list"]).lines().count() == 1);

    // Anything but a full object id never reaches git.
    let before = central.seen.lock().unwrap().len();
    assert!(node.checkout(&remote, job, id, "HEAD", &path).is_err());
    assert_eq!(central.seen.lock().unwrap().len(), before);
    // A refused fetch (claim lost) adds no worktree.
    central.refuse.store(true, Ordering::SeqCst);
    assert!(node.checkout(&remote, job, id, &commit, &path).is_err());
    assert!(!path.exists());

    // A worktree whose directory a crash removed is pruned from every repository.
    central.refuse.store(false, Ordering::SeqCst);
    node.checkout(&remote, job, id, &commit, &path).unwrap();
    std::fs::remove_dir_all(&path).unwrap();
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 2);
    node.prune().unwrap();
    assert_eq!(git(&repo, &["worktree", "list"]).lines().count(), 1);
}

/// Spec 0017 §6.2: a checkpoint commits the agent's live tree the way the
/// result is committed and force-pushes it to the attempt's try ref. It never
/// moves the task ref or touches the worktree, so the final push still holds
/// its lease.
#[cfg(feature = "environment-try")]
#[test]
fn the_final_result_push_still_succeeds_after_a_checkpoint() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let (attempt, path) = (Uuid::from_u128(50), at(state.path(), 50));
    let wt = node
        .start(&remote, &central.grant("c1", None), attempt, &path)
        .unwrap();
    let head = git(&path, &["rev-parse", "HEAD"]);
    let author = creator();
    let who = Some((author.name.as_str(), author.email.as_str()));
    // The agent's live tree, as the copy-back would write it.
    let live = |text: &'static str| {
        move |tree: &Path| -> Result<()> {
            std::fs::write(tree.join("a.txt"), text)?;
            std::fs::write(tree.join("b.txt"), "two\n")?;
            std::fs::write(tree.join(".gitignore"), "*.log\n")?;
            std::fs::write(tree.join("x.log"), "noise\n")?;
            Ok(())
        }
    };
    let try_ref = format!("refs/heads/aq-try/{attempt}");
    assert_eq!(crate::try_ref(attempt), try_ref);

    let first = node
        .checkpoint(&remote, &wt, "AQ attempt", who, live("first\n"))
        .unwrap();
    assert_eq!(central.head(&try_ref), Some(first.clone()));
    let at_remote = |args: &[&str]| git(&central.remote(), args);
    assert_eq!(at_remote(&["rev-parse", &format!("{first}^")]), head);
    assert_eq!(at_remote(&["show", &format!("{first}:a.txt")]), "first");
    assert!(!at_remote(&["ls-tree", "--name-only", &first]).contains("x.log"));
    let expected = format!(
        "{} <{}>|AQ node <node@aq.invalid>",
        author.name, author.email
    );
    assert_eq!(identities(&central.remote(), &first), expected);
    // The task ref, the worktree, its index and HEAD are untouched.
    assert_eq!(central.head("refs/heads/aq/c1"), None);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), head);
    assert_eq!(git(&path, &["status", "--porcelain"]), "");
    assert_eq!(
        std::fs::read_to_string(path.join("a.txt")).unwrap(),
        "one\n"
    );
    let worktrees = || git(&wt.repository, &["worktree", "list"]).lines().count();
    assert_eq!(worktrees(), 2, "the checkpoint's own worktree is removed");

    // The next try force-updates the try ref; a failed fill pushes nothing.
    let second = node
        .checkpoint(&remote, &wt, "AQ attempt", who, live("second\n"))
        .unwrap();
    assert_ne!(second, first);
    assert_eq!(central.head(&try_ref), Some(second.clone()));
    let failed = |_: &Path| -> Result<()> { anyhow::bail!("copy refused") };
    assert!(node.checkpoint(&remote, &wt, "x", who, failed).is_err());
    assert_eq!(central.head(&try_ref), Some(second.clone()));
    assert_eq!(worktrees(), 2);

    // The copy-back writes the same tree: the result is the same commit
    // content on the attempt's HEAD, pushed under the original lease.
    live("second\n")(&path).unwrap();
    let Pushed::Pushed { task_ref, commit } =
        node.finish_as(&remote, &wt, "AQ attempt", who).unwrap()
    else {
        panic!("the checkpoint moved the task ref")
    };
    assert_eq!(task_ref, "refs/heads/aq/c1");
    assert_eq!(central.head(&task_ref), Some(commit.clone()));
    assert_eq!(at_remote(&["rev-parse", &format!("{commit}^")]), head);
    let tree = |c: &str| at_remote(&["rev-parse", &format!("{c}^{{tree}}")]);
    assert_eq!(tree(&commit), tree(&second));
    node.end(&wt).unwrap();
}

/// A recorded commit moves only the attempt's HEAD: nothing is pushed, the
/// worktree's files stay as they are, an unchanged tree records nothing, a
/// HEAD that moved meanwhile is never overwritten, and the result is
/// committed on top of the recorded commit.
#[cfg(feature = "environment-try")]
#[test]
fn a_recorded_commit_moves_only_head_and_the_result_descends_from_it() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let (attempt, path) = (Uuid::from_u128(51), at(state.path(), 51));
    let wt = node
        .start(&remote, &central.grant("c2", None), attempt, &path)
        .unwrap();
    let base = git(&path, &["rev-parse", "HEAD"]);
    let live = |tree: &Path| -> Result<()> { Ok(std::fs::write(tree.join("t.txt"), "test\n")?) };
    let recorded = node.record(&wt, "Add failing test", None, live).unwrap();
    assert_ne!(recorded, base);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), recorded);
    assert_eq!(git(&path, &["rev-parse", &format!("{recorded}^")]), base);
    assert_eq!(
        git(&path, &["log", "-1", "--format=%s"]),
        "Add failing test"
    );
    assert!(
        !path.join("t.txt").exists(),
        "the worktree's files are untouched"
    );
    assert_eq!(central.head("refs/heads/aq/c2"), None, "nothing is pushed");
    assert_eq!(central.head(&crate::try_ref(attempt)), None);
    let worktrees = || git(&wt.repository, &["worktree", "list"]).lines().count();
    assert_eq!(worktrees(), 2, "the snapshot's own worktree is removed");
    // The same tree again records nothing.
    assert_eq!(node.record(&wt, "again", None, live).unwrap(), recorded);
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), recorded);
    // HEAD moved while the snapshot ran: the snapshot's commit is not kept.
    let race = |tree: &Path| -> Result<()> {
        std::fs::write(tree.join("t.txt"), "other\n")?;
        git(&path, &["update-ref", "--no-deref", "HEAD", &base]);
        Ok(())
    };
    assert!(node.record(&wt, "raced", None, race).is_err());
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), base);
    git(&path, &["update-ref", "--no-deref", "HEAD", &recorded]);
    // The copy-back's final tree is committed on the recorded commit.
    std::fs::write(path.join("t.txt"), "test\n").unwrap();
    std::fs::write(path.join("a.txt"), "fixed\n").unwrap();
    let Pushed::Pushed { commit, .. } = node.finish(&remote, &wt, "AQ attempt").unwrap() else {
        panic!("the push conflicted")
    };
    assert_eq!(central.head("refs/heads/aq/c2").as_ref(), Some(&commit));
    let parent = git(&central.remote(), &["rev-parse", &format!("{commit}^")]);
    assert_eq!(parent, recorded);
    node.end(&wt).unwrap();
}

/// A record answers once its commit is on HEAD; the push to the task ref runs
/// in the background. A refused push does not fail the record: its reason is
/// kept beside the worktree, and the next record pushes the newest HEAD. The
/// result then descends from the pushed commits.
#[cfg(feature = "environment-try")]
#[test]
fn recorded_commits_are_pushed_in_the_background_and_a_failure_waits_for_the_next_record() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = config(state.path()).node(remote(&central));
    let (attempt, path) = (Uuid::from_u128(54), at(state.path(), 54));
    let task_ref = "refs/heads/aq/c4";
    let failed = path.with_extension(PUSH_FAILED);
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        node.start(attempt, path.clone(), central.grant("c4", None))
            .await
            .unwrap();
        let record = |message: &str, files: &'static [(&'static str, &'static str)]| {
            let fill = move |tree: &Path| -> Result<()> {
                for (name, text) in files {
                    std::fs::write(tree.join(name), text)?;
                }
                Ok(())
            };
            node.checkpoint(path.clone(), Some((message.into(), None)), None, fill, ())
        };
        let first = record("Add failing test", &[("t.txt", "test\n")])
            .await
            .unwrap();
        node.pushed(&path).await;
        assert_eq!(central.head(task_ref).as_ref(), Some(&first));
        assert!(!failed.exists());

        central.refuse_push.store(true, Ordering::SeqCst);
        let files: &[(&str, &str)] = &[("t.txt", "test\n"), ("u.txt", "more\n")];
        let second = record("More", files).await.unwrap();
        node.pushed(&path).await;
        assert_eq!(git(&path, &["rev-parse", "HEAD"]), second);
        assert_eq!(central.head(task_ref).as_ref(), Some(&first));
        let reason = std::fs::read_to_string(&failed).unwrap();
        assert!(reason.contains("refused (HTTP 403)"), "{reason}");

        central.refuse_push.store(false, Ordering::SeqCst);
        assert_eq!(record("More", files).await.unwrap(), second);
        node.pushed(&path).await;
        assert_eq!(central.head(task_ref).as_ref(), Some(&second));
        assert!(!failed.exists());

        for (name, text) in [
            ("t.txt", "test\n"),
            ("u.txt", "more\n"),
            ("a.txt", "fixed\n"),
        ] {
            std::fs::write(path.join(name), text).unwrap();
        }
        let (_, Pushed::Pushed { commit, .. }) = node
            .finish(path.clone(), "AQ attempt".into())
            .await
            .unwrap()
        else {
            panic!("the result push conflicted")
        };
        let parent = git(&central.remote(), &["rev-parse", &format!("{commit}^")]);
        assert_eq!(parent, second);
        node.end(path.clone()).await.unwrap();
    });
}

/// A request while a push runs asks for one more run only: the newest HEAD is
/// pushed once after the running push, never queued behind older ones.
#[tokio::test(flavor = "multi_thread")]
async fn a_newer_push_request_replaces_pending_ones() {
    let pusher = Arc::new(Pusher::new());
    let runs = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let (started_tx, mut started) = tokio::sync::mpsc::unbounded_channel();
    let (go_tx, go) = std::sync::mpsc::channel::<()>();
    let go = Arc::new(std::sync::Mutex::new(go));
    let job = {
        let runs = runs.clone();
        move || {
            runs.fetch_add(1, Ordering::SeqCst);
            started_tx.send(()).unwrap();
            go.lock().unwrap().recv().unwrap();
        }
    };
    pusher.request(job.clone());
    started.recv().await.unwrap();
    for _ in 0..3 {
        pusher.request(job.clone());
    }
    go_tx.send(()).unwrap();
    started.recv().await.unwrap();
    go_tx.send(()).unwrap();
    pusher.idle().await;
    assert_eq!(runs.load(Ordering::SeqCst), 2);
}

/// One writer per task ref: a second attempt holding the same grant's lease
/// cannot push over the first attempt's recorded commit.
#[cfg(feature = "environment-try")]
#[test]
fn a_second_writer_cannot_push_over_a_recorded_commit() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let grant = central.grant("c3", None);
    let (first, second) = (at(state.path(), 52), at(state.path(), 53));
    let one = node
        .start(&remote, &grant, Uuid::from_u128(52), &first)
        .unwrap();
    let two = node
        .start(&remote, &grant, Uuid::from_u128(53), &second)
        .unwrap();
    let write = |text: &'static str| {
        move |tree: &Path| -> Result<()> { Ok(std::fs::write(tree.join("w.txt"), text)?) }
    };
    let recorded = node.record(&one, "one", None, write("one\n")).unwrap();
    node.push_head(&remote, &first).unwrap();
    node.record(&two, "two", None, write("two\n")).unwrap();
    let refused = node.push_head(&remote, &second).unwrap_err();
    assert!(
        format!("{refused:#}").contains("another writer"),
        "{refused:#}"
    );
    std::fs::write(second.join("w.txt"), "two\n").unwrap();
    assert!(node.finish(&remote, &two, "two").is_err());
    assert_eq!(central.head("refs/heads/aq/c3"), Some(recorded));
    node.end(&one).unwrap();
    node.end(&two).unwrap();
    assert!(!second.with_extension(PUSH_FAILED).exists());
}

/// aq-git refuses a mid-run push without an LFS receipt: the attempt makes no
/// further mid-run push, and the result push still runs.
#[cfg(feature = "environment-try")]
#[test]
fn an_lfs_refusal_stops_mid_run_pushes_for_the_attempt() {
    use std::os::unix::fs::PermissionsExt as _;
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let path = at(state.path(), 55);
    let wt = node
        .start(
            &remote,
            &central.grant("c5", None),
            Uuid::from_u128(55),
            &path,
        )
        .unwrap();
    let hook = central.remote().join("hooks/pre-receive");
    std::fs::create_dir_all(hook.parent().unwrap()).unwrap();
    std::fs::write(
        &hook,
        format!("#!/bin/sh\necho 'aq-git: push rejected: {LFS_PUSH_REFUSED}' >&2\nexit 1\n"),
    )
    .unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    let live = |tree: &Path| -> Result<()> { Ok(std::fs::write(tree.join("l.txt"), "lfs\n")?) };
    node.record(&wt, "lfs", None, live).unwrap();
    node.push_head(&remote, &path).unwrap();
    assert!(path.with_extension(PUSH_LFS).exists());
    assert!(!path.with_extension(PUSH_FAILED).exists());
    let pushes = central.requests("POST git-receive-pack");
    node.push_head(&remote, &path).unwrap();
    assert_eq!(
        central.requests("POST git-receive-pack"),
        pushes,
        "no further mid-run push"
    );
    std::fs::remove_file(&hook).unwrap();
    std::fs::write(path.join("l.txt"), "lfs\n").unwrap();
    let Pushed::Pushed { commit, .. } = node.finish(&remote, &wt, "AQ attempt").unwrap() else {
        panic!("the result push conflicted")
    };
    assert_eq!(central.head("refs/heads/aq/c5"), Some(commit));
    node.end(&wt).unwrap();
    assert!(!path.with_extension(PUSH_LFS).exists());
}

#[test]
fn test_git_prefers_the_pinned_sandbox_git_then_the_native_runtime() {
    let all = |_: &Path| true;
    assert_eq!(
        select_git(&GIT_CANDIDATES, all),
        Some("/opt/git/bin/git"),
        "the pinned sandbox Git wins"
    );
    let native_and_system = |p: &Path| p != Path::new("/opt/git/bin/git");
    assert_eq!(
        select_git(&GIT_CANDIDATES, native_and_system),
        Some("/opt/aq-git-runtime/bin/git")
    );
    let system_only = |p: &Path| p == Path::new("/usr/bin/git");
    assert_eq!(
        select_git(&GIT_CANDIDATES, system_only),
        Some("/usr/bin/git")
    );
    assert_eq!(select_git(&GIT_CANDIDATES, |_| false), None);
}

#[test]
fn test_git_is_an_existing_candidate() {
    let selected = git_executable();
    assert!(GIT_CANDIDATES.contains(&selected));
    assert!(Path::new(selected).is_file(), "{selected} must exist");
}

#[test]
fn sibling_grants_checkout_exact_revisions_and_replay_only_writable_outputs() {
    use axum::{
        Json, Router,
        http::HeaderMap,
        routing::{get, put},
    };
    use serde_json::{Value, json};
    use std::sync::{Arc, Mutex};
    use workspaces::{Access, Project, Workspaces, checkout_path, project_endpoint};

    let plan = Arc::new(Mutex::new(Workspaces::default()));
    let receipts = Arc::new(Mutex::new(Vec::<Value>::new()));
    let grants = plan.clone();
    let received = receipts.clone();
    let router = Router::new()
        .route(
            "/v1/git/grants/{id}/workspaces",
            get(move |headers: HeaderMap| async move {
                assert_eq!(headers["authorization"], "Bearer node-secret");
                Json(grants.lock().unwrap().clone())
            }),
        )
        .route(
            "/v1/git/grants/{id}/workspaces/result",
            put(
                move |headers: HeaderMap, Json(value): Json<Value>| async move {
                    assert_eq!(headers["authorization"], "Bearer node-secret");
                    received.lock().unwrap().push(value);
                    axum::http::StatusCode::NO_CONTENT
                },
            ),
        );
    let central = Central::start_with(router);
    let base = central.head("refs/heads/main").unwrap();
    let (read, write, unchanged) = (
        Uuid::from_u128(12),
        Uuid::from_u128(13),
        Uuid::from_u128(14),
    );
    let project = |id, access, name| {
        let mut grant = central.grant(name, None);
        grant.repository_id = id;
        grant.endpoint = project_endpoint(id, id);
        Project {
            lfs_v1: None,
            submodule_v1: None,
            project_id: id,
            project_revision: 5,
            binding_generation: 2,
            access,
            checkout_head: grant.base.clone(),
            git: grant,
        }
    };
    plan.lock().unwrap().workspaces = vec![
        project(read, Access::Read, "source"),
        project(write, Access::Write, "output"),
        project(unchanged, Access::Write, "unchanged"),
    ];
    let state = tempfile::tempdir().unwrap();
    let node = config(state.path()).node(remote(&central));
    let primary = state.path().join("primary");
    let attempt = Uuid::from_u128(77);
    tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap().block_on(async {
        node.start_siblings(attempt, &primary, Duration::from_secs(10), true).await.unwrap();
        for id in [read, write, unchanged] {
            let path = checkout_path(&primary, id);
            assert_eq!(git(&path, &["rev-parse", "HEAD"]), base);
        }
        std::fs::write(checkout_path(&primary, read).join("a.txt"), "cannot publish").unwrap();
        std::fs::write(checkout_path(&primary, write).join("a.txt"), "write-only update").unwrap();
        node.finish_siblings(attempt, &primary, None).await.unwrap();
        let head = central.head("refs/heads/aq/output").unwrap();
        assert!(central.head("refs/heads/aq/source").is_none());
        assert!(central.head("refs/heads/aq/unchanged").is_none());
        std::fs::write(checkout_path(&primary, write).join("a.txt"), "late edit").unwrap();
        node.finish_siblings(attempt, &primary, None).await.unwrap();
        assert_eq!(central.head("refs/heads/aq/output"), Some(head.clone()));
        let payload = json!({"workspaces":[
            {"project_id":write,"repository_id":write,"result":{"status":"pushed","head":head}},
            {"project_id":unchanged,"repository_id":unchanged,"result":{"status":"unchanged","head":base}}
        ]});
        assert_eq!(*receipts.lock().unwrap(), [payload.clone(), payload]);
        node.end_siblings(&primary).await.unwrap();
        assert_eq!(workspaces::load(&primary).unwrap(), Workspaces::default());
        let head = central.head("refs/heads/aq/output").unwrap();
        let mut resumed_grant = project(write, Access::Write, "output");
        resumed_grant.git.lease = Some(head.clone());
        resumed_grant.checkout_head = head.clone();
        plan.lock().unwrap().workspaces = vec![resumed_grant];
        let successor = Uuid::from_u128(78);
        node.start_siblings(successor, &primary, Duration::from_secs(10), true).await.unwrap();
        let resumed = checkout_path(&primary, write);
        assert_eq!(git(&resumed, &["rev-parse", "HEAD"]), head);
        assert_eq!(std::fs::read(resumed.join("a.txt")).unwrap(), b"write-only update");
        node.finish_siblings(successor, &primary, None).await.unwrap();
        assert_eq!(receipts.lock().unwrap().last().unwrap(), &json!({"workspaces":[{
            "project_id":write,"repository_id":write,"result":{"status":"unchanged","head":head}
        }]}));
        node.end_siblings(&primary).await.unwrap();
    });
}

#[test]
fn old_git_wildcard_400_is_absence_but_other_400s_are_refused() {
    use axum::{Router, extract::Path, http::StatusCode, routing::get};
    let old = Router::new().route(
        "/v1/git/grants/{attempt}/workspaces",
        get(|| async {
            (
                StatusCode::BAD_REQUEST,
                "Invalid URL: Cannot parse `repository` with value `grants`: UUID parsing failed: invalid character",
            )
        }),
    );
    let new = Router::new().route(
        "/v1/git/grants/{attempt}/workspaces",
        get(|Path(_): Path<Uuid>| async { (StatusCode::BAD_REQUEST, "invalid sealed grant") }),
    );
    let old = Central::start_with(old);
    let new = Central::start_with(new);
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let attempt = Uuid::from_u128(90);
            let timeout = Duration::from_secs(10);
            assert_eq!(
                remote(&old).workspaces(attempt, timeout).await.unwrap(),
                workspaces::Workspaces::default()
            );
            assert!(remote(&new).workspaces(attempt, timeout).await.is_err());
        });
}

#[test]
fn read_only_git_is_an_optional_resource_in_the_frozen_attempt_plan() {
    use workspaces::Workspaces;
    let legacy = serde_json::json!({"workspaces": [], "services": []});
    let plan: Workspaces = serde_json::from_value(legacy.clone()).unwrap();
    assert!(!plan.read_only_git);
    assert!(!plan.has_resources());
    assert_eq!(serde_json::to_value(plan).unwrap(), legacy);

    let requested = serde_json::json!({"workspaces": [], "read_only_git": true});
    let git: Workspaces = serde_json::from_value(requested).unwrap();
    assert!(git.has_resources());
    assert!(git.read_only_git && git.services.is_empty());
}

#[test]
fn a_bundle_home_supports_sealed_projects_and_service_only_grants() {
    use axum::{Json, Router, routing::get};
    use std::sync::{Arc, Mutex};
    use workspaces::{Access, Project, Service, Workspaces};

    let plan = Arc::new(Mutex::new(Workspaces::default()));
    let grants = plan.clone();
    let central = Central::start_with(Router::new().route(
        "/v1/git/grants/{attempt}/workspaces",
        get(move || async move { Json(grants.lock().unwrap().clone()) }),
    ));
    let state = tempfile::tempdir().unwrap();
    let node = config(state.path()).node(remote(&central));
    let attempt = Uuid::from_u128(81);
    let timeout = Duration::from_secs(10);
    let primary = state.path().join("archive-home");
    std::fs::create_dir(&primary).unwrap();
    std::fs::write(primary.join("original"), "bundle source").unwrap();
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            assert!(node.grant(attempt, timeout).await.unwrap().is_none());
            assert!(
                node.start_siblings(attempt, &primary, timeout, true)
                    .await
                    .is_err()
            );
            node.start_siblings(attempt, &primary, timeout, false)
                .await
                .unwrap();

            // A history-only grant owns the same snapshot lifetime as a sibling.
            plan.lock().unwrap().read_only_git = true;
            node.start_siblings(attempt, &primary, timeout, true)
                .await
                .unwrap();
            let snapshots = primary.with_extension("snapshots");
            std::fs::create_dir_all(snapshots.join("git-source")).unwrap();
            node.end_siblings(&primary).await.unwrap();
            assert!(!snapshots.exists());
            assert!(primary.join("original").is_file());
            plan.lock().unwrap().read_only_git = false;

            plan.lock().unwrap().services.push(Service::Postgres);
            assert!(
                node.start_siblings(attempt, &primary, timeout, false)
                    .await
                    .is_err()
            );
            node.start_siblings(attempt, &primary, timeout, true)
                .await
                .unwrap();
            assert_eq!(
                workspaces::load(&primary).unwrap().services,
                [Service::Postgres]
            );
            node.end_siblings(&primary).await.unwrap();
            assert!(primary.join("original").is_file());

            let project = Uuid::from_u128(19);
            let mut git = central.grant("related", None);
            git.endpoint = workspaces::project_endpoint(project, git.repository_id);
            let checkout_head = git.base.clone();
            *plan.lock().unwrap() = Workspaces {
                workspaces: vec![Project {
                    lfs_v1: None,
                    submodule_v1: None,
                    project_id: project,
                    project_revision: 1,
                    binding_generation: 1,
                    access: Access::Read,
                    checkout_head: checkout_head.clone(),
                    git,
                }],
                ..Workspaces::default()
            };
            assert!(node.grant(attempt, timeout).await.unwrap().is_none());
            node.start_siblings(attempt, &primary, timeout, true)
                .await
                .unwrap();
            assert_eq!(
                test_support::git(
                    &workspaces::checkout_path(&primary, project),
                    &["rev-parse", "HEAD"]
                ),
                checkout_head,
            );
            node.end_siblings(&primary).await.unwrap();
            assert_eq!(
                std::fs::read(primary.join("original")).unwrap(),
                b"bundle source"
            );
        });
}

#[test]
fn sibling_hydrates_retained_commit_absent_from_advertised_branches() {
    use axum::{Router, http::HeaderMap, routing::get};
    use workspaces::project_endpoint;

    let state = tempfile::tempdir().unwrap();
    let source = state.path().join("source");
    std::fs::create_dir(&source).unwrap();
    git(&source, &["init", "-b", "retained"]);
    std::fs::write(source.join("proof.txt"), "retained sibling contents").unwrap();
    git(&source, &["add", "proof.txt"]);
    git(
        &source,
        &[
            "-c",
            "user.name=test",
            "-c",
            "user.email=test@example.invalid",
            "commit",
            "-m",
            "retained",
        ],
    );
    let oid = git(&source, &["rev-parse", "HEAD"]);
    let file = state.path().join("retained.bundle");
    git(
        &source,
        &["bundle", "create", file.to_str().unwrap(), "retained"],
    );
    let bytes = std::fs::read(file).unwrap();
    let attempt = Uuid::from_u128(25);
    let project = Uuid::from_u128(55);
    let central = Central::start_with(Router::new().route(
        "/v1/git/workspaces/{project}/{repo}/aq-source-bundle",
        get(move |headers: HeaderMap| {
            let bytes = bytes.clone();
            async move {
                assert_eq!(headers["authorization"], "Bearer node-secret");
                assert_eq!(headers["aq-attempt"], attempt.to_string());
                use sha2::{Digest, Sha256};
                let digest = format!("{:x}", Sha256::digest(&bytes));
                (
                    [
                        ("content-type", "application/x-git-bundle".into()),
                        ("aq-workspace-bundle-sha256", digest),
                        ("aq-workspace-bundle-size", bytes.len().to_string()),
                    ],
                    bytes,
                )
            }
        }),
    ));
    let mut grant = central.grant("retained", None);
    assert_ne!(grant.base, oid);
    grant.base = oid.clone();
    grant.repository_id = project;
    grant.endpoint = project_endpoint(project, project);
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let checkout = state.path().join("checkout");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let checked = checkout.clone();
    runtime.block_on(async {
        tokio::task::spawn_blocking(move || node.start(&remote, &grant, attempt, &checked))
            .await
            .unwrap()
            .unwrap()
    });
    assert_eq!(git(&checkout, &["rev-parse", "HEAD"]), oid);
    assert_eq!(
        std::fs::read_to_string(checkout.join("proof.txt")).unwrap(),
        "retained sibling contents"
    );
}

/// Incompressible-ish text: a fetch of it takes many chunks of the double.
fn noise(bytes: usize) -> String {
    let mut x: u64 = 0x9e37_79b9_7f4a_7c15;
    (0..bytes)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            char::from(b"0123456789abcdef"[(x & 15) as usize])
        })
        .collect()
}

/// Waits (real time) for what the git process or the double does; never
/// decides what a test checks.
fn wait_for(what: &str, done: impl Fn() -> bool) {
    let until = std::time::Instant::now() + Duration::from_secs(120);
    while !done() {
        assert!(
            std::time::Instant::now() < until,
            "waited too long for {what}"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A node on `clock`, with a command timeout far below the stall window
/// (or, with `stall` above it, far above).
fn clocked(root: &Path, command_s: u64, stall_s: u64, step: Option<u32>) -> NodeGit {
    let mut config = config(root);
    config.command_timeout_ms = command_s * 1000;
    config.fetch_stall_timeout_ms = Some(stall_s * 1000);
    config.seed_step_commits = step;
    node_with(config)
}

/// Moves `clock` past the stall window until `start` has ended.
fn stall_out<T>(clock: &ManualClock, start: &std::thread::JoinHandle<T>, window: Duration) {
    while !start.is_finished() {
        clock.advance(window + Duration::from_secs(1));
        let until = std::time::Instant::now() + Duration::from_secs(2);
        while !start.is_finished() && std::time::Instant::now() < until {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

#[test]
fn a_seed_that_keeps_arriving_completes_far_past_the_command_timeout() {
    let central = Central::start();
    let main = central.head("refs/heads/main").unwrap();
    central.commit("refs/heads/main", &main, "big.txt", &noise(2_000_000));
    let state = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::default());
    let node = clocked(state.path(), 10, 60, None).with_clock(clock.clone());
    let repositories = node.repositories().to_owned();
    // Git reads its pack in pkt-lines of up to 64 KiB: each chunk holds a whole one.
    let hold = Hold::new(None, 160 * 1024);
    *central.hold.lock().unwrap() = Some(hold.clone());
    let (grant, remote, path) = (
        central.grant("big", None),
        remote(&central),
        at(state.path(), 30),
    );
    let start = std::thread::spawn(move || node.start(&remote, &grant, Uuid::from_u128(30), &path));
    wait_for("the pack reply", || hold.held.load(Ordering::SeqCst) == 1);
    let stored = || seeding(&repositories).first().map_or(0, |s| s.stored_bytes);
    let (mut elapsed, mut lines) = (Duration::ZERO, vec![]);
    while !start.is_finished()
        && hold.sent.load(Ordering::SeqCst) < hold.chunks.load(Ordering::SeqCst)
    {
        // Half a window passes before each chunk: each gap is quiet for
        // less than the window, all of them together for far more than
        // the command timeout.
        let before = stored();
        clock.advance(Duration::from_secs(30));
        elapsed += Duration::from_secs(30);
        let sent = hold.sent.load(Ordering::SeqCst);
        hold.release(1);
        wait_for("the chunk to arrive", || {
            start.is_finished()
                || (hold.sent.load(Ordering::SeqCst) > sent
                    && (stored() > before
                        || hold.sent.load(Ordering::SeqCst) == hold.chunks.load(Ordering::SeqCst)))
        });
        lines.extend(seeding(&repositories).iter().map(Seeding::line));
    }
    let worktree = start.join().unwrap().unwrap();
    assert_eq!(worktree.synced, Synced::Cloned);
    assert!(elapsed > Duration::from_secs(10 * 10), "{elapsed:?}");
    assert_eq!(
        std::fs::read_to_string(worktree.path.join("big.txt"))
            .unwrap()
            .len(),
        2_000_000
    );
    let id = Uuid::from_u128(7);
    assert!(
        lines
            .iter()
            .any(|l| l.starts_with(&format!("seeding repository {id}: "))
                && l.contains(" MB so far")),
        "{lines:?}"
    );
    // A complete seed is no longer reported.
    assert!(seeding(&repositories).is_empty());
}

#[test]
fn a_fetch_that_stalls_is_killed_after_the_no_progress_window() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::default());
    // The command timeout is far above the window: only the window can stop it.
    let node = clocked(state.path(), 86_400, 60, None).with_clock(clock.clone());
    let remote = remote(&central);
    let first = node
        .start(
            &remote,
            &central.grant("s1", None),
            Uuid::from_u128(31),
            &at(state.path(), 31),
        )
        .unwrap();
    let main = central.head("refs/heads/main").unwrap();
    central.commit("refs/heads/main", &main, "more.txt", &noise(100_000));
    let hold = Hold::new(None, 1 << 20);
    *central.hold.lock().unwrap() = Some(hold.clone());
    let grant = central.grant("s2", None);
    let (path, node) = (at(state.path(), 32), Arc::new(node));
    let start = {
        let (node, remote) = (node.clone(), remote.clone());
        std::thread::spawn(move || node.start(&remote, &grant, Uuid::from_u128(32), &path))
    };
    wait_for("the pack reply", || hold.held.load(Ordering::SeqCst) == 1);
    stall_out(&clock, &start, Duration::from_secs(60));
    let error = format!("{:#}", start.join().unwrap().unwrap_err());
    assert!(
        error.contains("git fetch failed") && error.contains("s without fetch progress"),
        "{error}"
    );
    assert!(clock.now() < Duration::from_secs(86_400));
    // The repository is unharmed; the next fetch is incremental again.
    *central.hold.lock().unwrap() = None;
    let again = node
        .start(
            &remote,
            &central.grant("s2", None),
            Uuid::from_u128(33),
            &at(state.path(), 33),
        )
        .unwrap();
    assert_eq!(again.synced, Synced::Fetched);
    node.end(&first).unwrap();
}

#[test]
fn a_killed_seed_resumes_from_its_finished_steps_on_another_slot() {
    let central = Central::start();
    let mut head = central.head("refs/heads/main").unwrap();
    for n in 0..6 {
        head = central.commit(
            "refs/heads/main",
            &head,
            &format!("f{n}.txt"),
            &format!("{n}\n"),
        );
    }
    let state = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::default());
    // Two slots of one node: their own NodeGit, the node's repositories.
    let slot = || clocked(state.path(), 86_400, 60, Some(2)).with_clock(clock.clone());
    let remote = remote(&central);
    // The first step (two commits) arrives; the next one stalls.
    let hold = Hold::new(Some("deepen-relative"), 1 << 20);
    *central.hold.lock().unwrap() = Some(hold.clone());
    let one = slot();
    let repositories = one.repositories().to_owned();
    let repo = one.repository(Uuid::from_u128(7));
    let start = {
        let (grant, remote, path) = (
            central.grant("r", None),
            remote.clone(),
            at(&state.path().join("slot1"), 40),
        );
        std::thread::spawn(move || one.start(&remote, &grant, Uuid::from_u128(40), &path))
    };
    wait_for("the second step's pack", || {
        hold.held.load(Ordering::SeqCst) == 1
    });
    stall_out(&clock, &start, Duration::from_secs(60));
    let error = format!("{:#}", start.join().unwrap().unwrap_err());
    assert!(error.contains("s without fetch progress"), "{error}");
    // What the first step fetched stayed.
    assert!(repo.join("shallow").is_file());
    assert_eq!(
        git(&repo, &["rev-parse", "refs/remotes/central/main"]),
        head
    );
    let [seed] = &seeding(&repositories)[..] else {
        panic!("one seed in progress")
    };
    assert_eq!(seed.steps, 2);
    assert!(
        seed.line().contains("stopped: git fetch failed"),
        "{}",
        seed.line()
    );
    // Each fetch can take more than one request; one depth step, then a deepen.
    let mut steps = central.fetches.lock().unwrap().clone();
    steps.dedup();
    assert_eq!(steps, ["depth", "deepen"]);

    *central.hold.lock().unwrap() = None;
    let before = central.fetches.lock().unwrap().len();
    let two = slot();
    let worktree = two
        .start(
            &remote,
            &central.grant("r", None),
            Uuid::from_u128(41),
            &at(&state.path().join("slot2"), 41),
        )
        .unwrap();
    assert_eq!(worktree.synced, Synced::Cloned);
    let resumed = central.fetches.lock().unwrap()[before..].to_vec();
    assert!(
        !resumed.is_empty() && resumed.iter().all(|f| f == "deepen" || f == "unshallow"),
        "the seed started over: {resumed:?}"
    );
    assert!(!repo.join("shallow").exists());
    assert_eq!(
        git(&repo, &["rev-list", "--count", "refs/remotes/central/main"]),
        "7"
    );
    assert!(seeding(&repositories).is_empty());
    // Seeded: the next attempt, on either slot, only fetches.
    let before = central.fetches.lock().unwrap().len();
    let next = slot()
        .start(
            &remote,
            &central.grant("r2", None),
            Uuid::from_u128(42),
            &at(&state.path().join("slot1"), 42),
        )
        .unwrap();
    assert_eq!(next.synced, Synced::Fetched);
    let later = central.fetches.lock().unwrap()[before..].to_vec();
    assert!(later.iter().all(|f| f == "full"), "{later:?}");
}

#[test]
fn slots_that_need_a_repository_while_it_seeds_share_the_one_seed() {
    let central = Central::start();
    let main = central.head("refs/heads/main").unwrap();
    central.commit("refs/heads/main", &main, "big.txt", &noise(500_000));
    let state = tempfile::tempdir().unwrap();
    let clock = Arc::new(ManualClock::default());
    let hold = Hold::new(None, 1 << 20);
    *central.hold.lock().unwrap() = Some(hold.clone());
    let slot = |n: u128| {
        let node = clocked(state.path(), 86_400, 60, None).with_clock(clock.clone());
        let (grant, remote) = (central.grant(&format!("p{n}"), None), remote(&central));
        let path = at(&state.path().join(format!("slot{n}")), 50 + n);
        std::thread::spawn(move || node.start(&remote, &grant, Uuid::from_u128(50 + n), &path))
    };
    let one = slot(1);
    wait_for("the seed's pack reply", || {
        hold.held.load(Ordering::SeqCst) == 1
    });
    // The second slot waits for the seed instead of starting its own.
    let two = slot(2);
    let repositories = state.path().join("repositories");
    assert_eq!(seeding(&repositories).len(), 1);
    hold.release(1_000);
    let synced = [one, two].map(|t| t.join().unwrap().unwrap().synced);
    assert_eq!(synced, [Synced::Cloned, Synced::Fetched]);
    let mut fetches = central.fetches.lock().unwrap().clone();
    fetches.dedup();
    assert_eq!(fetches, ["depth"]);
    assert_eq!(hold.held.load(Ordering::SeqCst), 1);
    assert!(seeding(&repositories).is_empty());
}

#[test]
fn returned_main_lfs_rule_or_gitlink_refuses_plain_grant_and_preserves_merged_candidate() {
    for submodule in [false, true] {
        let central = Central::start();
        let state = tempfile::tempdir().unwrap();
        let grant = returned_task(&central, "new-requirements", false, true);
        let main = central.head("refs/heads/main").unwrap();
        if submodule {
            let seed = central.dir.path().join("seed");
            git(&seed, &["checkout", "--detach", &main]);
            std::fs::write(
                seed.join(".gitmodules"),
                "[submodule \"shared\"]\n path = deps/shared\n url = ./child\n",
            )
            .unwrap();
            git(&seed, &["add", ".gitmodules"]);
            git(
                &seed,
                &[
                    "update-index",
                    "--add",
                    "--cacheinfo",
                    &format!("160000,{main},deps/shared"),
                ],
            );
            git(&seed, &["commit", "-m", "gitlink"]);
            git(&seed, &["push", "origin", "HEAD:refs/heads/main"]);
        } else {
            central.commit(
                "refs/heads/main",
                &main,
                ".gitattributes",
                "*.bin filter=lfs diff=lfs merge=lfs -text\n",
            );
        }
        let node = config(state.path()).node(remote(&central));
        let attempt = Uuid::from_u128(900);
        let path = at(state.path(), 900);
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                node.start(attempt, path.clone(), grant.clone())
                    .await
                    .unwrap();
                let candidate = git(&path, &["rev-parse", "HEAD"]);
                assert_ne!(candidate, grant.lease.clone().unwrap());
                let error = node
                    .start_siblings(attempt, &path, Duration::from_secs(10), false)
                    .await
                    .unwrap_err();
                assert!(
                    error
                        .to_string()
                        .contains("unsupported workspace source hydration")
                );
                assert_eq!(git(&path, &["rev-parse", "HEAD"]), candidate);
                assert_eq!(std::fs::read(path.join("b.txt")).unwrap(), b"branch\n");
                assert!(NodeGit::open(&path).is_ok());
            });
    }
}

/// M4: a read-only submodule child is its own exact checkout at the gitlink
/// OID (never child main), refused for any mismatch before the plan is sealed,
/// and two attempts on different revisions of one child tear down independently.
#[test]
fn submodule_child_checks_out_exact_gitlink_and_refuses_mismatches() {
    use axum::{Json, Router, extract::Path as UrlPath, routing::get};
    use std::collections::HashMap;
    use std::sync::Mutex;
    use workspaces::{Workspaces, checkout_path};

    let plans: Arc<Mutex<HashMap<Uuid, Workspaces>>> = Arc::default();
    let served = plans.clone();
    let central = Central::start_with(Router::new().route(
        "/v1/git/grants/{attempt}/workspaces",
        get(move |UrlPath(attempt): UrlPath<Uuid>| async move {
            Json(
                served
                    .lock()
                    .unwrap()
                    .get(&attempt)
                    .cloned()
                    .unwrap_or_default(),
            )
        }),
    ));
    let fixture = central.submodule_fixture();
    assert_eq!(
        central.head("refs/heads/child-main").as_ref(),
        Some(&fixture.child_b),
        "child main advanced past the pinned revision"
    );
    let state = tempfile::tempdir().unwrap();
    let node = config(state.path()).node(remote(&central));
    let (parent_repository, child_project, child_repository) =
        (Uuid::from_u128(7), Uuid::from_u128(31), Uuid::from_u128(32));
    let child = |commit: &str, gitlink: &str| {
        fixture.child(
            child_project,
            child_repository,
            parent_repository,
            commit,
            gitlink,
        )
    };
    let timeout = Duration::from_secs(20);
    let (first, second) = (Uuid::from_u128(301), Uuid::from_u128(302));
    let (primary_a, primary_b) = (at(state.path(), 301), at(state.path(), 302));
    let mut parent_b = central.grant("parent-b", None);
    parent_b.base = fixture.parent_b.clone();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        node.start(first, primary_a.clone(), central.grant("parent-a", None))
            .await
            .unwrap();
        node.start(second, primary_b.clone(), parent_b)
            .await
            .unwrap();
        assert_eq!(git(&primary_a, &["rev-parse", "HEAD"]), fixture.parent_a);
        // The trusted parent keeps an empty placeholder; nothing is initialized.
        let placeholder = primary_a.join("deps/shared");
        assert!(placeholder.is_dir() && std::fs::read_dir(&placeholder).unwrap().next().is_none());

        let plan = |project| Workspaces {
            workspaces: vec![project],
            ..Workspaces::default()
        };
        let mut stranger = child(&fixture.parent_a, &fixture.child_a);
        stranger.submodule_v1.as_mut().unwrap().parent_repository_id = Uuid::from_u128(99);
        let mut moved = child(&fixture.parent_a, &fixture.child_a);
        moved.submodule_v1.as_mut().unwrap().path = "deps/other".into();
        let mut plain = child(&fixture.parent_a, &fixture.child_a);
        plain.submodule_v1 = None;
        let cases = [
            // Wrong OID: child main (B) is not the recorded gitlink.
            (
                child(&fixture.parent_a, &fixture.child_b),
                "submodule gitlinks differ",
            ),
            (
                child(&fixture.parent_b, &fixture.child_a),
                "parent commit differs",
            ),
            (stranger, "unauthorized gitlink"),
            (moved, "submodule gitlinks differ"),
            // An ordinary read-only sibling cannot stand in for the gitlink.
            (
                plain,
                "unsupported workspace source hydration (submodule_v1)",
            ),
        ];
        for (project, expected) in cases {
            plans.lock().unwrap().insert(first, plan(project));
            let error = node
                .start_siblings(first, &primary_a, timeout, true)
                .await
                .unwrap_err();
            assert!(format!("{error:#}").contains(expected), "{error:#}");
            assert!(!primary_a.with_extension("workspaces.json").exists());
            assert!(!checkout_path(&primary_a, child_project).exists());
        }

        plans
            .lock()
            .unwrap()
            .insert(first, plan(child(&fixture.parent_a, &fixture.child_a)));
        plans
            .lock()
            .unwrap()
            .insert(second, plan(child(&fixture.parent_b, &fixture.child_b)));
        node.start_siblings(first, &primary_a, timeout, true)
            .await
            .unwrap();
        node.start_siblings(second, &primary_b, timeout, true)
            .await
            .unwrap();
        let (child_a, child_b) = (
            checkout_path(&primary_a, child_project),
            checkout_path(&primary_b, child_project),
        );
        assert_eq!(git(&child_a, &["rev-parse", "HEAD"]), fixture.child_a);
        assert_eq!(git(&child_b, &["rev-parse", "HEAD"]), fixture.child_b);
        assert_eq!(
            std::fs::read(child_a.join("shared.txt")).unwrap(),
            CHILD_A_BYTES
        );
        assert_eq!(
            std::fs::read(child_b.join("shared.txt")).unwrap(),
            CHILD_B_BYTES
        );
        // A separate repository cache per child repository, never the parent's.
        assert_ne!(
            NodeGit::open(&child_a).unwrap().repository,
            NodeGit::open(&primary_a).unwrap().repository
        );
        // A restart replays the sealed plan without changing either checkout.
        node.start_siblings(first, &primary_a, timeout, true)
            .await
            .unwrap();
        assert!(
            git(
                &primary_a,
                &["status", "--porcelain", "--ignore-submodules=none"]
            )
            .is_empty()
        );

        node.end_siblings(&primary_a).await.unwrap();
        assert!(!child_a.exists());
        assert_eq!(git(&child_b, &["rev-parse", "HEAD"]), fixture.child_b);
        assert!(git(&child_b, &["status", "--porcelain"]).is_empty());
        assert_eq!(
            std::fs::read(child_b.join("shared.txt")).unwrap(),
            CHILD_B_BYTES
        );
        node.end_siblings(&primary_b).await.unwrap();
        assert!(!child_b.exists());
    });
}

#[cfg(feature = "environment-try")]
#[test]
fn recorded_merge_is_pinned_and_preserves_both_parents() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let grant = returned_task(&central, "merge", false, false);
    let path = at(state.path(), 90);
    let mut wt = node
        .start(&remote, &grant, Uuid::from_u128(90), &path)
        .unwrap();
    node.add_main_view(&remote, &mut wt).unwrap();
    let main = wt.main.clone().unwrap();
    let original = wt.start.clone();
    let request = |wt: &Worktree, alias: &str, text: &str| {
        node.record_snapshot(wt, ("merge", Some(alias)), None, None, |tree| {
            Ok(std::fs::write(tree.join("a.txt"), text)?)
        })
    };
    assert!(
        !serde_json::to_value(&grant)
            .unwrap()
            .as_object()
            .unwrap()
            .contains_key("allow_merge")
    );
    assert!(
        request(&wt, "main", "main\n")
            .unwrap_err()
            .is::<MergeRefused>()
    );
    assert!(!commit_note(&path).unwrap().contains("Merge main"));
    wt.grant.allow_merge = true;
    for alias in ["refs/heads/main", "--help", "HEAD", "other", &main] {
        assert!(
            request(&wt, alias, "main\n")
                .unwrap_err()
                .is::<MergeRefused>()
        );
    }
    let mut sibling = wt.clone();
    sibling.grant.endpoint = format!(
        "/v1/git/workspaces/{}/{}",
        Uuid::from_u128(2),
        grant.repository_id
    );
    assert!(
        request(&sibling, "main", "main\n")
            .unwrap_err()
            .is::<MergeRefused>()
    );
    assert!(
        request(&wt, "main", "stale\n")
            .unwrap_err()
            .to_string()
            .contains("a.txt")
    );
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), original);
    // A newer main after preparation cannot change the requested parent.
    central.commit("refs/heads/main", &main, "later", "later\n");
    let merged = request(&wt, "main", "main\n").unwrap();
    assert_eq!(
        git(&path, &["log", "-1", "--format=%P"]),
        format!("{original} {main}")
    );
    assert_eq!(request(&wt, "main", "main\n").unwrap(), merged);
    assert_eq!(central.head(&grant.task_ref), Some(original));
    // The background push of a recorded merge puts it on the task branch.
    node.push_head(&remote, &path).unwrap();
    assert_eq!(central.head(&grant.task_ref), Some(merged.clone()));
    std::fs::write(path.join("a.txt"), "main\n").unwrap();
    std::fs::write(path.join("b.txt"), "after merge\n").unwrap();
    let Pushed::Pushed { commit, .. } = node.finish(&remote, &wt, "finish").unwrap() else {
        panic!("unexpected conflict")
    };
    assert_eq!(central.head(&grant.task_ref), Some(commit));
    assert_eq!(git(&path, &["rev-parse", "HEAD^"]), merged);
    node.end(&wt).unwrap();
}

#[cfg(feature = "environment-try")]
#[test]
fn recorded_merge_requires_resolution_and_keeps_ancestry_for_an_unchanged_tree() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let mut grant = returned_task(&central, "resolve", true, false);
    grant.allow_merge = true;
    let path = at(state.path(), 91);
    let mut wt = node
        .start(&remote, &grant, Uuid::from_u128(91), &path)
        .unwrap();
    node.add_main_view(&remote, &mut wt).unwrap();
    assert!(commit_note(&path).unwrap().contains("Merge main"));
    let err = node
        .record_snapshot(&wt, ("Merge", Some("main")), None, None, |tree| {
            Ok(std::fs::write(
                tree.join("a.txt"),
                "<<<<<<< HEAD\nbranch\n=======\nmain\n>>>>>>> main\n",
            )?)
        })
        .unwrap_err();
    assert!(err.to_string().contains("a.txt"), "{err:#}");
    assert_eq!(git(&path, &["rev-parse", "HEAD"]), wt.start);
    let commit = node
        .record_snapshot(
            &wt,
            ("Keep our resolution", Some("main")),
            None,
            None,
            |_| Ok(()),
        )
        .unwrap();
    assert_ne!(commit, wt.start);
    assert_eq!(
        git(&path, &["log", "-1", "--format=%P"]),
        format!("{} {}", wt.start, wt.main.as_ref().unwrap())
    );
    assert_eq!(
        git(&path, &["rev-parse", "HEAD^{tree}"]),
        git(&path, &["rev-parse", "HEAD^^{tree}"])
    );
    node.end(&wt).unwrap();
}

#[cfg(feature = "environment-try")]
#[test]
fn retained_branch_is_fetched_verified_and_merged_by_exact_alias() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let mut grant = central.grant("explicit", None);
    let handle = Uuid::new_v4();
    let reference = format!("refs/aq-git/retained/{handle}");
    let tip = central.commit(&reference, &grant.base, "feature.txt", "feature\n");
    let alias = "requested/feature/topic";
    grant.branches.insert(
        alias.into(),
        BranchPin {
            head: tip.clone(),
            retention_handle: handle,
        },
    );
    let path = at(state.path(), 97);
    let mut wt = node
        .start(&remote, &grant, Uuid::from_u128(97), &path)
        .unwrap();
    assert!(wt.merge_target(alias).is_none());
    wt.grant.allow_merge = true;
    assert!(wt.merge_target("feature/topic").is_none());
    assert_eq!(wt.merge_target(alias), Some(tip.as_str()));
    node.record_snapshot(&wt, ("integrate", Some(alias)), None, None, |snapshot| {
        std::fs::write(snapshot.join("feature.txt"), "feature\n")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(
        git(&path, &["log", "-1", "--format=%P"]),
        format!("{} {tip}", wt.start)
    );
    grant.branches.get_mut(alias).unwrap().head = grant.base.clone();
    assert!(
        node.start(&remote, &grant, Uuid::from_u128(98), &at(state.path(), 98))
            .unwrap_err()
            .to_string()
            .contains("approved commit")
    );
}

/// `POST /v1/agent/workspace/fetch`: main moved after the attempt started; a
/// fetch makes the recorded merge's second parent the fetched main, and another
/// task branch of the project is fetched and merged by its alias. Only `main`
/// and `aq/<task>` of the grant's own repository are fetched.
#[cfg(feature = "environment-try")]
#[test]
fn a_fetch_of_main_or_a_task_branch_becomes_the_merge_parent() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let (node, remote) = (node(state.path()), remote(&central));
    let grant = returned_task(&central, "fetcher", false, false);
    let path = at(state.path(), 92);
    let wt = node
        .start(&remote, &grant, Uuid::from_u128(92), &path)
        .unwrap();
    let started = wt.main.clone().unwrap();
    let published = std::cell::RefCell::new(vec![]);
    let fetch = |reference: &str| {
        node.fetch_ref(&remote, &path, reference, |alias, commit| {
            published
                .borrow_mut()
                .push((alias.to_owned(), commit.to_owned()));
            Ok(())
        })
    };
    // Without a merge grant there is no history to fetch into.
    assert!(fetch("main").unwrap_err().is::<FetchRefused>());
    let mut wt = wt;
    wt.grant.allow_merge = true;
    std::fs::write(
        path.with_extension("grant.json"),
        serde_json::to_vec(&wt).unwrap(),
    )
    .unwrap();
    let other_project = format!("{}/main", Uuid::from_u128(7));
    for reference in [
        "refs/heads/main",
        "aq/../main",
        "aq-try/x",
        "other",
        "",
        other_project.as_str(),
        "aq/missing",
    ] {
        let refused = fetch(reference).unwrap_err();
        assert!(refused.is::<FetchRefused>(), "{reference}: {refused:#}");
    }
    assert!(published.borrow().is_empty());

    let moved = central.commit("refs/heads/main", &started, "c.txt", "later main\n");
    assert_eq!(fetch("main").unwrap(), moved);
    let wt = NodeGit::open(&path).unwrap();
    assert_eq!(wt.merge_target("main"), Some(moved.as_str()));
    let merged = node
        .record_snapshot(&wt, ("Merge main", Some("main")), None, None, |tree| {
            std::fs::write(tree.join("a.txt"), "main\n")?;
            Ok(std::fs::write(tree.join("c.txt"), "later main\n")?)
        })
        .unwrap();
    assert_eq!(
        git(&path, &["log", "-1", "--format=%P", &merged]),
        format!("{} {moved}", wt.start)
    );

    let sibling = central.commit("refs/heads/aq/sibling", &moved, "d.txt", "sibling\n");
    assert_eq!(fetch("aq/sibling").unwrap(), sibling);
    let wt = NodeGit::open(&path).unwrap();
    assert_eq!(
        wt.merge_target("requested/aq/sibling"),
        Some(sibling.as_str())
    );
    assert_eq!(
        published.into_inner(),
        [
            ("main".to_owned(), moved),
            ("requested/aq/sibling".to_owned(), sibling)
        ]
    );
    node.end(&wt).unwrap();
}

/// Regression: `NodeGit::start` must strip group/other write bits (`0o022`) from the freshly
/// created worktree directory so permissive process umasks (e.g. `0002`) never cause
/// `result source directory owner/mode` failures during source retention.
#[test]
fn start_strips_group_and_other_write_bits_on_worktree_directory() {
    use std::os::unix::fs::PermissionsExt as _;
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = config(state.path()).node(remote(&central));
    let (attempt, path) = (Uuid::from_u128(0x0022), at(state.path(), 0x0022));
    let runtime = tokio::runtime::Runtime::new().unwrap();
    runtime.block_on(async {
        let wt = node
            .start(attempt, path.clone(), central.grant("umask-check", None))
            .await
            .unwrap();
        let mode = std::fs::symlink_metadata(&wt.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(
            mode & 0o022,
            0,
            "worktree directory must not be group/world writable (mode {mode:04o})"
        );
        let parent_mode = std::fs::symlink_metadata(wt.path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o7777;
        assert_eq!(
            parent_mode & 0o077,
            0,
            "worktree parent must be private (mode {parent_mode:04o})"
        );
        node.end(wt.path).await.unwrap();
    });
}

/// aq-server dd06277d: a stopped attempt's worktree owes its task ref a push while it holds
/// commits beyond its start (or a claimed, uncommitted tree) that no settled push left there.
/// A refused push changes nothing and is retried; a landed one is recorded, so nothing more
/// is owed, and a claimed tree is committed as the result push commits it.
#[test]
fn an_owed_push_is_found_retried_and_settled_on_the_task_ref() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let (attempt, path) = (Uuid::from_u128(61), at(state.path(), 61));
    let task_ref = "refs/heads/aq/c61";
    let wt = node
        .start(&remote, &central.grant("c61", None), attempt, &path)
        .unwrap();
    assert!(!node.owes_push(&path, attempt, true).unwrap(), "fresh");
    assert!(node.owes_push(&path, Uuid::from_u128(62), false).is_err());

    // A recorded commit whose background push never landed.
    std::fs::write(path.join("t.txt"), "test\n").unwrap();
    git(&path, &["add", "-A"]);
    git(&path, &["commit", "-q", "-m", "Add failing test"]);
    let recorded = git(&path, &["rev-parse", "HEAD"]);
    assert!(node.owes_push(&path, attempt, false).unwrap());

    let grant = record(&path);
    let displaced = grant.with_extension("saved");
    std::fs::rename(&grant, &displaced).unwrap();
    assert!(node.owes_push(&path, attempt, false).is_err());
    std::fs::rename(&displaced, &grant).unwrap();

    central.refuse_push.store(true, Ordering::SeqCst);
    let refused = node.push_owed(&remote, &path, attempt, false, None);
    assert!(refused.is_err());
    assert_eq!(central.head(task_ref), None);
    assert!(node.owes_push(&path, attempt, false).unwrap(), "still owed");

    central.refuse_push.store(false, Ordering::SeqCst);
    let pushed = node
        .push_owed(&remote, &path, attempt, false, None)
        .unwrap();
    assert_eq!(
        pushed,
        Pushed::Pushed {
            task_ref: task_ref.into(),
            commit: recorded.clone()
        }
    );
    assert_eq!(central.head(task_ref).as_ref(), Some(&recorded));
    assert!(!node.owes_push(&path, attempt, true).unwrap(), "settled");

    // The copied-back tree of a claimed result is owed only once claimed, and is committed
    // on the pushed commit.
    std::fs::write(path.join("a.txt"), "fixed\n").unwrap();
    assert!(!node.owes_push(&path, attempt, false).unwrap());
    assert!(node.owes_push(&path, attempt, true).unwrap());
    let Pushed::Pushed { commit, .. } =
        node.push_owed(&remote, &path, attempt, true, None).unwrap()
    else {
        panic!("the owed push conflicted")
    };
    assert_eq!(central.head(task_ref).as_ref(), Some(&commit));
    assert_eq!(git(&path, &["rev-parse", &format!("{commit}^")]), recorded);
    assert_eq!(
        git(&path, &["log", "-1", "--format=%s"]),
        format!("AQ attempt {attempt}")
    );
    assert!(!node.owes_push(&path, attempt, true).unwrap());

    // An ended worktree owes nothing; its record goes with it.
    node.end(&wt).unwrap();
    assert!(!path.with_extension(OWED_PUSHED).exists());
    assert!(!node.owes_push(&path, attempt, true).unwrap());
}

/// aq-worker e6f06260 (attempt 58f6c710): an owed push the server refused for good (403, the
/// attempt superseded) is kept under `refs/aq-kept/<attempt>` in the node repository instead
/// of pushed; the worktree owes nothing more, and the kept commit outlives the worktree.
#[test]
fn a_finally_refused_owed_push_is_kept_under_a_local_ref() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = node(&state.path().join("repositories"));
    let remote = remote(&central);
    let (attempt, path) = (Uuid::from_u128(63), at(state.path(), 63));
    let wt = node
        .start(&remote, &central.grant("c63", None), attempt, &path)
        .unwrap();
    std::fs::write(path.join("t.txt"), "test\n").unwrap();
    git(&path, &["add", "-A"]);
    git(&path, &["commit", "-q", "-m", "Recorded"]);
    let recorded = git(&path, &["rev-parse", "HEAD"]);
    // The claimed copy-back is uncommitted: the keep commits it as the push would.
    std::fs::write(path.join("a.txt"), "claimed\n").unwrap();
    assert!(node.owes_push(&path, attempt, true).unwrap());
    central.refuse.store(true, Ordering::SeqCst);
    let refused = node
        .push_owed(&remote, &path, attempt, true, None)
        .unwrap_err();
    assert!(refused.is::<PublicationRefused>(), "{refused:#}");
    assert!(node.owes_push(&path, attempt, true).unwrap(), "still owed");

    let kept = node.keep_owed(&path, attempt, true, None).unwrap();
    assert_eq!(kept.reference, format!("refs/aq-kept/{attempt}"));
    assert_eq!(kept.reference, kept_ref(attempt));
    let head = git(&path, &["rev-parse", "HEAD"]);
    assert_eq!(kept.commit, head);
    assert_eq!(git(&path, &["rev-parse", &format!("{head}^")]), recorded);
    assert_eq!(git(&wt.repository, &["rev-parse", &kept.reference]), head);
    assert!(
        !node.owes_push(&path, attempt, true).unwrap(),
        "kept, not owed"
    );
    assert_eq!(central.head("refs/heads/aq/c63"), None, "nothing pushed");
    // Repeating it is harmless; a kept ref is never moved to another commit.
    assert_eq!(node.keep_owed(&path, attempt, true, None).unwrap(), kept);
    std::fs::write(path.join("b.txt"), "later\n").unwrap();
    assert!(node.keep_owed(&path, attempt, true, None).is_err());
    assert_eq!(git(&wt.repository, &["rev-parse", &kept.reference]), head);

    // The kept commit outlives the worktree and its records.
    node.end(&wt).unwrap();
    assert!(!path.with_extension(OWED_KEPT).exists());
    assert_eq!(git(&wt.repository, &["rev-parse", &kept.reference]), head);
}

/// An unsuccessful update-ref can mean that its effect landed before the reply
/// was lost. Re-read HEAD for both outcomes and retry the identical snapshot.
#[cfg(feature = "environment-try")]
#[test]
fn unconfirmed_record_rereads_ref_and_retry_is_idempotent() {
    for mode in ["before", "after", "unreadable"] {
        let central = Central::start();
        let state = tempfile::tempdir().unwrap();
        let (mut node, remote) = (node(state.path()), remote(&central));
        let grant = central.grant("uncertain", None);
        let path = at(state.path(), 200);
        let wt = node
            .start(&remote, &grant, Uuid::from_u128(200), &path)
            .unwrap();
        let wrapper = state.path().join("git-wrapper");
        let marker = state.path().join("confirm-failed");
        let real = git_executable();
        // A child writes the script: a writable descriptor held by this multithreaded test
        // process can leak into another test's fork and make exec fail with ETXTBSY.
        let body = format!(
            r#"#!/bin/sh
case " $* " in
  *" update-ref --no-deref HEAD "*)
    if [ '{mode}' != before ]; then '{real}' "$@" || exit; fi
    if [ '{mode}' = unreadable ]; then touch '{marker}'; fi
    exit 1;;
  *" rev-parse --verify HEAD "*)
    if [ -f '{marker}' ]; then exit 1; fi;;
esac
exec '{real}' "$@"
"#,
            marker = marker.display()
        );
        let written = std::process::Command::new("/bin/sh")
            .args([
                "-c",
                "printf '%s' \"$1\" > \"$2\" && chmod 700 \"$2\"",
                "sh",
            ])
            .arg(&body)
            .arg(&wrapper)
            .status()
            .unwrap();
        assert!(written.success());
        node.git = wrapper;
        let fill =
            |tree: &Path| -> Result<()> { Ok(std::fs::write(tree.join("new.txt"), "snapshot\n")?) };
        let error = node.record(&wt, "record", None, fill).unwrap_err();
        let failure = error.downcast_ref::<RecordFailure>().unwrap();
        assert_eq!(failure.cause, "record_ref_update_failed");
        let landed = git(&path, &["rev-parse", "HEAD"]);
        match mode {
            "before" => {
                assert_eq!(failure.landed, Some(false));
                assert_eq!(failure.head.as_deref(), Some(wt.start.as_str()));
                assert_eq!(landed, wt.start);
            }
            "after" => {
                assert_eq!(failure.landed, Some(true));
                assert_eq!(failure.head, failure.commit);
                assert_eq!(failure.head.as_deref(), Some(landed.as_str()));
            }
            _ => {
                assert_eq!(failure.landed, None);
                assert_eq!(failure.head, None);
                std::fs::remove_file(&marker).unwrap();
            }
        }
        if mode != "before" {
            let again = node.record(&wt, "retry", None, fill).unwrap();
            assert_eq!(again, landed);
            assert_eq!(
                git(
                    &path,
                    &["rev-list", "--count", &format!("{}..HEAD", wt.start)]
                ),
                "1"
            );
            node.push_head(&remote, &path).unwrap();
            assert_eq!(central.head(&grant.task_ref), Some(landed));
        }
        node.end(&wt).unwrap();
    }
}
