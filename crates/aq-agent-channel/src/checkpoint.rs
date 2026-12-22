//! `aq environment try` (aq-server spec 0017 §6.2). The agent has no git, so
//! for `POST /v1/agent/environments/try` the node pushes the agent's live
//! workspace and the channel sets the body's `commit` to the pushed commit.
//! A `commit` the agent sent is never forwarded.
//!
//! The same snapshot records a commit on the attempt's own history for
//! `POST` [`COMMIT_PATH`] (a failing test before its fix): the channel answers
//! it itself, and nothing reaches aq-server.
use crate::forward::{Credentials, Failure, Forwarded};
use std::{future::Future, pin::Pin, sync::Arc};

/// The one route whose body the channel rewrites.
pub const TRY_PATH: &str = "/v1/agent/environments/try";
/// The route the channel answers itself: `{"message": "..."}` records the live
/// workspace as a commit and answers `{"commit": "<oid>"}`.
pub const COMMIT_PATH: &str = "/v1/agent/workspace/commits";
/// The route the channel answers itself: `{"ref": "main"}` or `{"ref":
/// "aq/<task-id>"}` has the node fetch that branch of the attempt's project
/// into `/aq/git-source` and answers `{"ref", "commit"}`.
pub const FETCH_PATH: &str = "/v1/agent/workspace/fetch";
/// The most bytes of a recorded commit's message.
pub const MAX_COMMIT_MESSAGE: usize = 4096;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum CheckpointError {
    /// The workspace holds a credential shape; nothing was pushed.
    Refused,
    /// The snapshot, commit or push failed, or outran the request timeout.
    PushFailed,
    /// A known failing stage, without exposing host paths or credentials.
    Failed(&'static str),
    /// A recording failed at a known stage, with ref confirmation if an update
    /// may have taken effect. An absent `landed` means confirmation failed.
    RecordFailed {
        cause: &'static str,
        commit: Option<String>,
        head: Option<String>,
        landed: Option<bool>,
    },
    /// Another try of this attempt still holds its [`CheckpointGuard`].
    Busy,
    /// The trusted node refused to merge this snapshot before recording any commit.
    MergeRefused(String),
    /// The node refused the fetch (not `main` or `aq/<task>`, no such branch,
    /// or no Git history to fetch into); nothing was recorded.
    FetchRefused(String),
}

/// A workspace checkpoint record, with an optional approved branch alias.
#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CommitRecord {
    pub message: String,
    pub merge: Option<String>,
}

#[derive(serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct FetchRequest {
    #[serde(rename = "ref")]
    reference: String,
}

/// Fetches the named branch for the attempt and answers its commit; it keeps
/// the guard until all of its work has ended, like a [`Checkpoint`].
pub type Fetch = Arc<dyn Fn(CheckpointGuard, String) -> CheckpointFuture + Send + Sync>;

pub type CheckpointFuture = Pin<Box<dyn Future<Output = Result<String, CheckpointError>> + Send>>;
/// Pushes the attempt's live workspace and answers the pushed commit; with a
/// message, records it on the attempt's history instead and answers that
/// commit. It keeps the guard until all of its work has ended, a blocking part
/// that outlives a timed-out request included.
pub type Checkpoint =
    Arc<dyn Fn(CheckpointGuard, Option<CommitRecord>) -> CheckpointFuture + Send + Sync>;

/// One checkpoint per attempt at a time: a try while another holds this is
/// refused before any work, so an attempt holds at most one snapshot.
pub struct CheckpointGuard(#[allow(dead_code)] pub(crate) tokio::sync::OwnedMutexGuard<()>);

/// A full object id, as a snapshot must answer.
fn object_id(commit: &str) -> bool {
    let hex = |b: u8| b.is_ascii_digit() || (b'a'..=b'f').contains(&b);
    commit.len() == 40 && commit.bytes().all(hex)
}

/// The body to forward: the agent's JSON object, re-serialized, with `commit`
/// set to the node's checkpoint (or dropped when the attempt has none, which
/// aq-server answers `workspace_not_pushed`).
pub(crate) async fn attest(body: &[u8], credentials: &dyn Credentials) -> Result<Vec<u8>, Failure> {
    let Ok(serde_json::Value::Object(mut object)) = serde_json::from_slice(body) else {
        return Err(Failure::Framing);
    };
    object.remove("commit");
    if let Some(pushed) = credentials.checkpoint(None) {
        let commit = pushed.await.map_err(Failure::Checkpoint)?;
        if !object_id(&commit) {
            return Err(Failure::Checkpoint(CheckpointError::PushFailed));
        }
        object.insert("commit".into(), commit.into());
    }
    serde_json::to_vec(&object).map_err(|_| Failure::Framing)
}

/// The channel's own answer to `POST` [`COMMIT_PATH`]. The message is one
/// bounded text without NUL or a credential shape; without a checkpoint the
/// attempt records nothing.
pub(crate) async fn record(
    body: &[u8],
    credentials: &dyn Credentials,
) -> Result<Forwarded, Failure> {
    let Ok(record) = serde_json::from_slice::<CommitRecord>(body) else {
        return Err(Failure::Framing);
    };
    let message = &record.message;
    let bytes = message.as_bytes();
    let secret = crate::holds_agent_credential(bytes) || crate::holds_claude_token_shape(bytes);
    if message.trim().is_empty() || bytes.len() > MAX_COMMIT_MESSAGE || bytes.contains(&0) || secret
    {
        return Err(Failure::Refused(
            "a commit message is 1 to 4096 bytes of text without NUL or a credential",
        ));
    }
    let recorded = credentials
        .checkpoint(Some(record))
        .ok_or(Failure::Refused(
            "the node records no commits for this attempt",
        ))?;
    let commit = recorded.await.map_err(Failure::Record)?;
    if !object_id(&commit) {
        return Err(Failure::Record(CheckpointError::PushFailed));
    }
    Ok(applied(
        serde_json::json!({"commit": commit, "effect": "applied"}),
    ))
}

/// The channel's own answer to `POST` [`FETCH_PATH`].
pub(crate) async fn fetch(
    body: &[u8],
    credentials: &dyn Credentials,
) -> Result<Forwarded, Failure> {
    let Ok(FetchRequest { reference }) = serde_json::from_slice(body) else {
        return Err(Failure::Framing);
    };
    let fetched = credentials
        .fetch(reference.clone())
        .ok_or(Failure::Refused(
            "the node fetches no branches for this attempt",
        ))?;
    let commit = fetched.await.map_err(Failure::Fetch)?;
    if !object_id(&commit) {
        return Err(Failure::Fetch(CheckpointError::PushFailed));
    }
    let body = serde_json::json!({"ref": reference, "commit": commit, "effect": "applied"});
    Ok(applied(body))
}

fn applied(body: serde_json::Value) -> Forwarded {
    let body = body.to_string();
    let head = format!(
        "HTTP/1.1 200 Channel\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        body.len()
    );
    Forwarded {
        response: [head.into_bytes(), body.into_bytes()].concat(),
        status: 200,
        refused: None,
        not_applied: false,
        version: None,
        foreign_version: false,
    }
}
