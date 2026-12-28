//! Existing native machine routes, consumed through the frozen public contract.
//! No redirects, legacy execution decoder or runnable grant inference; only read-only
//! preparation fetches (artifacts, materials, source) retry transient failures.
//! Durable request ownership and recovery remain the caller's responsibility.
use crate::backend::TemplateDigest;
use crate::config::WorkerConfig;
use anyhow::{Result, ensure};
use aq_admission::{
    ArtifactRef, LaunchBinding, MaterialLease, RetainedArtifact, SessionIdentity, result_record,
    started, stopped,
    transport::{
        self, ArtifactFetch, MaterialDelivery, MaterialFetch, Register, TransportDocument,
    },
};
use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD};
use reqwest::{Response, header};
use serde::{Serialize, de::DeserializeOwned};
use std::{sync::Arc, time::Duration};
use tokio::sync::Semaphore;
use uuid::Uuid;
use zeroize::Zeroizing;
pub mod control;
mod mail;
mod phase_history;
pub mod phase_terminal;
pub mod preparation_refresh_v1;
pub mod preparation_v2;
mod refresh_history;
mod refresh_terminal;
#[cfg(test)]
mod retry_tests;
mod scoped_presence;
pub mod source;
#[cfg(any(test, feature = "test-support"))]
pub mod test_clock;

#[derive(Clone)]
pub struct NativeClient {
    service_provisioning: Option<crate::native::launch::services::ServiceProvisioning>,
    control: reqwest::Client,
    bulk: reqwest::Client,
    renewal: reqwest::Client,
    mail: reqwest::Client,
    base: String,
    node: Uuid,
    credential: header::HeaderValue,
    control_slots: Arc<Semaphore>,
    bulk_slots: Arc<Semaphore>,
    renewal_slots: Arc<Semaphore>,
    phase_terminal_safety: reqwest::Client,
    phase_terminal_safety_slots: Arc<Semaphore>,
    /// Boot-clock deadline before which fetch retries must end (`fetch_until`).
    fetch_deadline_ns: u64,
    route_headers: RouteHeaders,
    checkpoint_author: bool,
    workspace_expansion: bool,
}
pub use aq_node_service::native_transport::{
    FETCH_BACKOFF, FETCH_SPAN, FETCH_TRIES, HttpStatus, RouteHeaders, SAME_BACKOFF, SAME_TRIES,
    SANDBOX_COPY_BOUND_HEADER, SANDBOX_TEMPLATE_HEADER, TASK_POSTGRES_HEADER, TransportFailed,
    fetch_retry_wait, retry_schedule,
};
pub(crate) use aq_node_service::native_transport::{refused, retry_same};
pub async fn fetch_retried<T, F>(deadline_ns: u64, call: impl FnMut() -> F) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    aq_node_service::native_transport::fetch_retried(deadline_ns, call, boot_ns).await
}

#[cfg(feature = "test-support")]
pub use fetch_retried as fetch_retried_for_test;
/// What one node's sandbox can take, as measured on the host (see `with_sandbox_capacity`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SandboxCapacity {
    /// Compatibility copy capacity; streaming executors report `u64::MAX`.
    /// `None` means there is no sandbox executor.
    pub copy_bound_bytes: Option<u64>,
    /// Whether a task PostgreSQL can run in this node's sandbox.
    pub postgres: bool,
}
/// No Debug/Serialize: private body bytes must not become logs or journal JSON.
pub struct PrivateMaterial {
    pub(super) delivery: MaterialDelivery,
    pub(super) retrieval_deadline_ns: u64,
    pub(super) operation_id: Uuid,
    pub(super) sent_ns: u64,
    pub(super) received_ns: u64,
    /// C5b: the stored version of a subscription login (`aq-material-version`).
    pub(super) login_version: Option<i64>,
    pub(super) bytes: Zeroizing<Vec<u8>>,
}
impl PrivateMaterial {
    pub fn delivery(&self) -> &MaterialDelivery {
        &self.delivery
    }
    pub fn retrieval_deadline_ns(&self) -> u64 {
        self.retrieval_deadline_ns
    }
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }
}
pub struct ArtifactChunk {
    pub descriptor: RetainedArtifact,
    pub offset: u64,
    pub bytes: Vec<u8>,
}
fn secret(value: &str) -> Result<header::HeaderValue> {
    let mut value = header::HeaderValue::from_str(value)
        .map_err(|_| anyhow::anyhow!("invalid protected transport header"))?;
    value.set_sensitive(true);
    Ok(value)
}
pub(crate) fn metadata<T: DeserializeOwned>(response: &Response, name: &str) -> Result<T> {
    let mut values = response.headers().get_all(name).iter();
    let value = values
        .next()
        .ok_or_else(|| anyhow::anyhow!("missing native metadata"))?;
    ensure!(
        values.next().is_none() && value.len() <= 4096,
        "native metadata bound"
    );
    let bytes = URL_SAFE_NO_PAD
        .decode(value.as_bytes())
        .map_err(|_| anyhow::anyhow!("invalid native metadata encoding"))?;
    serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid native metadata shape"))
}
/// Whether the first `name` header of `response` is exactly `value`.
fn header_is(response: &Response, name: impl header::AsHeaderName, value: &str) -> bool {
    response.headers().get(name).is_some_and(|v| v == value)
}
pub(crate) fn body_type(response: &Response) -> Result<()> {
    ensure!(
        header_is(response, header::CONTENT_TYPE, "application/octet-stream")
            && header_is(response, header::CACHE_CONTROL, "no-store"),
        "native private body headers"
    );
    Ok(())
}
pub(super) fn boot_ns() -> Result<u64> {
    #[cfg(any(test, feature = "test-support"))]
    if let Some(now) = test_clock::now() {
        return Ok(now);
    }
    aq_node_service::native_transport::boot_ns()
}

pub(crate) use aq_node_service::native_transport::body;

fn allows_coordinator_url(url: &reqwest::Url) -> bool {
    // Resolve no names to grant the plaintext exception. A hostname may
    // change addresses; only an explicitly numeric loopback is local.
    let numeric_loopback = url.host_str().is_some_and(|host| {
        host.trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .is_ok_and(|address| address.is_loopback())
    });
    (url.scheme() == "https" || (url.scheme() == "http" && numeric_loopback))
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none()
}

async fn send_json(
    builder: reqwest::RequestBuilder,
    payload: &impl Serialize,
    limit: usize,
) -> Result<Response> {
    let bytes = serde_json::to_vec(payload)?;
    ensure!(bytes.len() <= limit, "native request size");
    let response = aq_node_service::transport_health::observe(builder.body(bytes).send().await)
        .map_err(|e| {
            tracing::warn!(cause = %aq_node_service::transport_health::chain(e), "native request transport failed");
            TransportFailed("native request transport failed; disposition unknown")
        })?;
    if !response.status().is_success() {
        return Err(refused(response).await);
    }
    Ok(response)
}
impl NativeClient {
    pub fn from_config(config: &WorkerConfig) -> Result<Self> {
        let url = reqwest::Url::parse(&config.server_url)
            .map_err(|_| anyhow::anyhow!("invalid native coordinator URL"))?;
        ensure!(
            allows_coordinator_url(&url)
                && !config.node_id.is_nil()
                && !config.credential.is_empty()
                && config.cf_client_id.is_some() == config.cf_client_secret.is_some(),
            "invalid native transport configuration"
        );
        let credential = secret(&format!("Bearer {}", config.credential))?;
        let mut headers = header::HeaderMap::new();
        if let (Some(id), Some(key)) = (&config.cf_client_id, &config.cf_client_secret) {
            headers.insert("cf-access-client-id", secret(id)?);
            headers.insert("cf-access-client-secret", secret(key)?);
        }
        let client = || {
            aq_node_service::transport_health::tune(reqwest::Client::builder())
                .redirect(reqwest::redirect::Policy::none())
                .retry(reqwest::retry::never())
                .no_proxy()
                .connect_timeout(Duration::from_secs(3))
                .timeout(Duration::from_secs(10))
                .default_headers(headers.clone())
                .build()
        };
        Ok(Self {
            service_provisioning: None,
            control: client()?,
            bulk: client()?,
            renewal: client()?,
            mail: client()?,
            base: config.server_url.trim_end_matches('/').into(),
            node: config.node_id,
            credential,
            control_slots: Arc::new(Semaphore::new(2)),
            bulk_slots: Arc::new(Semaphore::new(2)),
            renewal_slots: Arc::new(Semaphore::new(1)),
            phase_terminal_safety: client()?,
            phase_terminal_safety_slots: Arc::new(Semaphore::new(1)),
            fetch_deadline_ns: u64::MAX,
            route_headers: RouteHeaders::default(),
            checkpoint_author: false,
            workspace_expansion: false,
        })
    }
    /// This client, on the same lanes, with fetch retries that end before `deadline_ns`: the
    /// boot-clock preparation or retrieval deadline of the inputs it reads.
    pub fn for_node_slot(mut self, slot: u32, registered_slots: u32) -> Self {
        use aq_admission::node_slots::{SLOT_HEADER, SLOTS_HEADER};
        let routes = (self.route_headers).on("poll", SLOT_HEADER, Some(slot.into()));
        self.route_headers = routes.on("register", SLOTS_HEADER, Some(registered_slots.into()));
        self
    }
    pub fn with_git_author_support(mut self, supported: bool) -> Self {
        self.checkpoint_author = supported;
        self
    }
    pub fn with_workspace_expansion(mut self, supported: bool) -> Self {
        self.workspace_expansion = supported;
        self
    }
    /// Reports `resolved`, the launch template digest found on the node's daemon, with each
    /// inventory; `None` reports none.
    pub fn with_sandbox_template(mut self, resolved: Option<&TemplateDigest>) -> Self {
        let value = resolved.and_then(|digest| header::HeaderValue::from_str(digest.as_str()).ok());
        self.route_headers =
            (self.route_headers).on("inventory-v2", SANDBOX_TEMPLATE_HEADER, value);
        self
    }
    /// Reports what this node's sandbox can take with each inventory: its copy bound (`None`
    /// reports none) and whether it runs a task PostgreSQL. Placement must not send a larger
    /// source, or a PostgreSQL task, to a node that cannot take it.
    pub fn with_sandbox_capacity(mut self, capacity: &SandboxCapacity) -> Self {
        let bound = capacity.copy_bound_bytes.map(header::HeaderValue::from);
        let postgres = header::HeaderValue::from_static(if capacity.postgres { "1" } else { "0" });
        self.route_headers = (self.route_headers)
            .on("inventory-v2", SANDBOX_COPY_BOUND_HEADER, bound)
            .on("inventory-v2", TASK_POSTGRES_HEADER, Some(postgres));
        self
    }
    /// The headers this client adds per profiled route (slot, launch template).
    #[cfg(feature = "test-support")]
    pub fn route_headers(&self) -> &RouteHeaders {
        &self.route_headers
    }
    pub fn fetch_until(&self, deadline_ns: u64) -> Self {
        let mut client = self.clone();
        client.fetch_deadline_ns = deadline_ns;
        client
    }
    fn scope(&self, binding: &LaunchBinding) -> Result<()> {
        ensure!(
            matches!(binding.session, SessionIdentity::Remote { node_id, .. } if node_id == self.node),
            "native node scope"
        );
        Ok(())
    }
    fn profiled_post(&self, client: &reqwest::Client, path: &str) -> reqwest::RequestBuilder {
        let request = client
            .post(format!("{}/v1/worker/profiled/{path}", self.base))
            .header(header::AUTHORIZATION, self.credential.clone())
            .header(header::CONTENT_TYPE, "application/json");
        self.route_headers.apply(request, path)
    }
    /// P18: whether the attempts a restarted service found running are still current
    /// (`/v2/worker/readopt`, the node's credential). The answer is read by
    /// `runner::readoption`.
    pub async fn readopt(
        &self,
        request: &aq_admission_sandbox::sandbox::ReadoptionRequest,
    ) -> Result<aq_admission_sandbox::sandbox::ReadoptionResponse> {
        use aq_admission_sandbox::sandbox::SandboxDocument;
        request.validate()?;
        ensure!(request.current.node_id == self.node, "native node scope");
        let _slot = self.control_slots.try_acquire()?;
        let builder = (self.control)
            .post(format!("{}/v2/worker/readopt", self.base))
            .header(header::AUTHORIZATION, self.credential.clone())
            .header(header::CONTENT_TYPE, "application/json");
        let document = SandboxDocument::ReadoptionRequest(request.clone());
        let response = send_json(builder, &document, 32_768).await?;
        let SandboxDocument::ReadoptionResponse(reply) =
            serde_json::from_slice(&body(response, 65_536).await?)?
        else {
            anyhow::bail!("unexpected re-adoption reply");
        };
        reply.validate()?;
        ensure!(
            reply.operation_id == request.operation_id
                && reply.previous == request.previous
                && reply.current == request.current,
            "re-adoption reply names another request"
        );
        Ok(reply)
    }
    /// Release a stale offer without reporting a harness launch failure.
    pub(crate) async fn decline_admission_race(&self, attempt: Uuid) -> Result<()> {
        let request =
            aq_protocol::WorkerDecline::new(attempt, "admission_race", "admission inputs changed");
        let _slot = self.control_slots.try_acquire()?;
        let response = send_json(
            self.control
                .post(format!("{}/v2/worker/launch-failure", self.base))
                .header(header::AUTHORIZATION, self.credential.clone())
                .header(header::CONTENT_TYPE, "application/json"),
            &request,
            4096,
        )
        .await?;
        body(response, 65_536).await?;
        Ok(())
    }
    pub async fn register(&self, request: &Register) -> Result<Register> {
        let document = TransportDocument::Register(request.clone());
        // Source feature records are validated separately from the legacy allowlist.
        super::git_features::validate_register(request)?;
        ensure!(request.identity.node_id == self.node, "native node scope");
        let _slot = self.control_slots.try_acquire()?;
        // #121 answers lock timeouts with 503; the server replays a registration by operation id.
        let send = || {
            send_json(
                self.profiled_post(&self.control, "register"),
                &document,
                65_536,
            )
        };
        let response = fetch_retried(boot_ns()? + FETCH_SPAN.as_nanos() as u64, send).await?;
        let registered = super::git_features::decode_register(&body(response, 65_536).await?)?;
        ensure!(
            serde_json::to_value(TransportDocument::Register(registered.clone()))?
                == serde_json::to_value(&document)?,
            "native registration correlation"
        );
        Ok(registered)
    }
    pub async fn started(&self, request: &started::Request) -> Result<started::Receipt> {
        request.validate()?;
        self.scope(&request.binding)?;
        let _slot = self.control_slots.try_acquire()?;
        let response = send_json(
            self.profiled_post(&self.control, "started"),
            &self.lifecycle_body(request),
            started::MAX_BYTES,
        )
        .await?;
        Ok(started::decode_receipt(
            &body(response, started::MAX_BYTES).await?,
            request,
        )?)
    }
    pub async fn stopped(&self, request: &stopped::Request) -> Result<stopped::Receipt> {
        request.validate()?;
        self.scope(&request.evidence.binding)?;
        let _slot = self.control_slots.try_acquire()?;
        let response = send_json(
            self.profiled_post(&self.control, "stopped"),
            request,
            stopped::MAX_BYTES,
        )
        .await?;
        Ok(stopped::decode_receipt(
            &body(response, stopped::MAX_BYTES).await?,
            request,
        )?)
    }
    pub async fn report(
        &self,
        request: &transport::ResultReport,
        expected_outcome: &ArtifactRef,
        stopped_receipt: &ArtifactRef,
        headers: Vec<(&'static str, String)>,
    ) -> Result<result_record::Receipt> {
        result_record::validate_report(request)?;
        self.scope(&request.binding)?;
        let _slot = self.bulk_slots.try_acquire()?;
        // P19: a result is resent (same operation id) until the server acknowledges it.
        let send = || {
            let mut builder = self.profiled_post(&self.bulk, "results");
            for (name, value) in &headers {
                builder = builder.header(*name, value.clone());
            }
            send_json(builder, request, result_record::MAX_BYTES)
        };
        let response =
            aq_node_service::native_transport::resend_while_unreachable(u64::MAX, send, boot_ns)
                .await?;
        let receipt = result_record::decode_receipt(
            &body(response, result_record::MAX_BYTES).await?,
            request,
        )?;
        ensure!(
            receipt.expected_outcome == *expected_outcome
                && receipt.stopped_receipt == *stopped_receipt,
            "result receipt owner pins changed"
        );
        Ok(receipt)
    }
    /// Sends the exact stored terminal-retention confirmation request under the node credential.
    pub async fn confirm_terminal_retention(&self, bytes: Vec<u8>) -> Result<Vec<u8>> {
        const MAX_BYTES: usize = 8192;
        ensure!(bytes.len() <= MAX_BYTES, "terminal retention request size");
        let _slot = self.control_slots.try_acquire()?;
        let response = self
            .profiled_post(&self.control, "terminal-retention")
            .body(bytes)
            .send()
            .await
            .map_err(|e| {
                anyhow::anyhow!("native endpoint transport failed: {}", e.without_url())
            })?;
        let status = response.status();
        if status != reqwest::StatusCode::OK {
            return Err(
                anyhow::Error::new(HttpStatus(status, None)).context(format!(
                    "native endpoint returned {status} (terminal retention)"
                )),
            );
        }
        ensure!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(';').next() == Some("application/json")),
            "terminal retention response must be JSON"
        );
        Ok(body(response, MAX_BYTES).await?.to_vec())
    }
    pub async fn artifact(
        &self,
        request: &ArtifactFetch,
        expected: &RetainedArtifact,
    ) -> Result<ArtifactChunk> {
        TransportDocument::ArtifactFetch(request.clone()).validate()?;
        self.scope(&request.binding)?;
        expected.validate()?;
        ensure!(
            expected.artifact == request.artifact,
            "expected artifact scope"
        );
        let _slot = self.bulk_slots.try_acquire()?;
        let response = fetch_retried(self.fetch_deadline_ns, || {
            send_json(self.profiled_post(&self.bulk, "artifact"), request, 16_384)
        })
        .await?;
        body_type(&response)?;
        let descriptor: RetainedArtifact = metadata(&response, "aq-artifact-retention")?;
        descriptor.validate()?;
        ensure!(
            serde_json::to_value(&descriptor)? == serde_json::to_value(expected)?,
            "artifact retention descriptor changed"
        );
        let offsets: Vec<_> = response
            .headers()
            .get_all("aq-artifact-offset")
            .iter()
            .collect();
        ensure!(
            offsets.len() == 1
                && offsets[0].to_str().ok().and_then(|v| v.parse::<u64>().ok())
                    == Some(request.offset)
                && descriptor.artifact == request.artifact,
            "artifact response correlation"
        );
        let bytes = body(response, request.length as usize).await?;
        ensure!(
            !bytes.is_empty()
                && request
                    .offset
                    .checked_add(bytes.len() as u64)
                    .is_some_and(|n| n <= descriptor.bytes),
            "artifact response range"
        );
        Ok(ArtifactChunk {
            descriptor,
            offset: request.offset,
            bytes: bytes.to_vec(),
        })
    }
    pub async fn material(
        &self,
        request: &MaterialFetch,
        expected: &MaterialLease,
    ) -> Result<PrivateMaterial> {
        TransportDocument::MaterialFetch(request.clone()).validate()?;
        self.scope(&request.binding)?;
        expected.validate()?;
        ensure!(
            expected.lease_id == request.lease_id && expected.binding == request.binding,
            "expected material scope"
        );
        let _slot = self.bulk_slots.try_acquire()?;
        // The material route only reads the admitted lease (no server write), so an overloaded
        // read is retried with the same request; each try is timed from its own send.
        let (sent, response) = fetch_retried(self.fetch_deadline_ns, || async move {
            Ok((
                boot_ns()?,
                send_json(self.profiled_post(&self.bulk, "material"), request, 16_384).await?,
            ))
        })
        .await?;
        body_type(&response)?;
        let delivery: MaterialDelivery = metadata(&response, "aq-material-delivery")?;
        ensure!(
            serde_json::to_value(&delivery.lease)? == serde_json::to_value(expected)?,
            "material lease changed"
        );
        let version = response.headers().get("aq-material-version");
        let login_version = version.and_then(|v| v.to_str().ok()?.parse().ok());
        let bytes = body(response, expected.material_bytes as usize).await?;
        let received_ns = boot_ns()?;
        let deadline = delivery.verify_received(&request.binding, &bytes, sent, received_ns)?;
        Ok(PrivateMaterial {
            delivery,
            retrieval_deadline_ns: deadline,
            operation_id: request.operation_id,
            sent_ns: sent,
            received_ns,
            login_version,
            bytes,
        })
    }
}
