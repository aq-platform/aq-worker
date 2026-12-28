//! Request-capture peer for the protected workspace wire; no upstream credentials.
use super::*;
use crate::test_support::git;
use crate::transport::lfs::{CandidateWrite, CheckpointRange, DigestSize};
use crate::workspaces::{ScopedLfsManifest, Workspaces};
use axum::{
    Json, Router,
    extract::{Path as UrlPath, Query},
    http::{HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::{get, post, put},
};
use sha2::{Digest, Sha256};
use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Arc, Mutex},
};

#[derive(Default)]
pub(super) struct PeerState {
    pub plans: BTreeMap<Uuid, Workspaces>,
    pub manifests: BTreeMap<(Uuid, String), Vec<u8>>,
    pub stored: BTreeMap<String, Vec<u8>>,
    pub receipts: BTreeMap<(Uuid, Uuid), CandidateWrite>,
    pub uploaded_bytes: BTreeMap<String, u64>,
    pub write_missing_calls: usize,
    pub write_complete_calls: usize,
    pub write_object_calls: usize,
    pub drop_after_chunks: Option<usize>,
    pub drop_complete_once: bool,
    pub omit_digest_in_receipt: Option<String>,
    pub forbid_write_for_repo: BTreeSet<Uuid>,
    pub observed_writes: Vec<Uuid>,
    pub repository: Option<PathBuf>,
    pub bundles: BTreeMap<(Uuid, Uuid), (String, Vec<u8>, CandidateWrite)>,
    pub drop_stage_once: bool,
    pub revoked: bool,
    pub bad_manifest: bool,
    pub stuck_missing: bool,
    pub interrupt_object_once: bool,
    pub object_reads: usize,
    pub results: Vec<serde_json::Value>,
}
fn reply(bytes: Vec<u8>, kind: &str) -> Response {
    Response::builder()
        .header("aq-source-api-version", "1")
        .header("cache-control", "no-store")
        .header("content-type", kind)
        .body(axum::body::Body::from(bytes))
        .unwrap()
}
fn auth(headers: &HeaderMap) {
    assert_eq!(headers["authorization"], "Bearer node-secret");
}
fn wire(headers: &HeaderMap) {
    auth(headers);
    assert_eq!(headers["aq-source-api-version"], "1");
    assert_eq!(headers["accept-encoding"], "identity");
}
fn descriptor(g: &PeerState, attempt: Uuid, repo: Uuid) -> Option<crate::workspaces::LfsSource> {
    let plan = g.plans.get(&attempt)?;
    plan.primary_lfs_v1
        .iter()
        .chain(plan.workspaces.iter().filter_map(|p| p.lfs_v1.as_ref()))
        .find(|d| d.repository_id == repo)
        .cloned()
}
pub(super) fn peer_router(state: Arc<Mutex<PeerState>>) -> Router {
    let (plans, reads, objects, stages, writes, negotiations, results) = (
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
        state.clone(),
    );
    Router::new()
        .route(
            "/v1/git/grants/{id}/workspaces",
            get(move |UrlPath(id): UrlPath<Uuid>, headers: HeaderMap| {
                let state = plans.clone();
                async move {
                    auth(&headers);
                    Json(
                        state
                            .lock()
                            .unwrap()
                            .plans
                            .get(&id)
                            .cloned()
                            .unwrap_or_default(),
                    )
                }
            }),
        )
        .route(
            "/v1/git/grants/{id}/workspaces/result",
            put(
                move |headers: HeaderMap, Json(body): Json<serde_json::Value>| {
                    let state = results.clone();
                    async move {
                        auth(&headers);
                        state.lock().unwrap().results.push(body);
                        StatusCode::OK
                    }
                },
            ),
        )
        .route(
            "/v1/git/grants/{id}/workspaces/lfs/{repo}/{digest}",
            get(
                move |UrlPath((attempt, repo, digest)): UrlPath<(Uuid, Uuid, String)>,
                      headers: HeaderMap| {
                    let state = reads.clone();
                    async move {
                        wire(&headers);
                        let g = state.lock().unwrap();
                        if g.revoked {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        let Some(d) = descriptor(&g, attempt, repo) else {
                            return StatusCode::FORBIDDEN.into_response();
                        };
                        if digest != d.manifest_sha256 {
                            return StatusCode::NOT_FOUND.into_response();
                        }
                        let Some(mut bytes) = g.manifests.get(&(repo, d.checkout_head)).cloned()
                        else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        if g.bad_manifest {
                            bytes[0] ^= 1;
                        }
                        reply(bytes, "application/json")
                    }
                },
            ),
        )
        .route(
            "/v1/git/grants/{id}/workspaces/lfs/{repo}/{digest}/object",
            get(
                move |UrlPath((attempt, repo, digest)): UrlPath<(Uuid, Uuid, String)>,
                      Query(q): Query<BTreeMap<String, String>>,
                      headers: HeaderMap| {
                    let state = objects.clone();
                    async move {
                        wire(&headers);
                        let mut g = state.lock().unwrap();
                        if g.revoked {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        let Some(d) = descriptor(&g, attempt, repo) else {
                            return StatusCode::FORBIDDEN.into_response();
                        };
                        assert_eq!(q.len(), 3);
                        assert_eq!(q["checkout_head"], d.checkout_head);
                        assert_eq!(q["binding_generation"], d.binding_generation.to_string());
                        let manifest: ScopedLfsManifest =
                            serde_json::from_slice(&g.manifests[&(repo, d.checkout_head)]).unwrap();
                        let size = q["size"].parse::<u64>().unwrap();
                        if !manifest
                            .entries
                            .iter()
                            .any(|e| e.sha256 == digest && e.size == size)
                        {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        let Some(mut bytes) = g.stored.get(&digest).cloned() else {
                            return StatusCode::NOT_FOUND.into_response();
                        };
                        g.object_reads += 1;
                        if g.interrupt_object_once {
                            g.interrupt_object_once = false;
                            bytes.truncate(bytes.len() / 2);
                            let stream = futures_util::stream::iter(vec![
                                Ok::<_, std::io::Error>(axum::body::Bytes::from(bytes)),
                                Err(std::io::Error::other("fixture interrupted object stream")),
                            ]);
                            return Response::builder()
                                .header("aq-source-api-version", "1")
                                .header("cache-control", "no-store")
                                .header("content-type", "application/octet-stream")
                                .header("content-length", size)
                                .body(axum::body::Body::from_stream(stream))
                                .unwrap();
                        }
                        reply(bytes, "application/octet-stream")
                    }
                },
            ),
        )
        .route(
            "/v1/git/grants/{id}/workspaces/lfs/{repo}/checkpoint/bundle",
            put(
                move |UrlPath((attempt, repo)): UrlPath<(Uuid, Uuid)>,
                      Query(q): Query<BTreeMap<String, String>>,
                      headers: HeaderMap,
                      body: axum::body::Bytes| {
                    let state = stages.clone();
                    async move {
                        wire(&headers);
                        assert_eq!(headers["content-type"], "application/octet-stream");
                        assert_eq!(q.len(), 7);
                        let range = range_query(&q);
                        let transfer: Uuid = q["transfer_id"].parse().unwrap();
                        assert_eq!(q["size"], body.len().to_string());
                        assert_eq!(q["sha256"], format!("{:x}", Sha256::digest(&body)));
                        let mut g = state.lock().unwrap();
                        if g.forbid_write_for_repo.contains(&repo) {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        let repository = g.repository.as_ref().unwrap();
                        let temp = tempfile::NamedTempFile::new().unwrap();
                        std::fs::write(temp.path(), &body).unwrap();
                        let path = temp.path().to_str().unwrap();
                        git(repository, &["bundle", "verify", path]);
                        assert_eq!(
                            git(repository, &["bundle", "list-heads", path]),
                            format!("{} refs/aq-git/transfers/{transfer}", range.head)
                        );
                        let header = body
                            .split(|b| *b == b'\n')
                            .take_while(|line| !line.is_empty())
                            .map(|line| String::from_utf8_lossy(line).into_owned())
                            .collect::<Vec<_>>();
                        assert!(
                            header
                                .iter()
                                .any(|line| line.starts_with(&format!("-{} ", range.base))),
                            "granted base prerequisite absent"
                        );
                        git(repository, &["bundle", "unbundle", path]);
                        // Enumerate committed pointer blobs independently of the worker's object list.
                        let mut commits = vec![range.base.clone()];
                        commits.extend(
                            git(
                                repository,
                                &["rev-list", &format!("{}..{}", range.base, range.head)],
                            )
                            .lines()
                            .map(str::to_owned),
                        );
                        let mut coverage = BTreeMap::new();
                        for commit in commits {
                            let listing = git(repository, &["ls-tree", "-r", &commit]);
                            for line in listing.lines() {
                                let (meta, _) = line.split_once('\t').unwrap();
                                let parts = meta.split_whitespace().collect::<Vec<_>>();
                                if parts[1] != "blob"
                                    || git(repository, &["cat-file", "-s", parts[2]])
                                        .parse::<u64>()
                                        .unwrap()
                                        > 1024
                                {
                                    continue;
                                }
                                let blob = git(repository, &["cat-file", "blob", parts[2]]);
                                if blob.starts_with("version https://git-lfs.github.com/spec/v1\n")
                                {
                                    let (digest, size) =
                                        super::candidate::parse_lfs_pointer(&format!("{blob}\n"))
                                            .unwrap();
                                    coverage.insert(digest, size);
                                }
                            }
                        }
                        let req = CandidateWrite {
                            attempt,
                            source: crate::workspaces::SourceIdentity {
                                repository_id: repo,
                                binding_generation: range.binding_generation,
                                checkout_head: range.base.clone(),
                            },
                            checkpoint_operation: range.operation_id,
                            candidate_base: range.base,
                            candidate_head: range.head,
                            objects: coverage
                                .into_iter()
                                .map(|(sha256, size)| DigestSize { sha256, size })
                                .collect(),
                        };
                        assert_eq!(req.transfer_id(), transfer);
                        let staged = (q["sha256"].clone(), body.to_vec(), req);
                        if let Some(old) = g.bundles.get(&(repo, range.operation_id)) {
                            assert_eq!(old, &staged);
                        }
                        g.bundles.insert((repo, range.operation_id), staged);
                        if g.drop_stage_once {
                            g.drop_stage_once = false;
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        let mut response = reply(vec![], "application/octet-stream");
                        *response.status_mut() = StatusCode::NO_CONTENT;
                        response
                    }
                },
            ),
        )
        .route(
            "/v1/git/grants/{id}/workspaces/lfs/{repo}/checkpoint/{digest}",
            put(
                move |UrlPath((_attempt, repo, digest)): UrlPath<(Uuid, Uuid, String)>,
                      Query(q): Query<BTreeMap<String, String>>,
                      headers: HeaderMap,
                      body: axum::body::Bytes| {
                    let state = writes.clone();
                    async move {
                        wire(&headers);
                        assert_eq!(headers["content-type"], "application/octet-stream");
                        assert_eq!(q.len(), 5);
                        let range = range_query(&q);
                        let mut g = state.lock().unwrap();
                        let req = &g.bundles[&(repo, range.operation_id)].2;
                        assert_eq!(req.range(), range);
                        assert!(
                            req.objects
                                .iter()
                                .any(|o| o.sha256 == digest && o.size == body.len() as u64)
                        );
                        assert_eq!(q["size"], body.len().to_string());
                        assert_eq!(format!("{:x}", Sha256::digest(&body)), digest);
                        g.write_object_calls += 1;
                        g.observed_writes.push(repo);
                        *g.uploaded_bytes.entry(digest.clone()).or_default() += body.len() as u64;
                        g.stored.insert(digest, body.to_vec());
                        if g.drop_after_chunks.take().is_some() {
                            return StatusCode::BAD_GATEWAY.into_response();
                        }
                        let mut response = reply(vec![], "application/octet-stream");
                        *response.status_mut() = StatusCode::NO_CONTENT;
                        response
                    }
                },
            ),
        )
        .route(
            "/v1/git/grants/{id}/workspaces/lfs/{repo}/checkpoint",
            post(
                move |UrlPath((attempt, repo)): UrlPath<(Uuid, Uuid)>,
                      headers: HeaderMap,
                      Json(range): Json<CheckpointRange>| {
                    let state = negotiations.clone();
                    async move {
                        wire(&headers);
                        let mut g = state.lock().unwrap();
                        g.write_missing_calls += 1;
                        g.observed_writes.push(repo);
                        if g.forbid_write_for_repo.contains(&repo) {
                            return StatusCode::FORBIDDEN.into_response();
                        }
                        let req = g.bundles[&(repo, range.operation_id)].2.clone();
                        assert_eq!(req.attempt, attempt);
                        assert_eq!(req.range(), range);
                        let missing = req
                            .objects
                            .iter()
                            .filter(|o| g.stuck_missing || !g.stored.contains_key(&o.sha256))
                            .cloned()
                            .collect::<Vec<_>>();
                        if missing.is_empty() {
                            if g.omit_digest_in_receipt.is_some() {
                                return reply(
                                    br#"{"missing":[],"untrusted_coverage":true}"#.to_vec(),
                                    "application/json",
                                );
                            }
                            if !g.receipts.contains_key(&(repo, range.operation_id)) {
                                g.write_complete_calls += 1;
                            }
                            g.receipts.insert((repo, range.operation_id), req);
                            if g.drop_complete_once {
                                g.drop_complete_once = false;
                                return StatusCode::BAD_GATEWAY.into_response();
                            }
                        }
                        reply(
                            serde_json::to_vec(&serde_json::json!({"missing":missing})).unwrap(),
                            "application/json",
                        )
                    }
                },
            ),
        )
        .layer(axum::extract::DefaultBodyLimit::max(16 * 1024 * 1024))
}
fn range_query(q: &BTreeMap<String, String>) -> CheckpointRange {
    CheckpointRange {
        operation_id: q["operation_id"].parse().unwrap(),
        binding_generation: q["binding_generation"].parse().unwrap(),
        base: q["base"].clone(),
        head: q["head"].clone(),
    }
}
