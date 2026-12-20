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
    fn request(&self, member: &str, value: &impl serde::Serialize) -> Result<reqwest::Response> {
        self.runtime.block_on(async {
            let http = reqwest::Client::builder()
                .no_proxy()
                .redirect(reqwest::redirect::Policy::none())
                .timeout(self.remaining()?)
                .build()?;
            let mut request = http
                .post(format!(
                    "{}/v1/worker/profiled/source/{}/lfs/{member}",
                    self.remote.origin, self.attempt
                ))
                .header("aq-source-api-version", "1")
                .json(value);
            for (name, value) in &self.remote.headers {
                request = request.header(name, value);
            }
            let response = request
                .send()
                .await
                .map_err(|_| anyhow::anyhow!("authenticated LFS source transport failed"))?;
            ensure!(
                response.status() == reqwest::StatusCode::OK,
                "authenticated LFS source refused ({})",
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
                "LFS source response version/cache policy"
            );
            Ok(response)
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
        let response = self.request(
            "manifest",
            &serde_json::json!({"attempt": request.attempt, "source":request.source}),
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
        // The peer checks this exact repository, binding, revision, digest and size,
        // even when no bytes need to cross the network on a warm read.
        let response = self.request("authorize", &serde_json::json!({"attempt":request.attempt,"source":request.source,"missing":[],"objects":[{"sha256":request.sha256,"size":request.size}]}))?;
        let mut reader = Stream {
            response,
            runtime: self.runtime.clone(),
            chunk: vec![],
            offset: 0,
        };
        let mut bytes = Vec::new();
        reader.by_ref().take(8193).read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= 8192, "LFS authorization reply too large");
        let verified: ObjectRequest =
            serde_json::from_slice(&bytes).context("invalid LFS authorization receipt")?;
        ensure!(verified == *request, "LFS authorization receipt differs");
        Ok(())
    }
    fn open(&self, request: &ObjectRequest) -> Result<Box<dyn Read + '_>> {
        self.authorize(request)?;
        let response = self.request("object", &serde_json::json!({"attempt":request.attempt,"source":request.source,"missing":[{"sha256":request.sha256,"size":request.size}]}))?;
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
    pub request: CandidateWrite,
    pub missing: Vec<DigestSize>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub offsets: std::collections::BTreeMap<String, u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<CandidateWrite>,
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

impl Remote {
    /// Checkpoint-bound raw ranges, on the same authenticated worker source channel.
    /// Reconciles peer state before sending any chunk or finalization, resumes from
    /// verified peer offsets after restart, and persists a covering receipt only
    /// after full range validation.
    pub(crate) fn retain_lfs_candidate(
        &self,
        request: &CandidateWrite,
        repository: &std::path::Path,
        journal_path: &std::path::Path,
        receipt_path: &std::path::Path,
        timeout: Duration,
    ) -> Result<()> {
        use crate::lfs::objects::{digest_shape, object_path, verified_file};
        use std::collections::{BTreeMap, BTreeSet};
        use std::io::{Seek, SeekFrom};
        request.source.validate()?;
        ensure!(
            !request.checkpoint_operation.is_nil()
                && request.candidate_base == request.source.checkout_head
                && crate::oid(&request.candidate_head),
            "invalid LFS candidate range"
        );
        let mut expected_objects = BTreeMap::new();
        for object in &request.objects {
            ensure!(
                digest_shape(&object.sha256)
                    && object.size > 0
                    && expected_objects
                        .insert(object.sha256.as_str(), object.size)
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
        let mut journal = match read_record::<CandidateUploadJournal>(journal_path)? {
            Some(saved) => {
                ensure!(
                    saved.request == *request,
                    "stored LFS upload journal differs from candidate range"
                );
                saved
            }
            None => {
                let fresh = CandidateUploadJournal {
                    request: request.clone(),
                    confirmed_offsets: BTreeMap::new(),
                    completed_objects: BTreeSet::new(),
                    pending_chunk: None,
                    finalizing: false,
                };
                crate::workspaces::write_record(journal_path, &fresh)?;
                fresh
            }
        };
        let runtime = tokio::runtime::Handle::try_current()?;
        let http = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(timeout)
            .build()?;
        let send = |member: &str,
                    bytes: Vec<u8>,
                    metadata: Option<serde_json::Value>|
         -> Result<Vec<u8>> {
            runtime.block_on(async {
                let mut call = http
                    .post(format!(
                        "{}/v1/worker/profiled/source/{}/lfs/{member}",
                        self.origin, request.attempt
                    ))
                    .header("aq-source-api-version", "1")
                    .header(
                        "content-type",
                        if metadata.is_some() {
                            "application/octet-stream"
                        } else {
                            "application/json"
                        },
                    )
                    .body(bytes);
                for (name, value) in &self.headers {
                    call = call.header(name, value);
                }
                if let Some(metadata) = metadata {
                    call = call.header("aq-lfs-write", serde_json::to_string(&metadata)?);
                }
                let mut response = call
                    .send()
                    .await
                    .map_err(|_| anyhow::anyhow!("LFS candidate transfer failed"))?;
                ensure!(
                    response.status() == reqwest::StatusCode::OK,
                    "LFS candidate transfer refused ({})",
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
                    "LFS candidate response policy"
                );
                let mut bytes = Vec::new();
                while let Some(chunk) = response
                    .chunk()
                    .await
                    .map_err(|_| anyhow::anyhow!("LFS candidate reply interrupted"))?
                {
                    ensure!(
                        bytes.len().saturating_add(chunk.len()) <= 1_048_576,
                        "LFS candidate reply too large"
                    );
                    bytes.extend_from_slice(&chunk);
                }
                Ok(bytes)
            })
        };
        let mut binding = serde_json::to_value(request)?;
        binding
            .as_object_mut()
            .context("LFS write binding shape")?
            .remove("objects");
        let WriteMissingReply {
            request: reply_request,
            missing,
            offsets,
            receipt,
        } = serde_json::from_slice(&send("write-missing", serde_json::to_vec(request)?, None)?)
            .context("invalid LFS missing reply")?;
        ensure!(reply_request == *request, "LFS candidate range changed");
        let mut missing_map = BTreeMap::new();
        for object in &missing {
            ensure!(
                expected_objects.get(object.sha256.as_str()) == Some(&object.size)
                    && missing_map
                        .insert(object.sha256.as_str(), object.size)
                        .is_none(),
                "LFS peer requested an unapproved object"
            );
        }
        for (digest, offset) in &offsets {
            let size = missing_map
                .get(digest.as_str())
                .copied()
                .context("LFS peer reported offset for non-missing object")?;
            ensure!(
                *offset <= size,
                "LFS peer upload offset exceeds object length"
            );
        }
        if let Some(pending) = journal.pending_chunk.clone() {
            if !missing_map.contains_key(pending.sha256.as_str()) {
                journal.confirmed_offsets.remove(&pending.sha256);
                journal.completed_objects.insert(pending.sha256);
            } else {
                let server_offset = offsets.get(&pending.sha256).copied().unwrap_or(0);
                let pending_end = pending
                    .offset
                    .checked_add(pending.length)
                    .context("LFS chunk offset overflow")?;
                ensure!(
                    server_offset <= pending_end,
                    "LFS peer upload offset conflicts with local pending chunk"
                );
                if server_offset > 0 {
                    journal
                        .confirmed_offsets
                        .insert(pending.sha256, server_offset);
                } else {
                    journal.confirmed_offsets.remove(&pending.sha256);
                }
            }
            journal.pending_chunk = None;
            crate::workspaces::write_record(journal_path, &journal)?;
        }
        if let Some(covering) = receipt {
            ensure!(
                missing.is_empty() && covering == *request,
                "LFS covering receipt range differs"
            );
            crate::workspaces::write_record(receipt_path, &covering)?;
            remove_if_present(journal_path)?;
            return Ok(());
        }
        let mut reconciled = false;
        for object in &request.objects {
            if !missing_map.contains_key(object.sha256.as_str())
                && journal.completed_objects.insert(object.sha256.clone())
            {
                journal.confirmed_offsets.remove(&object.sha256);
                reconciled = true;
            }
        }
        drop(missing_map);
        if reconciled {
            crate::workspaces::write_record(journal_path, &journal)?;
        }
        for object in missing {
            let mut file = verified_file(
                &object_path(repository, &object.sha256)?,
                &object.sha256,
                object.size,
            )?;
            let mut offset = offsets.get(&object.sha256).copied().unwrap_or(0);
            ensure!(
                offset < object.size,
                "LFS peer requested already-complete object"
            );
            file.seek(SeekFrom::Start(offset))?;
            loop {
                let count = (object.size - offset).min(65536) as usize;
                let mut bytes = vec![0; count];
                file.read_exact(&mut bytes)?;
                let next = offset + count as u64;
                journal.pending_chunk = Some(PendingChunk {
                    sha256: object.sha256.clone(),
                    size: object.size,
                    offset,
                    length: count as u64,
                });
                crate::workspaces::write_record(journal_path, &journal)?;
                let chunk_reply = send(
                    "write-object",
                    bytes,
                    Some(
                        serde_json::json!({"request":binding,"object":object,"offset":offset,"complete":next==object.size}),
                    ),
                )?;
                if next == object.size {
                    let verified: DigestSize = serde_json::from_slice(&chunk_reply)
                        .context("invalid LFS write receipt")?;
                    ensure!(verified == object, "LFS write digest or size differs");
                    journal.pending_chunk = None;
                    journal.confirmed_offsets.remove(&object.sha256);
                    journal.completed_objects.insert(object.sha256.clone());
                    crate::workspaces::write_record(journal_path, &journal)?;
                    break;
                }
                ensure!(chunk_reply.is_empty(), "premature LFS object receipt");
                journal.pending_chunk = None;
                journal
                    .confirmed_offsets
                    .insert(object.sha256.clone(), next);
                crate::workspaces::write_record(journal_path, &journal)?;
                offset = next;
            }
        }
        journal.finalizing = true;
        crate::workspaces::write_record(journal_path, &journal)?;
        let covering: CandidateWrite =
            serde_json::from_slice(&send("write-complete", serde_json::to_vec(request)?, None)?)
                .context("invalid LFS covering receipt")?;
        ensure!(covering == *request, "LFS covering receipt range differs");
        crate::workspaces::write_record(receipt_path, &covering)?;
        remove_if_present(journal_path)?;
        Ok(())
    }
}
