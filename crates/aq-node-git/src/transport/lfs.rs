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
    pub grant: Grant,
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
                    == Some(&self.grant),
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

impl Remote {
    /// Checkpoint-bound raw ranges, on the same authenticated worker source channel.
    /// No covering receipt is returned until the peer validates the complete range.
    pub(crate) fn retain_lfs_candidate(
        &self,
        request: &CandidateWrite,
        repository: &std::path::Path,
        timeout: Duration,
    ) -> Result<()> {
        use crate::lfs::objects::{object_path, verified_file};
        use std::io::Seek;
        request.source.validate()?;
        ensure!(
            !request.checkpoint_operation.is_nil()
                && request.candidate_base == request.source.checkout_head
                && crate::oid(&request.candidate_head),
            "invalid LFS candidate range"
        );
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
        #[derive(serde::Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Missing {
            request: CandidateWrite,
            missing: Vec<DigestSize>,
        }
        let mut binding = serde_json::to_value(request)?;
        binding
            .as_object_mut()
            .context("LFS write binding shape")?
            .remove("objects");
        let reply: Missing =
            serde_json::from_slice(&send("write-missing", serde_json::to_vec(request)?, None)?)
                .context("invalid LFS missing reply")?;
        ensure!(reply.request == *request, "LFS candidate range changed");
        let mut seen = std::collections::BTreeSet::new();
        for object in reply.missing {
            ensure!(
                request.objects.contains(&object) && seen.insert(object.sha256.clone()),
                "LFS peer requested an unapproved object"
            );
            let mut file = verified_file(
                &object_path(repository, &object.sha256)?,
                &object.sha256,
                object.size,
            )?;
            file.rewind()?;
            let mut offset = 0u64;
            loop {
                let count = (object.size - offset).min(65536) as usize;
                let mut bytes = vec![0; count];
                file.read_exact(&mut bytes)?;
                let next = offset + count as u64;
                let reply = send(
                    "write-object",
                    bytes,
                    Some(
                        serde_json::json!({"request":binding,"object":object,"offset":offset,"complete":next==object.size}),
                    ),
                )?;
                if next == object.size {
                    let verified: DigestSize =
                        serde_json::from_slice(&reply).context("invalid LFS write receipt")?;
                    ensure!(verified == object, "LFS write digest or size differs");
                    break;
                }
                ensure!(reply.is_empty(), "premature LFS object receipt");
                offset = next;
            }
        }
        let covering: CandidateWrite =
            serde_json::from_slice(&send("write-complete", serde_json::to_vec(request)?, None)?)
                .context("invalid LFS covering receipt")?;
        ensure!(covering == *request, "LFS covering receipt range differs");
        Ok(())
    }
}
