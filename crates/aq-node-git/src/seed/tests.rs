//! Seeding against the local double of the server's git routes (`test_support`).
use super::*;
use crate::test_support::*;
use crate::{Config, Grant, Pushed, Remote, Synced};
use std::process::Command;
use std::sync::{
    Mutex,
    atomic::{AtomicBool, Ordering},
};

const REPOSITORY: Uuid = Uuid::from_u128(7);

/// The double's `POST /v1/git/seeds`: records each report, answers `reply`.
#[derive(Clone, Default)]
struct Server {
    reports: Arc<Mutex<Vec<Report>>>,
    reply: Arc<Mutex<Option<Seeds>>>,
}

impl Server {
    fn start(&self) -> Central {
        let (reports, reply) = (self.reports.clone(), self.reply.clone());
        let route = move |axum::Json(report): axum::Json<Report>| async move {
            reports.lock().unwrap().push(report);
            axum::Json(reply.lock().unwrap().clone().unwrap())
        };
        Central::start_with(
            axum::Router::new().route(crate::transport::SEEDS_ROUTE, axum::routing::post(route)),
        )
    }
    fn names(&self, ids: &[Uuid], retention_secs: Option<u64>) {
        *self.reply.lock().unwrap() = Some(Seeds {
            schema_version: 1,
            repositories: ids
                .iter()
                .map(|&repository_id| Target { repository_id })
                .collect(),
            retention_secs,
        });
    }
    fn last(&self) -> Report {
        self.reports.lock().unwrap().last().unwrap().clone()
    }
}

fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
}

fn async_node(root: &Path, central: &Central) -> crate::Node {
    let config: Config = config(root);
    config.node(remote(central))
}

fn idle(value: bool) -> (Arc<AtomicBool>, Idle) {
    let flag = Arc::new(AtomicBool::new(value));
    let read = flag.clone();
    (flag, Arc::new(move || read.load(Ordering::SeqCst)))
}

/// `name` is only in central's history (replaced by `now` on main), with a branch.
fn history(central: &Central) -> (String, String) {
    let main = central.head("refs/heads/main").unwrap();
    let old = central.commit("refs/heads/main", &main, "old.txt", "only in history\n");
    let new = central.commit("refs/heads/main", &old, "old.txt", "current\n");
    central.commit("refs/heads/aq/side", &new, "side.txt", "side\n");
    (old, new)
}

/// The object is in the node's repository itself (no fetch on demand).
fn present(repo: &Path, object: &str) -> bool {
    Command::new(git_executable())
        .arg("-C")
        .arg(repo)
        .args(["cat-file", "-e", object])
        .env("GIT_NO_LAZY_FETCH", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .stderr(std::process::Stdio::null())
        .status()
        .unwrap()
        .success()
}

#[test]
fn a_node_that_becomes_eligible_seeds_the_repository_before_it_admits_a_task() {
    let server = Server::default();
    let central = server.start();
    let (old, _) = history(&central);
    let state = tempfile::tempdir().unwrap();
    let node = async_node(state.path(), &central);
    let rt = runtime();
    let (_, idle) = idle(true);

    // Not routable yet: nothing is seeded, nothing admissible.
    server.names(&[], None);
    let round = rt.block_on(node.seed_round(idle.clone())).unwrap().unwrap();
    assert_eq!(round, Round::default());
    assert!(!node.admissible(REPOSITORY));
    assert!(server.last().repositories.is_empty());

    // The project became routable to the node.
    server.names(&[REPOSITORY], None);
    let round = rt.block_on(node.seed_round(idle)).unwrap().unwrap();
    assert_eq!(round.seeded, [REPOSITORY], "{round:?}");
    assert!(node.admissible(REPOSITORY));
    let reported = server.last().repositories;
    assert_eq!(reported.len(), 1);
    assert_eq!(reported[0].repository_id, REPOSITORY);
    assert_eq!(reported[0].state, State::Ready);
    assert!(reported[0].partial && reported[0].bytes > 0);

    // Blob-less: every branch and commit, no blob of the history.
    let repo = node.git.repository(REPOSITORY);
    assert_eq!(
        git(
            &repo,
            &["config", "--local", "--get", "remote.central.promisor"]
        ),
        "true"
    );
    assert_eq!(
        git(
            &repo,
            &[
                "config",
                "--local",
                "--get",
                "remote.central.partialclonefilter"
            ]
        ),
        "blob:none"
    );
    assert!(present(&repo, "refs/remotes/central/aq/side"));
    assert!(present(&repo, &format!("{old}^{{tree}}")));
    assert!(!present(&repo, &format!("{old}:old.txt")));
    // Every fetch named the seed and no attempt.
    let seen = central.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .all(|l| l.ends_with(&format!("Bearer node-secret seed={REPOSITORY}"))),
        "{seen:?}"
    );
    assert!(seen.iter().any(|l| l.starts_with("POST git-upload-pack")));

    // Held: the next round only refreshes main once it is due.
    let fetches = central.requests("POST git-upload-pack");
    let round = rt
        .block_on(node.seed_round(Arc::new(|| true)))
        .unwrap()
        .unwrap();
    assert_eq!(round, Round::default());
    assert_eq!(central.requests("POST git-upload-pack"), fetches);
}

/// Current Git records partial clones with per-remote settings, without the
/// legacy extension. Both reporting and subsequent attempt fetches must use it.
#[test]
fn a_partial_clone_without_the_legacy_extension_stays_partial() {
    let central = Central::start();
    let (old, new) = history(&central);
    let state = tempfile::tempdir().unwrap();
    let git = node(&state.path().join("repositories"));
    let repo = git.repository(REPOSITORY);
    git.seed(&remote(&central), REPOSITORY, &|| false).unwrap();
    crate::test_support::git(&repo, &["config", "remote.central.promisor", "true"]);
    crate::test_support::git(
        &repo,
        &["config", "remote.central.partialclonefilter", "blob:none"],
    );
    crate::test_support::git(&repo, &["config", "--unset", "extensions.partialclone"]);
    assert!(git.partial(&repo).unwrap());
    assert!(git.report().unwrap().repositories[0].partial);
    let unused = central.commit("refs/heads/unused", &new, "unused.txt", "not checked out\n");
    let task = central.commit("refs/heads/aq/modern", &new, "task.txt", "task\n");
    let grant = central.grant("modern", Some(task));
    let path = at(state.path(), 62);
    let worktree = git
        .start(&remote(&central), &grant, Uuid::from_u128(62), &path)
        .unwrap();
    assert!(!present(&repo, &format!("{old}:old.txt")));
    assert!(!present(&repo, &format!("{unused}:unused.txt")));
    assert!(git.report().unwrap().repositories[0].partial);
    git.end(&worktree).unwrap();
}

/// Adoption never removes objects, local refs or worktrees to reclaim space.
#[test]
fn an_existing_full_repository_is_preserved_and_reported_as_full() {
    let server = Server::default();
    let central = server.start();
    let (old, _) = history(&central);
    let state = tempfile::tempdir().unwrap();
    let node = async_node(state.path(), &central);
    let repo = node.git.repository(REPOSITORY);
    let path = at(state.path(), 61);
    let grant = central.grant("full", None);
    let worktree = node
        .git
        .start(&node.remote, &grant, Uuid::from_u128(61), &path)
        .unwrap();
    git(&repo, &["update-ref", "refs/heads/local-only", &old]);
    std::fs::write(path.join("uncommitted.txt"), "keep me\n").unwrap();
    assert!(present(&repo, &format!("{old}:old.txt")));

    server.names(&[REPOSITORY], None);
    node.git.seed(&node.remote, REPOSITORY, &|| false).unwrap();
    runtime()
        .block_on(node.seed_round(Arc::new(|| true)))
        .unwrap();
    assert!(!node.git.partial(&repo).unwrap());
    assert!(!server.last().repositories[0].partial);
    assert!(!node.git.seed_record(REPOSITORY).unwrap().partial);
    assert!(present(&repo, &format!("{old}:old.txt")));
    assert_eq!(git(&repo, &["rev-parse", "refs/heads/local-only"]), old);
    assert_eq!(
        std::fs::read_to_string(path.join("uncommitted.txt")).unwrap(),
        "keep me\n"
    );
    node.git.end(&worktree).unwrap();
}

#[test]
fn a_server_without_seeding_seeds_nothing() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let node = async_node(state.path(), &central);
    let round = runtime()
        .block_on(node.seed_round(Arc::new(|| true)))
        .unwrap();
    assert_eq!(round, None);
    assert!(!node.git.repository(REPOSITORY).exists());
}

#[test]
fn seeding_waits_for_idle_slots_and_resumes_after_an_interruption() {
    let server = Server::default();
    let central = server.start();
    history(&central);
    server.names(&[REPOSITORY], None);
    let state = tempfile::tempdir().unwrap();
    // One commit of history per step: the seed takes several.
    let mut config: Config = config(state.path());
    config.seed_step_commits = Some(1);
    let node = config.node(remote(&central));
    let rt = runtime();

    // A busy slot: the seed waits.
    let (slots_idle, idle) = idle(false);
    let round = rt.block_on(node.seed_round(idle.clone())).unwrap().unwrap();
    assert_eq!(round.pending, [REPOSITORY]);
    assert!(!node.git.repository(REPOSITORY).exists());
    assert_eq!(central.requests("git-upload-pack"), 0);
    assert_eq!(node.next_round(Some(&round)), Duration::from_secs(10));

    // A slot gets busy as the second step starts: the seed stops, shallow.
    let git = &node.git;
    let repo = git.repository(REPOSITORY);
    let second = || {
        crate::seeding(git.repositories())
            .first()
            .is_some_and(|s| s.steps >= 2)
    };
    let seeded = git.seed(&node.remote, REPOSITORY, &second).unwrap();
    assert_eq!(seeded, Seeded::Interrupted);
    assert!(repo.join("shallow").exists());
    assert_eq!(central.fetches.lock().unwrap()[0], "depth");
    let line = crate::seeding(git.repositories())[0].line();
    assert!(
        line.ends_with("paused: a slot of the node needs it"),
        "{line}"
    );
    assert_eq!(git.seed_record(REPOSITORY).unwrap().state, State::Seeding);
    assert!(!node.admissible(REPOSITORY));
    rt.block_on(node.seed_round(Arc::new(|| false))).unwrap();
    assert_eq!(server.last().repositories[0].state, State::Seeding);

    // Idle again: the next round goes on from that step in the same repository.
    slots_idle.store(true, Ordering::SeqCst);
    let before = central.fetches.lock().unwrap().len();
    let round = rt.block_on(node.seed_round(idle)).unwrap().unwrap();
    assert_eq!(round.seeded, [REPOSITORY]);
    let resumed = central.fetches.lock().unwrap()[before..].to_vec();
    assert!(
        !resumed.is_empty() && resumed.iter().all(|f| f == "deepen" || f == "unshallow"),
        "the seed started over: {resumed:?}"
    );
    assert!(!repo.join("shallow").exists());
    assert!(present(&repo, "refs/remotes/central/main"));
    assert!(present(&repo, "refs/remotes/central/aq/side"));
    assert!(node.admissible(REPOSITORY));
    assert!(crate::seeding(git.repositories()).is_empty());
    assert_eq!(server.last().repositories[0].state, State::Ready);
}

#[test]
fn a_seed_cut_off_while_a_slot_gets_busy_releases_the_repository_at_once() {
    let central = Central::start();
    let state = tempfile::tempdir().unwrap();
    let git = node(&state.path().join("repositories"));
    let busy = || true;
    // Interrupted before anything ran: no lock is kept and nothing is created.
    assert_eq!(
        git.seed(&remote(&central), REPOSITORY, &busy).unwrap(),
        Seeded::Interrupted
    );
    assert!(!git.repository(REPOSITORY).exists());
    // A fetch under way is killed as soon as the interrupt holds.
    let calls = std::cell::Cell::new(0);
    let later = || {
        calls.set(calls.get() + 1);
        calls.get() > 2
    };
    assert_eq!(
        git.seed(&remote(&central), REPOSITORY, &later).unwrap(),
        Seeded::Interrupted
    );
    assert_eq!(git.seed_record(REPOSITORY).unwrap().state, State::Seeding);
    assert!(
        git.seed(&remote(&central), REPOSITORY, &|| false).unwrap() == Seeded::Ready
            && git.admissible(REPOSITORY)
    );
}

#[test]
fn a_seed_yields_the_repository_to_anyone_who_waits_for_it() {
    let central = Central::start();
    history(&central);
    let state = tempfile::tempdir().unwrap();
    let root = state.path().join("repositories");
    let git = node(&root);
    let lock = git.lock_path(REPOSITORY);
    let (calls, waiter) = (std::cell::Cell::new(0), std::cell::RefCell::new(None));
    // Slots stay idle; on the third look (the seed holds the lock), an attempt waits for it.
    let idle_slots = || {
        calls.set(calls.get() + 1);
        if calls.get() == 3 {
            let root = root.clone();
            *waiter.borrow_mut() = Some(std::thread::spawn(move || {
                let attempt = node(&root);
                let _held = attempt.lock(REPOSITORY).unwrap();
            }));
            while !awaited(&lock) {
                std::thread::sleep(Duration::from_millis(1));
            }
        }
        false
    };
    let seeded = git
        .seed(&remote(&central), REPOSITORY, &idle_slots)
        .unwrap();
    assert_eq!(seeded, Seeded::Interrupted);
    waiter.take().unwrap().join().unwrap();
    assert!(!awaited(&lock));
    assert_eq!(
        git.seed(&remote(&central), REPOSITORY, &|| false).unwrap(),
        Seeded::Ready
    );
}

/// The worktree of a returned task, from a seeded repository: the attempt's fetch is
/// incremental, the checkout fetches only the blobs it needs, and log, diff, the
/// merge of main and the push work against central aq-git.
#[test]
fn a_seeded_node_checks_out_a_task_worktree_without_a_full_fetch() {
    let central = Central::start();
    let (old, new) = history(&central);
    let state = tempfile::tempdir().unwrap();
    let (git, remote): (_, Remote) = (node(&state.path().join("repositories")), remote(&central));
    assert_eq!(
        git.seed(&remote, REPOSITORY, &|| false).unwrap(),
        Seeded::Ready
    );
    let repo = git.repository(REPOSITORY);
    let pack_bytes = size(&repo.join("objects"));

    // After the seed: a task branch, and main moved on.
    let task = central.commit("refs/heads/aq/t1", &new, "task.txt", "task\n");
    let main = central.commit("refs/heads/main", &new, "main.txt", "main\n");
    let mut grant: Grant = central.grant("t1", Some(task.clone()));
    grant.update_from_main = true;
    let attempt = Uuid::from_u128(40);
    let path = at(state.path(), 40);
    central.seen.lock().unwrap().clear();
    let worktree = git.start(&remote, &grant, attempt, &path).unwrap();

    assert_eq!(worktree.synced, Synced::Fetched);
    assert!(worktree.conflicts.is_empty());
    for (file, text) in [
        ("old.txt", "current\n"),
        ("task.txt", "task\n"),
        ("main.txt", "main\n"),
    ] {
        assert_eq!(std::fs::read_to_string(path.join(file)).unwrap(), text);
    }
    assert_eq!(git.ok(&path, &["rev-parse", "HEAD^2"], None).unwrap(), main);
    // Still blob-less: the blob only history holds was never fetched.
    assert!(!present(&repo, &format!("{old}:old.txt")));
    assert!(size(&repo.join("objects")) < pack_bytes * 4);
    let seen = central.seen.lock().unwrap().clone();
    assert!(
        seen.iter()
            .all(|l| l.ends_with(&format!("Bearer node-secret {attempt}"))),
        "{seen:?}"
    );

    // History reads fetch the blobs they need, under the attempt.
    let via = git
        .via(&repo, &remote, Scope::Attempt(attempt), &grant.endpoint)
        .unwrap();
    assert_eq!(via.promisor, Some(grant.endpoint.as_str()));
    let ours = git
        .ok(&path, &["log", "-p", "--format=%H %s", &new], Some(via))
        .unwrap();
    let theirs =
        crate::test_support::git(&central.remote(), &["log", "-p", "--format=%H %s", &new]);
    assert_eq!(ours, theirs);
    assert!(ours.contains("+only in history"));
    let diff = git.ok(&path, &["diff", &old, &task], Some(via)).unwrap();
    assert_eq!(
        diff,
        crate::test_support::git(&central.remote(), &["diff", &old, &task])
    );
    assert!(diff.contains("-only in history") && diff.contains("+task"));

    // The result goes back as from a full repository.
    std::fs::write(path.join("result.txt"), "done\n").unwrap();
    let Pushed::Pushed { commit, .. } = git.finish(&remote, &worktree, "done").unwrap() else {
        panic!("the push conflicted")
    };
    assert_eq!(central.head("refs/heads/aq/t1"), Some(commit.clone()));
    let pushed = crate::test_support::git(
        &central.remote(),
        &["show", &format!("{commit}:result.txt")],
    );
    assert_eq!(pushed, "done");
    git.end(&worktree).unwrap();
}

#[test]
fn a_repository_the_server_no_longer_names_is_removed_after_retention_unless_in_use() {
    let server = Server::default();
    let central = server.start();
    server.names(&[REPOSITORY], None);
    let state = tempfile::tempdir().unwrap();
    let node = async_node(state.path(), &central);
    let rt = runtime();
    rt.block_on(node.seed_round(Arc::new(|| true))).unwrap();
    let repo = node.git.repository(REPOSITORY);
    assert!(repo.exists());

    // Not named any more and in use by a worktree: kept.
    let path = at(state.path(), 50);
    let grant = central.grant("r1", None);
    let worktree = node
        .git
        .start(&node.remote, &grant, Uuid::from_u128(50), &path)
        .unwrap();
    server.names(&[], Some(0));
    let round = rt
        .block_on(node.seed_round(Arc::new(|| true)))
        .unwrap()
        .unwrap();
    assert!(round.removed.is_empty() && repo.exists());
    // A long retention keeps it as well.
    node.git.end(&worktree).unwrap();
    server.names(&[], Some(3600));
    let round = rt
        .block_on(node.seed_round(Arc::new(|| true)))
        .unwrap()
        .unwrap();
    assert!(round.removed.is_empty() && repo.exists());
    // Past retention and unused: removed and no longer reported.
    server.names(&[], Some(0));
    let round = rt
        .block_on(node.seed_round(Arc::new(|| true)))
        .unwrap()
        .unwrap();
    assert_eq!(round.removed, [REPOSITORY]);
    assert!(!repo.exists() && node.git.seed_record(REPOSITORY).is_none());
    assert!(server.last().repositories.is_empty());
}

#[test]
fn a_config_without_seed_settings_reads_with_the_defaults() {
    let json = serde_json::json!({
        "repositories": "/r", "git": "/usr/bin/git", "author_name": "n",
        "author_email": "e@x.invalid", "command_timeout_ms": 1, "push_attempts": 1,
        "retry_delay_ms": 1
    });
    let config: Config = serde_json::from_value(json).unwrap();
    assert_eq!(config.seed, SeedConfig::default());
}

#[test]
fn a_fetch_stalls_only_after_the_window_without_anything_arriving() {
    let s = Duration::from_secs;
    let mut stall = Stall::new(s(60), s(0), 0);
    // Steady arrivals keep it going far past any single window.
    for t in 1..100 {
        assert_eq!(stall.observe(s(t * 59), t), Ok(true));
    }
    assert_eq!(stall.observe(s(99 * 59 + 59), 99), Ok(false));
    assert_eq!(stall.observe(s(99 * 59 + 60), 99), Err(s(60)));
    // Any change counts, a smaller number too (a pack renamed into place).
    assert_eq!(stall.observe(s(99 * 59 + 61), 3), Ok(true));
}

#[test]
fn progress_lines_are_the_last_written() {
    let text = "remote: Counting\rremote: Counting objects: 100%\nReceiving objects:  10% (1/10)\rReceiving objects:  20% (2/10), 1.00 MiB | 1 MiB/s\r";
    assert_eq!(
        line(text),
        "Receiving objects:  20% (2/10), 1.00 MiB | 1 MiB/s"
    );
    assert_eq!(settled("a\rb\nfatal: x\n"), "b\nfatal: x");
    let seed = Seeding {
        repository: Uuid::from_u128(7),
        stored_bytes: 12_345_678,
        steps: 2,
        progress: "Receiving objects:  20%".into(),
    };
    assert_eq!(
        seed.line(),
        format!(
            "seeding repository {}: 12 MB so far (total unknown), step 2: Receiving objects:  20%",
            Uuid::from_u128(7)
        )
    );
}
