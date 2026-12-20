//! Self-repair P47: every node runs its qualification jobs (aq-server
//! `node_project_qualifications`). The server opens a job when the node has no
//! result for a project's `sandbox_check` at its current boot, worker build
//! and commands; the node takes no work of that project and harness until the
//! commands pass.
//!
//! The runner lists the node's open jobs, checks out each job's commit in a
//! worktree of the node's repository (aq-node-git, as environment jobs do),
//! runs the commands in a sandbox set up as the attempt's would be (the
//! caller's `sandbox`) and posts pass or fail with the output's tail. A job
//! that could not be checked out or run here is not answered; it stays open
//! and is tried again at the next round. Jobs use no attempt slot.
use crate::Server;
use crate::client::{Client, Refused};
use anyhow::Result;
use aq_session_protocol::ArtifactRef;
use serde::Deserialize;
use serde_json::json;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::time::Duration;
use tokio::sync::watch;
use uuid::Uuid;

/// One open job of `GET /v1/worker/environments/qualify`.
#[derive(Clone, Debug, Deserialize)]
pub struct Job {
    pub job_id: Uuid,
    pub project_id: Uuid,
    pub harness: String,
    /// The project's repository and main head; absent: an empty workspace.
    pub repository_id: Option<Uuid>,
    pub commit: Option<String>,
    pub commands: Vec<String>,
    pub setup: Setup,
}
/// How the attempt's sandbox is set up; the job's is set up the same way.
#[derive(Clone, Debug, Deserialize)]
pub struct Setup {
    pub environment: ArtifactRef,
    pub resources: Resources,
    pub postgres: bool,
}
#[derive(Clone, Copy, Debug, Deserialize)]
pub struct Resources {
    pub cpu_millis: u64,
    pub memory_bytes: u64,
    pub process_limit: u32,
}

/// Lists and runs the node's open jobs every `interval` until `stop`.
/// `sandbox` runs a job's commands with the checked-out tree and answers
/// whether they passed and the output's tail; an error leaves the job open.
pub async fn run<F, Fut>(
    server: &Server,
    git: Option<aq_node_git::Node>,
    work_dir: PathBuf,
    interval: Duration,
    mut stop: watch::Receiver<bool>,
    sandbox: F,
) -> Result<()>
where
    F: Fn(Job, PathBuf) -> Fut,
    Fut: Future<Output = Result<(bool, String)>>,
{
    let client = Client::new(server)?;
    // Whatever a stopped runner left: the job directories and their worktree records.
    if work_dir.exists() {
        std::fs::remove_dir_all(&work_dir)?;
    }
    std::fs::create_dir_all(&work_dir)?;
    if let Some(git) = &git
        && let Err(e) = git.prune().await
    {
        tracing::warn!("worktree records of leftover qualification jobs not pruned: {e:#}");
    }
    while !*stop.borrow() {
        match client.qualifications().await {
            Ok(jobs) => {
                for raw in jobs {
                    if *stop.borrow() {
                        break;
                    }
                    let job: Job = match serde_json::from_value(raw) {
                        Ok(job) => job,
                        Err(e) => {
                            tracing::error!("unreadable qualification job: {e}");
                            continue;
                        }
                    };
                    one(&client, git.as_ref(), &work_dir, job, &sandbox).await;
                }
            }
            Err(e) => tracing::warn!("qualification jobs not listed: {e}"),
        }
        tokio::select! {
            _ = tokio::time::sleep(interval) => {}
            _ = stop.changed() => {}
        }
    }
    Ok(())
}

async fn one<F, Fut>(
    client: &Client,
    git: Option<&aq_node_git::Node>,
    work: &Path,
    job: Job,
    sandbox: &F,
) where
    F: Fn(Job, PathBuf) -> Fut,
    Fut: Future<Output = Result<(bool, String)>>,
{
    let id = job.job_id;
    let dir = work.join(id.to_string());
    let tree = dir.join("repo");
    let checkout = match (git, job.repository_id, job.commit.clone()) {
        (Some(git), Some(repository), Some(commit)) => {
            match git.checkout(id, repository, commit, tree.clone()).await {
                Ok(_) => Some((git, repository)),
                Err(e) => {
                    tracing::warn!(job_id = %id, "qualification checkout failed; the job stays open: {e:#}");
                    let _ = std::fs::remove_dir_all(&dir);
                    return;
                }
            }
        }
        _ => {
            if let Err(e) = std::fs::create_dir_all(&tree) {
                tracing::warn!(job_id = %id, "qualification workspace not created: {e}");
                return;
            }
            None
        }
    };
    let ran = sandbox(job, tree.clone()).await;
    if let Some((git, repository)) = checkout
        && let Err(e) = git.discard(repository, tree).await
    {
        tracing::warn!(job_id = %id, "qualification worktree cleanup failed: {e:#}");
    }
    let _ = std::fs::remove_dir_all(&dir);
    let (passed, output) = match ran {
        Ok(ran) => ran,
        Err(e) => {
            return tracing::warn!(job_id = %id, "qualification could not run here; the job stays open: {e:#}");
        }
    };
    let body = json!({"job_id": id, "passed": passed, "output": output});
    match client.qualified(&body).await {
        Ok(()) => tracing::info!(job_id = %id, passed, "qualification reported"),
        Err(Refused::Conflict) => tracing::info!(job_id = %id, "qualification job was replaced"),
        Err(e) => tracing::warn!(job_id = %id, "qualification not reported; it runs again: {e}"),
    }
}

/// The job's sandbox may not run here: its answer is a failure the server
/// records, so the project's supervisor sees why.
pub fn refused(reason: impl std::fmt::Display) -> (bool, String) {
    (false, format!("aq-worker: {reason}\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, routing::get, routing::post};
    use serde_json::Value;
    use std::sync::{Arc, Mutex};

    /// A run against a double of the two routes: one open job without a
    /// repository, which the sandbox fails; the round answers it and stops.
    #[tokio::test]
    async fn an_open_job_runs_in_an_empty_workspace_and_its_answer_is_posted() {
        let posted = Arc::new(Mutex::new(Vec::<Value>::new()));
        let job = json!({"job_id": Uuid::from_u128(7), "project_id": Uuid::from_u128(8),
            "harness": "claude", "repository_id": null, "commit": null,
            "commands": ["pg_isready"], "output_bytes": 4096,
            "setup": {"environment": {"id": "aq-base", "version": "1", "digest": "d".repeat(64)},
                "resources": {"cpu_millis": 2000, "memory_bytes": 1u64 << 30, "process_limit": 512},
                "postgres": true}});
        let list = move || async move { Json(json!({"jobs": [job]})) };
        let seen = Arc::clone(&posted);
        let complete = move |Json(body): Json<Value>| async move {
            seen.lock().unwrap().push(body.clone());
            Json(json!({"job_id": body["job_id"], "recorded": true}))
        };
        let app = Router::new()
            .route("/v1/worker/environments/qualify", get(list))
            .route("/v1/worker/environments/qualify/complete", post(complete));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let server = Server {
            url,
            credential: "node-secret".into(),
            cf_access: None,
            max_reply_bytes: crate::default_reply_bytes(),
        };
        let dir = tempfile::tempdir().unwrap();
        let (stopping, stop) = watch::channel(false);
        let ran = Arc::new(Mutex::new(Vec::new()));
        let record = Arc::clone(&ran);
        let sandbox = |job: Job, tree: PathBuf| {
            assert!(tree.is_dir(), "an empty workspace");
            assert!(job.setup.postgres && job.setup.resources.process_limit == 512);
            record.lock().unwrap().push(job.commands.clone());
            stopping.send_replace(true);
            async { Ok((false, "no response\n".to_owned())) }
        };
        let work = dir.path().join("qualifications");
        run(
            &server,
            None,
            work.clone(),
            Duration::from_secs(3600),
            stop,
            sandbox,
        )
        .await
        .unwrap();
        assert_eq!(*ran.lock().unwrap(), [vec!["pg_isready".to_owned()]]);
        let posted = posted.lock().unwrap().clone();
        assert_eq!(
            posted,
            [json!({"job_id": Uuid::from_u128(7), "passed": false, "output": "no response\n"})]
        );
        assert_eq!(
            std::fs::read_dir(work).unwrap().count(),
            0,
            "the job directory is removed"
        );
    }
}
