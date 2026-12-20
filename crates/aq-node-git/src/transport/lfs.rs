//! LFS members of the authenticated worker source exchange. No upstream access.
use super::*;
use crate::lfs::objects::{ObjectRequest, ObjectTransport};
use crate::workspaces::{
    ManifestRequest, ManifestTransport, SourceAuthorization, WorkspaceSourceRequest,
};
use std::io::{self, Read};

pub(crate) struct LfsTransport {
    pub remote: Remote,
    pub attempt: Uuid,
    pub plan: Workspaces,
    /// The primary's node grant; `None` for a bundle-restored primary, which
    /// must stay without one.
    pub grant: Option<Grant>,
    pub deadline: std::time::Instant,
    pub runtime: tokio::runtime::Handle,
}
impl LfsTransport {
    fn remaining(&self) -> Result<Duration> {
        self.deadline
            .checked_duration_since(std::time::Instant::now())
            .context("LFS source preparation expired")
    }
    fn current(&self) -> Result<()> {
        self.runtime.block_on(async {
            ensure!(
                self.remote
                    .grant(self.attempt, self.remaining()?)
                    .await?
                    .as_ref()
                    == self.grant.as_ref(),
                "LFS primary grant changed or revoked"
            );
            ensure!(
                self.remote
                    .workspaces(self.attempt, self.remaining()?)
                    .await?
                    == self.plan,
                "LFS supplemental grant changed or revoked"
            );
            Ok(())
        })
    }
    fn request(
        &self,
        repository: Uuid,
        member: &str,
        query: &impl serde::Serialize,
    ) -> Result<reqwest::Response> {
        self.runtime.block_on(async {
            self.remote
                .lfs_call(
                    (self.attempt, repository),
                    reqwest::Method::GET,
                    member,
                    query,
                    None,
                    self.remaining()?,
                )
                .await
        })
    }
}
struct Stream {
    response: reqwest::Response,
    runtime: tokio::runtime::Handle,
    chunk: Vec<u8>,
    offset: usize,
}
impl Read for Stream {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() {
            return Ok(0);
        }
        while self.offset == self.chunk.len() {
            let chunk = self
                .runtime
                .block_on(self.response.chunk())
                .map_err(|_| io::Error::other("authenticated LFS stream interrupted"))?;
            let Some(chunk) = chunk else {
                return Ok(0);
            };
            self.chunk = chunk.to_vec();
            self.offset = 0;
        }
        let n = output.len().min(self.chunk.len() - self.offset);
        output[..n].copy_from_slice(&self.chunk[self.offset..self.offset + n]);
        self.offset += n;
        Ok(n)
    }
}
impl ManifestTransport for LfsTransport {
    fn fetch(&self, request: &ManifestRequest) -> Result<Vec<u8>> {
        ensure!(
            request.attempt == self.attempt,
            "LFS manifest attempt differs"
        );
        self.current()?;
        request.source.validate()?;
        let response = self.request(
            request.source.repository_id,
            &request.source.manifest_sha256,
            &(),
        )?;
        let mut reader = Stream {
            response,
            runtime: self.runtime.clone(),
            chunk: vec![],
            offset: 0,
        };
        let mut bytes = Vec::new();
        (&mut reader)
            .take(
                request
                    .source
                    .manifest_size
                    .checked_add(1)
                    .context("manifest size overflow")?,
            )
            .read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 == request.source.manifest_size,
            "LFS manifest length differs"
        );
        self.current()?;
        Ok(bytes)
    }
}
impl ObjectTransport for LfsTransport {
    fn authorize(&self, request: &ObjectRequest) -> Result<()> {
        ensure!(
            request.attempt == self.attempt,
            "LFS object attempt differs"
        );
        self.current()?;
        request.source.validate()?;
        // Re-fetch the granted, scoped inventory even for a warm object cache.
        let descriptor = self
            .plan
            .primary_lfs_v1
            .iter()
            .chain(
                self.plan
                    .workspaces
                    .iter()
                    .filter_map(|p| p.lfs_v1.as_ref()),
            )
            .find(|s| s.identity() == request.source)
            .context("LFS object source is not granted")?;
        let manifest = descriptor.fetch_manifest(self.attempt, &request.source, self)?;
        ensure!(
            manifest
                .entries
                .iter()
                .any(|e| e.sha256 == request.sha256 && e.size == request.size),
            "LFS object absent from granted inventory"
        );
        Ok(())
    }

    fn open(&self, request: &ObjectRequest) -> Result<Box<dyn Read + '_>> {
        self.authorize(request)?;
        let response = self.request(
            request.source.repository_id,
            &format!("{}/object", request.sha256),
            &serde_json::json!({"binding_generation":request.source.binding_generation,
                "checkout_head":request.source.checkout_head,"size":request.size}),
        )?;
        ensure!(
            response
                .headers()
                .get("content-type")
                .and_then(|v| v.to_str().ok())
                == Some("application/octet-stream"),
            "LFS object response type"
        );
        Ok(Box::new(Stream {
            response,
            runtime: self.runtime.clone(),
            chunk: vec![],
            offset: 0,
        }))
    }
}
impl SourceAuthorization for LfsTransport {
    fn check_current(&self, request: &WorkspaceSourceRequest<'_>) -> Result<()> {
        ensure!(
            request.attempt == self.attempt && *request.plan == self.plan,
            "LFS source plan differs"
        );
        self.current()
    }
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DigestSize {
    pub sha256: String,
    pub size: u64,
}
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateWrite {
    pub attempt: Uuid,
    pub source: crate::workspaces::SourceIdentity,
    pub checkpoint_operation: Uuid,
    pub candidate_base: String,
    pub candidate_head: String,
    pub objects: Vec<DigestSize>,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PendingChunk {
    pub sha256: String,
    pub size: u64,
    pub offset: u64,
    pub length: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CandidateUploadJournal {
    pub request: CandidateWrite,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub confirmed_offsets: std::collections::BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeSet::is_empty")]
    pub completed_objects: std::collections::BTreeSet<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pending_chunk: Option<PendingChunk>,
    #[serde(default)]
    pub finalizing: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WriteMissingReply {
    pub missing: Vec<DigestSize>,
}

/// Shared server range: checkout_head remains the granted Git commit string.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointRange {
    pub operation_id: Uuid,
    pub binding_generation: u64,
    pub base: String,
    pub head: String,
}
impl CandidateWrite {
    pub fn range(&self) -> CheckpointRange {
        CheckpointRange {
            operation_id: self.checkpoint_operation,
            binding_generation: self.source.binding_generation,
            base: self.candidate_base.clone(),
            head: self.candidate_head.clone(),
        }
    }
    pub fn transfer_id(&self) -> Uuid {
        use sha2::{Digest, Sha256};
        let digest = Sha256::digest(
            serde_json::to_vec(&(self.attempt, self.checkpoint_operation, &self.source))
                .expect("source serialization"),
        );
        Uuid::from_bytes(digest[..16].try_into().expect("UUID length"))
    }
}

fn read_record<T: serde::de::DeserializeOwned>(path: &std::path::Path) -> Result<Option<T>> {
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
    let file = match std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW)
        .open(path)
    {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    let metadata = file.metadata()?;
    ensure!(
        metadata.is_file() && metadata.nlink() == 1,
        "LFS candidate record alias"
    );
    let mut bytes = Vec::new();
    file.take(1_048_577).read_to_end(&mut bytes)?;
    ensure!(bytes.len() <= 1_048_576, "LFS candidate record too large");
    Ok(Some(
        serde_json::from_slice(&bytes).context("invalid LFS candidate record")?,
    ))
}

fn remove_if_present(path: &std::path::Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}

impl CandidateUploadJournal {
    pub(crate) fn prepare(request: &CandidateWrite, path: &std::path::Path) -> Result<Self> {
        let journal = match read_record::<Self>(path)? {
            Some(saved) => {
                ensure!(
                    saved.request == *request,
                    "stored LFS upload journal differs from candidate range"
                );
                saved
            }
            None => Self {
                request: request.clone(),
                confirmed_offsets: Default::default(),
                completed_objects: Default::default(),
                pending_chunk: None,
                finalizing: false,
            },
        };
        crate::workspaces::write_record(path, &journal)?;
        Ok(journal)
    }
}

impl Remote {
    async fn lfs_call(
        &self,
        scope: (Uuid, Uuid),
        method: reqwest::Method,
        member: &str,
        query: &impl serde::Serialize,
        body: Option<reqwest::Body>,
        timeout: Duration,
    ) -> Result<reqwest::Response> {
        let (attempt, repository) = scope;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()?;
        let mut call = http
            .request(
                method,
                format!(
                    "{}/v1/git/grants/{attempt}/workspaces/lfs/{repository}/{member}",
                    self.origin
                ),
            )
            .query(query)
            .header("aq-source-api-version", "1")
            .header("accept-encoding", "identity");
        for (name, value) in &self.headers {
            call = call.header(name, value);
        }
        if let Some(body) = body {
            call = call
                .header("content-type", "application/octet-stream")
                .body(body);
        }
        let response = call
            .send()
            .await
            .map_err(|_| anyhow::anyhow!("authenticated LFS transfer failed"))?;
        ensure!(
            response.status().is_success(),
            "authenticated LFS transfer refused ({})",
            response.status()
        );
        ensure!(
            response
                .headers()
                .get("aq-source-api-version")
                .and_then(|v| v.to_str().ok())
                == Some("1")
                && response
                    .headers()
                    .get("cache-control")
                    .and_then(|v| v.to_str().ok())
                    == Some("no-store"),
            "LFS response version/cache policy"
        );
        ensure!(
            response
                .headers()
                .get("content-encoding")
                .is_none_or(|v| v == "identity"),
            "LFS response encoding"
        );
        Ok(response)
    }

    /// Replay staging and negotiate authoritative coverage before advancing a ref.
    pub(crate) fn retain_lfs_candidate(
        &self,
        request: &CandidateWrite,
        repository: &std::path::Path,
        bundle: &std::path::Path,
        journal_path: &std::path::Path,
        receipt_path: &std::path::Path,
        timeout: Duration,
    ) -> Result<()> {
        use crate::lfs::objects::{digest_shape, object_path, verified_file};
        use sha2::{Digest, Sha256};
        use std::collections::BTreeMap;
        request.source.validate()?;
        ensure!(
            !request.checkpoint_operation.is_nil()
                && request.candidate_base == request.source.checkout_head
                && crate::oid(&request.candidate_head),
            "invalid LFS candidate range"
        );
        let mut expected = BTreeMap::new();
        for object in &request.objects {
            ensure!(
                digest_shape(&object.sha256)
                    && object.size > 0
                    && expected
                        .insert(object.sha256.clone(), object.size)
                        .is_none(),
                "invalid or duplicate LFS candidate object"
            );
        }
        if let Some(saved) = read_record::<CandidateWrite>(receipt_path)? {
            ensure!(
                saved == *request,
                "stored LFS covering receipt differs from candidate range"
            );
            remove_if_present(journal_path)?;
            return Ok(());
        }
        let mut journal = CandidateUploadJournal::prepare(request, journal_path)?;
        let runtime = tokio::runtime::Handle::try_current()?;
        let range = request.range();
        runtime.block_on(async {
            let mut file = std::fs::File::open(bundle)?;
            let size = file.metadata()?.len();
            let mut hash = Sha256::new();
            let mut buf = [0; 65536];
            loop {
                let n = file.read(&mut buf)?;
                if n == 0 {
                    break;
                }
                hash.update(&buf[..n]);
            }
            let mut query = serde_json::to_value(&range)?;
            query["transfer_id"] = serde_json::json!(request.transfer_id());
            query["size"] = serde_json::json!(size);
            query["sha256"] = serde_json::json!(format!("{:x}", hash.finalize()));
            self.lfs_call(
                (request.attempt, request.source.repository_id),
                reqwest::Method::PUT,
                "checkpoint/bundle",
                &query,
                Some(reqwest::Body::from(tokio::fs::File::open(bundle).await?)),
                timeout,
            )
            .await?;
            let mut previous: Option<BTreeMap<String, u64>> = None;
            loop {
                // POST uses the shared Range JSON, with no worker-supplied inventory.
                let http = reqwest::Client::builder()
                    .no_proxy()
                    .redirect(reqwest::redirect::Policy::none())
                    .timeout(timeout)
                    .build()?;
                let mut call = http
                    .post(format!(
                        "{}/v1/git/grants/{}/workspaces/lfs/{}/checkpoint",
                        self.origin, request.attempt, request.source.repository_id
                    ))
                    .header("aq-source-api-version", "1")
                    .header("accept-encoding", "identity")
                    .json(&range);
                for (name, value) in &self.headers {
                    call = call.header(name, value);
                }
                let mut response = call
                    .send()
                    .await
                    .map_err(|_| anyhow::anyhow!("LFS checkpoint negotiation failed"))?;
                ensure!(
                    response.status().is_success(),
                    "LFS checkpoint refused ({})",
                    response.status()
                );
                ensure!(
                    response
                        .headers()
                        .get("aq-source-api-version")
                        .and_then(|v| v.to_str().ok())
                        == Some("1")
                        && response
                            .headers()
                            .get("cache-control")
                            .and_then(|v| v.to_str().ok())
                            == Some("no-store")
                        && response
                            .headers()
                            .get("content-encoding")
                            .is_none_or(|v| v == "identity"),
                    "LFS checkpoint response policy"
                );
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| anyhow::anyhow!("LFS checkpoint reply interrupted"))?
                {
                    ensure!(
                        bytes.len().saturating_add(chunk.len()) <= 1_048_576,
                        "LFS checkpoint reply too large"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                let reply: WriteMissingReply = serde_json::from_slice(&bytes)
                    .context("invalid LFS covering receipt / missing reply")?;
                let mut missing = BTreeMap::new();
                for object in reply.missing {
                    ensure!(
                        expected.get(&object.sha256) == Some(&object.size)
                            && missing.insert(object.sha256, object.size).is_none(),
                        "LFS peer requested an unapproved object"
                    );
                }
                if missing.is_empty() {
                    crate::workspaces::write_record(receipt_path, request)?;
                    remove_if_present(journal_path)?;
                    return Ok(());
                }
                if let Some(prior) = &previous {
                    ensure!(
                        missing.len() < prior.len()
                            && missing.keys().all(|d| prior.contains_key(d)),
                        "LFS checkpoint made no progress"
                    );
                }
                for (sha256, size) in &missing {
                    let mut file = verified_file(&object_path(repository, sha256)?, sha256, *size)?;
                    std::io::Seek::rewind(&mut file)?;
                    journal.pending_chunk = Some(PendingChunk {
                        sha256: sha256.clone(),
                        size: *size,
                        offset: 0,
                        length: *size,
                    });
                    crate::workspaces::write_record(journal_path, &journal)?;
                    let mut query = serde_json::to_value(&range)?;
                    query["size"] = serde_json::json!(size);
                    self.lfs_call(
                        (request.attempt, request.source.repository_id),
                        reqwest::Method::PUT,
                        &format!("checkpoint/{sha256}"),
                        &query,
                        Some(reqwest::Body::from(tokio::fs::File::from_std(file))),
                        timeout,
                    )
                    .await?;
                    journal.pending_chunk = None;
                    journal.completed_objects.insert(sha256.clone());
                    crate::workspaces::write_record(journal_path, &journal)?;
                }
                journal.finalizing = true;
                crate::workspaces::write_record(journal_path, &journal)?;
                previous = Some(missing);
            }
        })
    }
}
