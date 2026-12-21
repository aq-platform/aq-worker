//! A local double of the server's git grant route and `/v1/git` proxy:
//! `git http-backend` over one bare repository, recording each request's
//! authentication. For this crate's tests and its callers' (`test-support`).
use crate::*;
use axum::{
    Router, body::Bytes, extract::Path as UrlPath, http::HeaderMap, response::IntoResponse as _,
    routing::any,
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
};

/// A clock the test moves ([`NodeGit::with_clock`]).
#[derive(Default)]
pub struct ManualClock(AtomicU64);

impl ManualClock {
    pub fn advance(&self, by: Duration) {
        self.0.fetch_add(by.as_millis() as u64, Ordering::SeqCst);
    }
}

impl Clock for ManualClock {
    fn now(&self) -> Duration {
        Duration::from_millis(self.0.load(Ordering::SeqCst))
    }
}

/// Holds the double's pack replies: each `chunk` bytes of one is sent only
/// after a [`Hold::release`]. Replies without a pack pass.
pub struct Hold {
    /// Only replies to upload-pack requests whose body contains this.
    pub request: Option<&'static str>,
    pub chunk: usize,
    permits: tokio::sync::Semaphore,
    /// Pack replies held so far.
    pub held: AtomicUsize,
    /// Chunks sent, and how many the held replies have.
    pub sent: AtomicUsize,
    pub chunks: AtomicUsize,
}

impl Hold {
    pub fn new(request: Option<&'static str>, chunk: usize) -> Arc<Self> {
        Arc::new(Self {
            request,
            chunk,
            permits: tokio::sync::Semaphore::new(0),
            held: AtomicUsize::new(0),
            sent: AtomicUsize::new(0),
            chunks: AtomicUsize::new(0),
        })
    }
    /// Lets `n` more chunks go.
    pub fn release(&self, n: usize) {
        self.permits.add_permits(n);
    }
}

/// Where the supported images keep Git, in preference order: the pinned sandbox OS
/// (`packaging/sandbox/Dockerfile.os`), the native runtime image
/// (`packaging/native-runtime/Dockerfile`), then a system Git.
pub const GIT_CANDIDATES: [&str; 3] = [
    "/opt/git/bin/git",
    "/opt/aq-git-runtime/bin/git",
    "/usr/bin/git",
];

/// The first candidate for which `usable` holds; `None` if there is none.
pub fn select_git<'a>(candidates: &[&'a str], usable: impl Fn(&Path) -> bool) -> Option<&'a str> {
    candidates.iter().copied().find(|c| usable(Path::new(c)))
}

fn is_executable_file(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt as _;
    std::fs::metadata(path).is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
}

/// The Git the tests run; a missing Git fails the test, it is never skipped.
pub fn git_executable() -> &'static str {
    static SELECTED: std::sync::OnceLock<&'static str> = std::sync::OnceLock::new();
    SELECTED.get_or_init(|| {
        select_git(&GIT_CANDIDATES, is_executable_file)
            .unwrap_or_else(|| panic!("no Git found at any of {GIT_CANDIDATES:?}"))
    })
}

pub fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(git_executable())
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args(args)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().into()
}

pub struct Central {
    pub dir: tempfile::TempDir,
    pub url: String,
    /// `METHOD path?query authorization attempt` per request.
    pub seen: Arc<Mutex<Vec<String>>>,
    /// What `GET /v1/git/grants/<attempt>` answers.
    pub grants: Arc<Mutex<std::collections::HashMap<Uuid, Grant>>>,
    /// The next receive-pack is applied, then its reply is cut off.
    pub drop_push: Arc<AtomicBool>,
    /// Every smart-HTTP request is refused with 403 (a lost grant or claim).
    pub refuse: Arc<AtomicBool>,
    /// Receive-pack POSTs alone are refused with 403.
    pub refuse_push: Arc<AtomicBool>,
    /// Holds pack replies while set.
    pub hold: Arc<Mutex<Option<Arc<Hold>>>>,
    /// Per upload-pack request: `depth` (a shallow fetch from nothing),
    /// `deepen` (a step from a shallow boundary), `unshallow` or `full`.
    pub fetches: Arc<Mutex<Vec<String>>>,
    _runtime: tokio::runtime::Runtime,
}

impl Central {
    pub fn start() -> Self {
        Self::start_with(Router::new())
    }
    /// Also serves `extra` (a caller's double of other server routes) on the same origin.
    pub fn start_with(extra: Router) -> Self {
        Self::start_routed(extra, false)
    }

    /// One bare repository per sibling ID. Unknown siblings have no repository to serve.
    pub fn start_with_separate_siblings(extra: Router) -> Self {
        Self::start_routed(extra, true)
    }

    fn start_routed(extra: Router, separate_siblings: bool) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let remote = dir.path().join("remote.git");
        git(
            dir.path(),
            &["init", "--quiet", "--bare", "-b", "main", "remote.git"],
        );
        git(&remote, &["config", "http.receivepack", "true"]);
        // Central aq-git serves blob-less fetches and the blobs they later ask for.
        git(&remote, &["config", "uploadpack.allowFilter", "true"]);
        git(
            &remote,
            &["config", "uploadpack.allowAnySHA1InWant", "true"],
        );
        let seed = dir.path().join("seed");
        git(
            dir.path(),
            &["clone", "--quiet", remote.to_str().unwrap(), "seed"],
        );
        std::fs::write(seed.join("a.txt"), "one\n").unwrap();
        git(&seed, &["add", "a.txt"]);
        git(&seed, &["commit", "--quiet", "-m", "main"]);
        git(
            &seed,
            &["push", "--quiet", "origin", "HEAD:refs/heads/main"],
        );
        let (seen, drop_push) = (Arc::default(), Arc::new(AtomicBool::new(false)));
        let refuse = Arc::new(AtomicBool::new(false));
        let refuse_push = Arc::new(AtomicBool::new(false));
        let grants: Arc<Mutex<std::collections::HashMap<Uuid, Grant>>> = Arc::default();
        let served = Arc::clone(&grants);
        let grant = move |UrlPath(attempt): UrlPath<Uuid>, h: HeaderMap| async move {
            let bearer = h
                .get("authorization")
                .is_some_and(|v| v == "Bearer node-secret");
            match (bearer, served.lock().unwrap().get(&attempt)) {
                (false, _) => axum::http::StatusCode::FORBIDDEN.into_response(),
                (true, Some(grant)) => axum::Json(grant.clone()).into_response(),
                (true, None) => axum::http::StatusCode::NOT_FOUND.into_response(),
            }
        };
        let (hold, fetches) = (Arc::default(), Arc::default());
        let router = smart_http(
            dir.path().to_owned(),
            separate_siblings,
            Arc::clone(&seen),
            Arc::clone(&drop_push),
            Arc::clone(&refuse),
            Arc::clone(&refuse_push),
            (Arc::clone(&hold), Arc::clone(&fetches)),
        )
        .route("/v1/git/grants/{attempt}", axum::routing::get(grant))
        .merge(extra);
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(4)
            .enable_all()
            .build()
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        listener.set_nonblocking(true).unwrap();
        runtime.spawn(async move {
            let listener = tokio::net::TcpListener::from_std(listener).unwrap();
            axum::serve(listener, router).await.unwrap();
        });
        Self {
            dir,
            url,
            seen,
            grants,
            drop_push,
            refuse,
            refuse_push,
            hold,
            fetches,
            _runtime: runtime,
        }
    }
    pub fn remote(&self) -> PathBuf {
        self.dir.path().join("remote.git")
    }
    pub fn head(&self, r: &str) -> Option<String> {
        let out = Command::new(git_executable())
            .arg("-C")
            .arg(self.remote())
            .args(["rev-parse", "--verify", "--quiet", r])
            .output()
            .unwrap();
        out.status
            .success()
            .then(|| String::from_utf8(out.stdout).unwrap().trim().into())
    }
    pub fn grant(&self, task: &str, lease: Option<String>) -> Grant {
        Grant {
            endpoint: format!("/v1/git/{}", Uuid::from_u128(7)),
            repository_id: Uuid::from_u128(7),
            base: self.head("refs/heads/main").unwrap(),
            task_ref: format!("refs/heads/aq/{task}"),
            lease,
            update_from_main: false,
            allow_merge: false,
            optional_history: false,
            branches: Default::default(),
        }
    }
    /// Writes `file` on top of `parent` and moves `r` there.
    pub fn commit(&self, r: &str, parent: &str, file: &str, text: &str) -> String {
        let seed = self.dir.path().join("seed");
        git(
            &seed,
            &[
                "fetch",
                "--quiet",
                "origin",
                "+refs/heads/*:refs/remotes/origin/*",
            ],
        );
        git(&seed, &["checkout", "--quiet", "--detach", parent]);
        std::fs::write(seed.join(file), text).unwrap();
        git(&seed, &["add", file]);
        git(&seed, &["commit", "--quiet", "-m", file]);
        git(
            &seed,
            &["push", "--quiet", "--force", "origin", &format!("HEAD:{r}")],
        );
        git(&seed, &["rev-parse", "HEAD"])
    }
    pub fn requests(&self, needle: &str) -> usize {
        let seen = self.seen.lock().unwrap();
        seen.iter().filter(|l| l.contains(needle)).count()
    }

    /// Install a `pre-receive` hook on central's bare repositories matching the
    /// production Git service rule: reject every new source commit (including
    /// transient changes later reverted) that changes a mode `160000` gitlink
    /// or `.gitmodules`.
    pub fn reject_gitlink_and_modules_changes(&self) {
        use std::os::unix::fs::PermissionsExt as _;
        let git_bin = git_executable().replace('\'', "'\"'\"'");
        let script = format!(
            "#!/bin/sh\n\
             set -eu\n\
             git_bin='{git_bin}'\n\
             while read -r _old new _ref; do\n\
               case \"$new\" in\n\
                 0000000000000000000000000000000000000000) continue ;;\n\
               esac\n\
               for commit in $(\"$git_bin\" rev-list \"$new\" --not --all); do\n\
                 if \"$git_bin\" diff-tree --no-commit-id -r -m --root \"$commit\" | grep -Eq '(^:(160000|[0-7]+ 160000) |\t\"?(\\.gitmodules|.*/\\.gitmodules)\"?$)'; then\n\
                   echo \"rejected: new source commit $commit changes a gitlink or .gitmodules\" >&2\n\
                   exit 1\n\
                 fi\n\
               done\n\
             done\n"
        );
        for entry in std::fs::read_dir(self.dir.path()).unwrap() {
            let repo = entry.unwrap().path();
            if repo.is_dir() && repo.extension().is_some_and(|e| e == "git") {
                let hooks = repo.join("hooks");
                std::fs::create_dir_all(&hooks).unwrap();
                let hook = hooks.join("pre-receive");
                std::fs::write(&hook, &script).unwrap();
                std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
    }
}

type Holds = (Arc<Mutex<Option<Arc<Hold>>>>, Arc<Mutex<Vec<String>>>);

fn smart_http(
    root: PathBuf,
    separate_siblings: bool,
    seen: Arc<Mutex<Vec<String>>>,
    drop_push: Arc<AtomicBool>,
    refuse: Arc<AtomicBool>,
    refuse_push: Arc<AtomicBool>,
    (hold, fetches): Holds,
) -> Router {
    let handler = move |method: axum::http::Method,
                        UrlPath(fields): UrlPath<std::collections::HashMap<String, String>>,
                        uri: axum::http::Uri,
                        h: HeaderMap,
                        body: Bytes| async move {
        let rest = fields["rest"].as_str();
        let request_path = if separate_siblings && fields.contains_key("project") {
            uri.path()
        } else {
            rest
        };
        // The header aq-server spec 0017 names; a literal so the double needs no feature.
        let job = header_text(&h, "aq-environment-job");
        let seed = header_text(&h, transport::SEED_HEADER);
        seen.lock().unwrap().push(format!(
            "{method} {request_path}{} {} {}{}{}",
            uri.query().map(|q| format!("?{q}")).unwrap_or_default(),
            header_text(&h, "authorization"),
            header_text(&h, transport::ATTEMPT_HEADER),
            if job.is_empty() {
                job
            } else {
                format!(" job={job}")
            },
            if seed.is_empty() {
                seed
            } else {
                format!("seed={seed}")
            }
        ));
        let repository = if separate_siblings && fields.contains_key("project") {
            let Ok(id) = Uuid::parse_str(&fields["repository"]) else {
                return axum::http::StatusCode::NOT_FOUND.into_response();
            };
            let name = format!("{id}.git");
            if !root.join(&name).is_dir() || rest == "git-receive-pack" {
                return axum::http::StatusCode::FORBIDDEN.into_response();
            }
            name
        } else {
            "remote.git".to_owned()
        };
        if refuse.load(Ordering::SeqCst)
            || (rest == "git-receive-pack" && refuse_push.load(Ordering::SeqCst))
        {
            return axum::http::StatusCode::FORBIDDEN.into_response();
        }
        let request = match rest {
            "git-upload-pack" => String::from_utf8_lossy(&body).into_owned(),
            _ => String::new(),
        };
        if !request.is_empty() && request.contains("done") {
            fetches.lock().unwrap().push(
                if request.contains("deepen-relative") {
                    "deepen"
                } else if request.contains("deepen 2147483647") {
                    "unshallow"
                } else if request.contains("deepen ") {
                    "depth"
                } else {
                    "full"
                }
                .into(),
            );
        }
        let output = git_http_backend(&root.join(repository), &method, rest, &uri, &h, body);
        let (response, body) = cgi_response(&output);
        let held = hold.lock().unwrap().clone().filter(|hold| {
            !request.is_empty()
                && hold.request.is_none_or(|r| request.contains(r))
                && body.windows(4).any(|w| w == b"PACK")
        });
        if let Some(hold) = held {
            let pieces: Vec<Bytes> = body
                .chunks(hold.chunk)
                .map(Bytes::copy_from_slice)
                .collect();
            hold.chunks.fetch_add(pieces.len(), Ordering::SeqCst);
            hold.held.fetch_add(1, Ordering::SeqCst);
            let stream = futures_util::stream::unfold(
                (hold, pieces.into_iter()),
                |(hold, mut pieces)| async move {
                    let piece = pieces.next()?;
                    hold.permits.acquire().await.ok()?.forget();
                    hold.sent.fetch_add(1, Ordering::SeqCst);
                    Some((Ok::<_, std::io::Error>(piece), (hold, pieces)))
                },
            );
            return response
                .body(axum::body::Body::from_stream(stream))
                .unwrap();
        }
        if rest == "git-receive-pack" && drop_push.swap(false, Ordering::SeqCst) {
            // Applied, but the connection ends before the client reads its status.
            let cut: std::io::Result<Bytes> = Err(std::io::ErrorKind::ConnectionReset.into());
            let stream = futures_util::stream::iter([cut]);
            return response
                .body(axum::body::Body::from_stream(stream))
                .unwrap();
        }
        response.body(axum::body::Body::from(body)).unwrap()
    };
    Router::new()
        .route("/v1/git/{repository}/{*rest}", any(handler.clone()))
        .route(
            "/v1/git/workspaces/{project}/{repository}/{*rest}",
            any(handler),
        )
}

fn header_text(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|value| value.to_str().ok())
        .unwrap_or_default()
        .to_owned()
}

fn git_http_backend(
    repository: &Path,
    method: &axum::http::Method,
    rest: &str,
    uri: &axum::http::Uri,
    headers: &HeaderMap,
    body: Bytes,
) -> Vec<u8> {
    let mut child = Command::new(git_executable())
        .arg("http-backend")
        .env("GIT_PROJECT_ROOT", repository.parent().unwrap())
        .env("GIT_HTTP_EXPORT_ALL", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env(
            "PATH_INFO",
            format!(
                "/{}/{rest}",
                repository.file_name().unwrap().to_str().unwrap()
            ),
        )
        .env("REQUEST_METHOD", method.as_str())
        .env("QUERY_STRING", uri.query().unwrap_or_default())
        .env("CONTENT_TYPE", header_text(headers, "content-type"))
        .env("CONTENT_LENGTH", body.len().to_string())
        .env(
            "HTTP_CONTENT_ENCODING",
            header_text(headers, "content-encoding"),
        )
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    // Feed stdin while wait_with_output drains stdout: either pipe can fill.
    let writer = std::thread::spawn(move || {
        let _ = std::io::Write::write_all(&mut stdin, &body);
    });
    let out = child.wait_with_output().unwrap();
    writer.join().unwrap();
    out.stdout
}

fn cgi_response(output: &[u8]) -> (axum::http::response::Builder, Vec<u8>) {
    let cut = output.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let mut response = axum::http::Response::builder();
    for line in std::str::from_utf8(&output[..cut]).unwrap().lines() {
        let (name, value) = line.split_once(": ").unwrap();
        response = if name == "Status" {
            response.status(value[..3].parse::<u16>().unwrap())
        } else {
            response.header(name, value)
        };
    }
    let body = output[cut + 4..].to_vec();
    (response, body)
}

/// Disposable parent/child histories in one central double (M4). Child A is
/// the only valid original checkout: child main has advanced to B with other
/// bytes. Parent `main` records `deps/shared` as a mode 160000 gitlink to A and
/// declares it in a committed `.gitmodules`; `refs/heads/parent-b` pins B.
pub struct SubmoduleFixture {
    pub child_a: String,
    pub child_b: String,
    pub parent_a: String,
    pub parent_b: String,
    pub modules_blob: String,
}

pub const CHILD_A_BYTES: &[u8] = b"child revision A\n";
pub const CHILD_B_BYTES: &[u8] = b"child revision B, advanced main\n";
pub const CHILD_TASK_TIP_BYTES: &[u8] = b"unverified child task tip T\n";
pub const CHILD_C_BYTES: &[u8] = b"child delivered squash C\n";
pub const CHILD_D_BYTES: &[u8] = b"child conflicting newer pin D\n";
pub const SECOND_PIN_BYTES: &[u8] = b"second child pin unchanged\n";

/// Disposable histories for M6 child-first pin updates:
/// - `child_a` is the original pinned commit A;
/// - `child_b` is child main advanced to B before preparing P;
/// - `child_task_tip` is an unverified child task tip T (never delivered);
/// - `child_c` is the protected delivered squash C on child main (parent B, distinct from T);
/// - `child_d` is a conflicting newer pin D;
/// - `second_pin` is a second registered child at `deps/other` that must stay byte-identical;
/// - `parent_a` (`refs/heads/main`) pins `deps/shared -> A` and `deps/other -> second_pin`;
/// - `parent_d` (`refs/heads/parent-d`) pins `deps/shared -> D` and `deps/other -> second_pin`.
pub struct PinUpdateFixture {
    pub child_a: String,
    pub child_b: String,
    pub child_task_tip: String,
    pub child_c: String,
    pub child_d: String,
    pub second_pin: String,
    pub parent_a: String,
    pub parent_d: String,
    pub modules_blob: String,
}

impl Central {
    pub fn submodule_pin_update_fixture(&self) -> PinUpdateFixture {
        let seed = self.dir.path().join("seed");
        let quiet = |args: &[&str]| git(&seed, args);
        quiet(&[
            "fetch",
            "--quiet",
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        // First child: A -> B (main), A -> T (unverified task tip), B -> C (delivered squash), B -> D (conflicting pin).
        quiet(&["checkout", "--quiet", "--orphan", "fixture-m6-child"]);
        quiet(&["rm", "-rfq", "--ignore-unmatch", "."]);
        let commit_child = |bytes: &[u8], message: &str| {
            std::fs::write(seed.join("shared.txt"), bytes).unwrap();
            quiet(&["add", "shared.txt"]);
            quiet(&["commit", "--quiet", "-m", message]);
            quiet(&["rev-parse", "HEAD"])
        };
        let child_a = commit_child(CHILD_A_BYTES, "child A");
        let child_b = commit_child(CHILD_B_BYTES, "child B");
        // Unverified task tip T branched from A (must never be accepted as delivered).
        quiet(&["checkout", "--quiet", "-B", "fixture-m6-task-tip", &child_a]);
        let child_task_tip = commit_child(CHILD_TASK_TIP_BYTES, "child task tip T");
        quiet(&[
            "push",
            "--quiet",
            "--force",
            "origin",
            "HEAD:refs/heads/aq/child-task",
        ]);
        // Delivered squash C on top of B (distinct commit from T and B).
        quiet(&["checkout", "--quiet", "-B", "fixture-m6-child", &child_b]);
        let child_c = commit_child(CHILD_C_BYTES, "child delivered squash C");
        quiet(&[
            "push",
            "--quiet",
            "--force",
            "origin",
            "HEAD:refs/heads/child-main",
        ]);
        // Conflicting newer pin D on top of B.
        quiet(&["checkout", "--quiet", "-B", "fixture-m6-conflict", &child_b]);
        let child_d = commit_child(CHILD_D_BYTES, "child conflicting newer pin D");
        quiet(&[
            "push",
            "--quiet",
            "--force",
            "origin",
            "HEAD:refs/heads/child-conflict",
        ]);

        // Second independent child at deps/other (must remain byte-identical).
        quiet(&["checkout", "--quiet", "--orphan", "fixture-m6-second"]);
        quiet(&["rm", "-rfq", "--ignore-unmatch", "."]);
        std::fs::write(seed.join("other.txt"), SECOND_PIN_BYTES).unwrap();
        quiet(&["add", "other.txt"]);
        quiet(&["commit", "--quiet", "-m", "second child pin"]);
        let second_pin = quiet(&["rev-parse", "HEAD"]);
        quiet(&[
            "push",
            "--quiet",
            "--force",
            "origin",
            "HEAD:refs/heads/second-main",
        ]);

        let modules_text = concat!(
            "[submodule \"shared\"]\n",
            "\tpath = deps/shared\n",
            "\turl = https://example.invalid/never-followed-shared.git\n",
            "[submodule \"other\"]\n",
            "\tpath = deps/other\n",
            "\turl = https://example.invalid/never-followed-other.git\n",
        );
        let parent = |from: &str, shared_oid: &str, branch: &str| {
            quiet(&["checkout", "--quiet", "--force", "--detach", from]);
            std::fs::write(seed.join(".gitmodules"), modules_text).unwrap();
            quiet(&["add", ".gitmodules"]);
            let info_shared = format!("160000,{shared_oid},deps/shared");
            let info_other = format!("160000,{second_pin},deps/other");
            quiet(&["update-index", "--add", "--cacheinfo", &info_shared]);
            quiet(&["update-index", "--add", "--cacheinfo", &info_other]);
            quiet(&["commit", "--quiet", "-m", "parent pins two children"]);
            quiet(&[
                "push",
                "--quiet",
                "--force",
                "origin",
                &format!("HEAD:{branch}"),
            ]);
            quiet(&["rev-parse", "HEAD"])
        };
        let parent_a = parent("origin/main", &child_a, "refs/heads/main");
        let parent_d = parent(&parent_a, &child_d, "refs/heads/parent-d");
        let modules_blob = quiet(&["rev-parse", &format!("{parent_a}:.gitmodules")]);
        PinUpdateFixture {
            child_a,
            child_b,
            child_task_tip,
            child_c,
            child_d,
            second_pin,
            parent_a,
            parent_d,
            modules_blob,
        }
    }

    /// True if any smart-HTTP request pushed (`git-receive-pack`) to `/v1/git/workspaces/`.
    pub fn child_pushes(&self) -> Vec<String> {
        self.seen
            .lock()
            .unwrap()
            .iter()
            .filter(|req| req.contains("/v1/git/workspaces/") && req.contains("receive-pack"))
            .cloned()
            .collect()
    }
}

impl PinUpdateFixture {
    /// Read-only child grant for `deps/shared`, distinguishing old pin `A` (`gitlink_oid`)
    /// from the delivered commit `C` (`checkout_head` / `git.base`).
    pub fn updated_child(
        &self,
        (project, repository, binding_generation): (Uuid, Uuid, u64),
        (parent_repository, parent_commit): (Uuid, &str),
        (old_oid, delivered_oid): (&str, &str),
    ) -> crate::workspaces::Project {
        crate::workspaces::Project {
            project_id: project,
            project_revision: 1,
            binding_generation,
            access: crate::workspaces::Access::Read,
            checkout_head: delivered_oid.into(),
            lfs_v1: None,
            submodule_v1: Some(crate::workspaces::SubmoduleSource {
                parent_repository_id: parent_repository,
                parent_commit: parent_commit.into(),
                modules_blob_oid: self.modules_blob.clone(),
                path: "deps/shared".into(),
                gitlink_oid: old_oid.into(),
            }),
            git: Grant {
                endpoint: crate::workspaces::project_endpoint(project, repository),
                repository_id: repository,
                base: delivered_oid.into(),
                task_ref: "refs/heads/aq/child-read".into(),
                lease: None,
                update_from_main: false,
                allow_merge: false,
                optional_history: false,
                branches: Default::default(),
            },
        }
    }

    /// Ordinary unchanged read-only second child at `deps/other`.
    pub fn second_child(
        &self,
        project: Uuid,
        repository: Uuid,
        parent_repository: Uuid,
        parent_commit: &str,
    ) -> crate::workspaces::Project {
        crate::workspaces::Project {
            project_id: project,
            project_revision: 1,
            binding_generation: 1,
            access: crate::workspaces::Access::Read,
            checkout_head: self.second_pin.clone(),
            lfs_v1: None,
            submodule_v1: Some(crate::workspaces::SubmoduleSource {
                parent_repository_id: parent_repository,
                parent_commit: parent_commit.into(),
                modules_blob_oid: self.modules_blob.clone(),
                path: "deps/other".into(),
                gitlink_oid: self.second_pin.clone(),
            }),
            git: Grant {
                endpoint: crate::workspaces::project_endpoint(project, repository),
                repository_id: repository,
                base: self.second_pin.clone(),
                task_ref: "refs/heads/aq/second-read".into(),
                lease: None,
                update_from_main: false,
                allow_merge: false,
                optional_history: false,
                branches: Default::default(),
            },
        }
    }

    /// Server-authorized pin update operation envelope for `deps/shared` (`old_oid -> delivered_oid`).
    pub fn envelope(
        &self,
        (operation_id, attempt_id): (Uuid, Uuid),
        (parent_repository_id, parent_binding_generation): (Uuid, u64),
        (child_repository_id, child_binding_generation): (Uuid, u64),
        delivery_receipt_id: Uuid,
    ) -> crate::workspaces::PinUpdateEnvelope {
        crate::workspaces::PinUpdateEnvelope {
            schema_version: 1,
            operation: crate::workspaces::SUBMODULE_PIN_UPDATE_OPERATION.into(),
            operation_id,
            attempt_id,
            parent_binding_generation,
            payload: crate::workspaces::SubmodulePinUpdatePayload {
                parent_repository_id,
                parent_commit: self.parent_a.clone(),
                modules_blob_oid: self.modules_blob.clone(),
                path: "deps/shared".into(),
                old_oid: self.child_a.clone(),
                child_repository_id,
                child_binding_generation,
                delivered_oid: self.child_c.clone(),
                delivery_receipt_id,
            },
        }
    }
}

impl Central {
    pub fn submodule_fixture(&self) -> SubmoduleFixture {
        let seed = self.dir.path().join("seed");
        let quiet = |args: &[&str]| git(&seed, args);
        quiet(&[
            "fetch",
            "--quiet",
            "origin",
            "+refs/heads/*:refs/remotes/origin/*",
        ]);
        quiet(&["checkout", "--quiet", "--orphan", "fixture-child"]);
        quiet(&["rm", "-rfq", "--ignore-unmatch", "."]);
        let commit = |bytes: &[u8], message: &str| {
            std::fs::write(seed.join("shared.txt"), bytes).unwrap();
            quiet(&["add", "shared.txt"]);
            quiet(&["commit", "--quiet", "-m", message]);
            quiet(&["rev-parse", "HEAD"])
        };
        let child_a = commit(CHILD_A_BYTES, "child A");
        let child_b = commit(CHILD_B_BYTES, "child B");
        quiet(&[
            "push",
            "--quiet",
            "--force",
            "origin",
            "HEAD:refs/heads/child-main",
        ]);
        let parent = |gitlink: &str, branch: &str| {
            quiet(&["checkout", "--quiet", "--force", "--detach", "origin/main"]);
            std::fs::write(
                seed.join(".gitmodules"),
                "[submodule \"shared\"]\n\tpath = deps/shared\n\turl = https://example.invalid/never-followed.git\n",
            )
            .unwrap();
            quiet(&["add", ".gitmodules"]);
            let info = format!("160000,{gitlink},deps/shared");
            quiet(&["update-index", "--add", "--cacheinfo", &info]);
            quiet(&["commit", "--quiet", "-m", "parent pins child"]);
            quiet(&[
                "push",
                "--quiet",
                "--force",
                "origin",
                &format!("HEAD:{branch}"),
            ]);
            quiet(&["rev-parse", "HEAD"])
        };
        let parent_b = parent(&child_b, "refs/heads/parent-b");
        let parent_a = parent(&child_a, "refs/heads/main");
        let modules_blob = quiet(&["rev-parse", "HEAD:.gitmodules"]);
        SubmoduleFixture {
            child_a,
            child_b,
            parent_a,
            parent_b,
            modules_blob,
        }
    }
}

impl SubmoduleFixture {
    /// The read-only child of a parent on `parent_repository` at `parent_commit`.
    pub fn child(
        &self,
        project: Uuid,
        repository: Uuid,
        parent_repository: Uuid,
        parent_commit: &str,
        gitlink: &str,
    ) -> crate::workspaces::Project {
        crate::workspaces::Project {
            project_id: project,
            project_revision: 1,
            binding_generation: 1,
            access: crate::workspaces::Access::Read,
            checkout_head: gitlink.into(),
            lfs_v1: None,
            submodule_v1: Some(crate::workspaces::SubmoduleSource {
                parent_repository_id: parent_repository,
                parent_commit: parent_commit.into(),
                modules_blob_oid: self.modules_blob.clone(),
                path: "deps/shared".into(),
                gitlink_oid: gitlink.into(),
            }),
            git: Grant {
                endpoint: crate::workspaces::project_endpoint(project, repository),
                repository_id: repository,
                base: gitlink.into(),
                task_ref: "refs/heads/aq/child-read".into(),
                lease: None,
                update_from_main: false,
                allow_merge: false,
                optional_history: false,
                branches: Default::default(),
            },
        }
    }
}

pub fn config(root: &Path) -> Config {
    Config {
        repositories: root.join("repositories"),
        git: git_executable().into(),
        author_name: "AQ node".into(),
        author_email: "node@aq.invalid".into(),
        command_timeout_ms: 60_000,
        fetch_stall_timeout_ms: None,
        seed_step_commits: None,
        push_attempts: 3,
        retry_delay_ms: 20,
        seed: crate::seed::SeedConfig::default(),
    }
}

pub fn node(root: &Path) -> NodeGit {
    node_with(config(root))
}

pub fn node_with(c: Config) -> NodeGit {
    let limits = c.limits();
    NodeGit::new(
        c.git,
        c.repositories,
        (c.author_name, c.author_email),
        limits,
    )
}

pub fn remote(central: &Central) -> Remote {
    Remote::new(&central.url, "node-secret", None)
}

/// Where the worker puts an attempt's worktree (under its slot's state).
pub fn at(root: &Path, attempt: u128) -> PathBuf {
    root.join("slot/worktrees")
        .join(Uuid::from_u128(attempt).to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cgi_response_preserves_status_headers_and_binary_body() {
        let body = b"\0\xffgit\r\n\r\npack";
        for (status_header, status) in [("Status: 409 Conflict\r\n", 409), ("", 200)] {
            let output = [
                status_header.as_bytes(),
                b"Content-Type: application/x-git-receive-pack-result\r\n\r\n",
                body,
            ]
            .concat();
            let (response, decoded) = cgi_response(&output);
            let response = response.body(decoded).unwrap();
            assert_eq!(response.status(), status);
            assert_eq!(
                response.headers()["content-type"],
                "application/x-git-receive-pack-result"
            );
            assert_eq!(response.body(), body);
        }
    }
}
