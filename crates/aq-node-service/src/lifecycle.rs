//! Authenticated worker lifecycle transport. Mutations are sent once per call;
//! their durable owners decide whether to replay the exact request.
use anyhow::{Context, Result, anyhow, bail, ensure};
use aq_lifecycle_protocol::{
    ArtifactRef, Binding, ContinuationRef, Digest, EffectsObservation, MAX_EVENT_BYTES, Message,
    Packet, Receipt, RetentionReceipt, Validate, canonical_digest,
};
use reqwest::{Method, StatusCode, header};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::time::Duration;
use uuid::Uuid;

pub const DIRECTIVES_PATH: &str = "/v1/worker/lifecycle/directives";
pub const PACKETS_PATH: &str = "/v1/worker/lifecycle/packets";
pub const CONTINUATION_LOOKUP_PATH: &str = "/v1/worker/lifecycle/continuation/lookup";
pub const CONTINUATION_ACKNOWLEDGMENT_PATH: &str =
    "/v1/worker/lifecycle/continuation/acknowledgment";
/// Receipts and directives are small; anything larger is refused unread.
const MAX_RESPONSE_BYTES: usize = 4 * MAX_EVENT_BYTES;

/// Pending directives for one attempt, mirroring the server's response shape.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Directives {
    pub suspend: Option<Packet>,
    pub disk_release: Option<ArtifactRef>,
    pub continuation: Option<Packet>,
}
impl Directives {
    /// Every packet is sealed and of the class its slot names.
    fn validate(&self) -> Result<()> {
        validate_slot(&self.suspend, "suspend", |m| {
            matches!(m, Message::Suspend(_))
        })?;
        validate_slot(&self.continuation, "continuation", |m| {
            matches!(m, Message::Continuation(_))
        })?;
        if let Some(a) = &self.disk_release {
            aq_lifecycle_protocol::artifact(a)
                .map_err(|e| anyhow!("disk release directive: {e}"))?;
        }
        Ok(())
    }
}

fn validate_slot(packet: &Option<Packet>, slot: &str, accepts: fn(&Message) -> bool) -> Result<()> {
    let Some(packet) = packet else { return Ok(()) };
    packet
        .validate()
        .map_err(|e| anyhow!("{slot} directive: {e}"))?;
    if !accepts(&packet.body.message) {
        bail!("{slot} slot holds a non-{slot} packet");
    }
    Ok(())
}

/// A non-success status from a lifecycle route. The body is not kept: it is
/// never authority and must not reach logs.
#[derive(Debug)]
pub struct LifecycleStatus(pub StatusCode);
impl std::fmt::Display for LifecycleStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "lifecycle route returned {}", self.0)
    }
}
impl std::error::Error for LifecycleStatus {}

/// A lifecycle exchange whose response never arrived: AQ may or may not have
/// applied it. Retry with identical identifiers and bytes.
#[derive(Debug)]
pub struct LifecycleUnconfirmed;
impl std::fmt::Display for LifecycleUnconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("lifecycle exchange unconfirmed")
    }
}
impl std::error::Error for LifecycleUnconfirmed {}

#[derive(Clone)]
pub struct LifecycleClient {
    client: reqwest::Client,
    base: String,
}

#[derive(PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct InputFence {
    binding: Binding,
    continuation: ContinuationRef,
    checkpoint_digest: Digest,
}

#[derive(Serialize)]
struct EffectsRequest {
    fence: InputFence,
    operation_ids: Vec<Uuid>,
}

impl Validate for EffectsRequest {
    fn validate(&self) -> Result<(), aq_lifecycle_protocol::ContractError> {
        self.fence.binding.validate()?;
        self.fence.continuation.validate()?;
        aq_lifecycle_protocol::unique_ids(&self.operation_ids, aq_lifecycle_protocol::MAX_REFS)
    }
}

/// `continuation_identity`: the field is required, its value may be null.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinuationIdentity {
    #[serde(deserialize_with = "Option::deserialize")]
    continuation_id: Option<Uuid>,
}

/// `acknowledgment_query`: the attachment's exact continuation and successor.
#[derive(Serialize)]
struct AcknowledgmentQuery<'a> {
    continuation: &'a ContinuationRef,
    successor: &'a Binding,
}

/// `continuation_acknowledgment`: the field is required, its value may be null.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ContinuationAcknowledgment {
    #[serde(deserialize_with = "Option::deserialize")]
    acknowledgment_receipt: Option<ArtifactRef>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct EffectsResponse {
    fence: InputFence,
    observation: EffectsObservation,
}

impl LifecycleClient {
    pub fn new(base: &str, credential: &str, access: Option<(&str, &str)>) -> Result<Self> {
        let base = crate::checked_origin(base)?;
        let mut headers = header::HeaderMap::new();
        let mut sensitive = |name, value: &str| -> Result<()> {
            let mut header = header::HeaderValue::from_str(value)
                .map_err(|_| anyhow!("invalid lifecycle authentication header"))?;
            header.set_sensitive(true);
            headers.insert(name, header);
            Ok(())
        };
        ensure!(!credential.is_empty(), "missing lifecycle credential");
        sensitive(header::AUTHORIZATION, &format!("Bearer {credential}"))?;
        if let Some((id, secret)) = access {
            sensitive(header::HeaderName::from_static("cf-access-client-id"), id)?;
            sensitive(
                header::HeaderName::from_static("cf-access-client-secret"),
                secret,
            )?;
        }
        headers.insert("x-aq-request", header::HeaderValue::from_static("1"));
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(22))
            .default_headers(headers)
            .build()?;
        Ok(Self {
            client,
            base: base.as_str().trim_end_matches('/').to_owned(),
        })
    }

    pub async fn directives(&self, attempt_id: Uuid) -> Result<Directives> {
        let request = self
            .at(Method::GET, DIRECTIVES_PATH)
            .query(&[("attempt_id", attempt_id)]);
        let directives: Directives = decode(request).await.context("read lifecycle directives")?;
        directives.validate()?;
        Ok(directives)
    }

    pub async fn send(&self, packet: &Packet) -> Result<Receipt> {
        packet.validate()?;
        let receipt: Receipt = self.post(PACKETS_PATH, packet).await?;
        receipt.validate_against(packet)?;
        Ok(receipt)
    }

    /// Reconcile the entire pending set from the immutable checkpoint.
    pub async fn effects(
        &self,
        checkpoint: &aq_lifecycle_protocol::Checkpoint,
    ) -> Result<EffectsObservation> {
        checkpoint.validate()?;
        let aq_lifecycle_protocol::CheckpointClaim::Supplied { summary, .. } = &checkpoint.claim
        else {
            bail!("effects require a supplied checkpoint");
        };
        let mut operation_ids = summary.pending_operation_ids.clone();
        operation_ids.sort_unstable();
        let request = EffectsRequest {
            fence: InputFence {
                binding: checkpoint.binding.clone(),
                continuation: checkpoint.continuation.clone(),
                checkpoint_digest: canonical_digest(checkpoint)?,
            },
            operation_ids,
        };
        let response: EffectsResponse = self.post("/v1/worker/lifecycle/effects", &request).await?;
        ensure!(
            response.fence == request.fence,
            "effects response fence mismatch"
        );
        response.observation.validate()?;
        match &response.observation {
            EffectsObservation::Pending { operation_ids } => ensure!(
                !operation_ids.is_empty()
                    && operation_ids
                        .iter()
                        .all(|id| request.operation_ids.contains(id)),
                "effects response contains operations outside the fence"
            ),
            EffectsObservation::Reconciled { receipt } => ensure!(
                receipt.digest == canonical_digest(&request)?,
                "effects receipt digest mismatch"
            ),
        }
        Ok(response.observation)
    }

    /// Discover the continuation AQ handed to this admitted native successor
    /// (worker-lifecycle/v1 "Discover an admitted successor before attachment").
    /// `None` is the server's explicit `null`: an ordinary admitted launch.
    pub async fn lookup(
        &self,
        successor: &Binding,
        fresh_offer_digest: &Digest,
    ) -> Result<Option<Uuid>> {
        successor.validate()?;
        let identity: ContinuationIdentity = self
            .post(
                CONTINUATION_LOOKUP_PATH,
                &serde_json::json!({
                    "successor": successor,
                    "fresh_offer_digest": fresh_offer_digest,
                }),
            )
            .await?;
        ensure!(
            identity.continuation_id != Some(Uuid::nil()),
            "continuation lookup returned a nil continuation ID"
        );
        Ok(identity.continuation_id)
    }

    /// Attach only using the continuation ID published for this native successor.
    pub async fn attach(
        &self,
        continuation_id: Uuid,
        successor: &Binding,
        fresh_offer_digest: &Digest,
    ) -> Result<Packet> {
        successor.validate()?;
        ensure!(!continuation_id.is_nil(), "missing continuation ID");
        let packet: Packet = self
            .post(
                "/v1/worker/lifecycle/continuation",
                &serde_json::json!({
                    "continuation_id": continuation_id,
                    "successor": successor,
                    "fresh_offer_digest": fresh_offer_digest,
                }),
            )
            .await?;
        packet.validate()?;
        ensure!(
            matches!(&packet.body.message, Message::Continuation(attachment)
                if attachment.continuation.continuation_id == continuation_id
                    && &attachment.successor == successor
                    && &attachment.fresh_offer_digest == fresh_offer_digest),
            "continuation response does not match the admitted successor"
        );
        Ok(packet)
    }

    /// AQ's receipt for the successor agent's acknowledgment of the continuation
    /// attached to `successor` (worker-lifecycle/v1 "Read the agent
    /// acknowledgment receipt"). `None` is the server's explicit `null`: the
    /// agent has not acknowledged yet, so read again later. The read changes
    /// nothing; a refusal (403, 404, 409) never carries a receipt.
    pub async fn acknowledgment(
        &self,
        continuation: &ContinuationRef,
        successor: &Binding,
    ) -> Result<Option<ArtifactRef>> {
        continuation.validate()?;
        successor.validate()?;
        let response: ContinuationAcknowledgment = self
            .post(
                CONTINUATION_ACKNOWLEDGMENT_PATH,
                &AcknowledgmentQuery {
                    continuation,
                    successor,
                },
            )
            .await?;
        if let Some(receipt) = &response.acknowledgment_receipt {
            aq_lifecycle_protocol::artifact(receipt)
                .map_err(|e| anyhow!("acknowledgment receipt: {e}"))?;
        }
        Ok(response.acknowledgment_receipt)
    }

    /// Read by receipt UUID and verify every range before exposing any bytes.
    pub async fn fetch_retained(
        &self,
        reader: &Binding,
        receipt: &RetentionReceipt,
        max_bytes: u64,
    ) -> Result<Vec<u8>> {
        reader.validate()?;
        receipt.validate()?;
        ensure!(
            receipt.bytes <= max_bytes,
            "retained artifact exceeds bound"
        );
        let path = format!("/v1/execution/artifacts/retained/{}", receipt.receipt_id);
        let mut bytes = Vec::new();
        while (bytes.len() as u64) < receipt.bytes {
            let offset = bytes.len() as u64;
            let limit = (receipt.bytes - offset).min(256 * 1024);
            let request = self.at(Method::GET, &path).query(&[
                ("attempt_id", reader.attempt_id.to_string()),
                ("offset", offset.to_string()),
                ("limit", limit.to_string()),
            ]);
            let response = send(request).await.context("fetch retained artifact")?;
            ensure!(
                response.status() == StatusCode::OK
                    && response
                        .headers()
                        .get(header::CONTENT_TYPE)
                        .is_some_and(|v| v == "application/octet-stream")
                    && response
                        .headers()
                        .get(header::CACHE_CONTROL)
                        .is_some_and(|v| v == "no-store")
                    && number(&response, "x-aq-artifact-bytes") == Some(receipt.bytes)
                    && number(&response, "x-aq-artifact-offset") == Some(offset),
                "retained artifact range headers mismatch"
            );
            let chunk = crate::native_transport::body(response, limit as usize).await?;
            ensure!(
                chunk.len() == limit as usize,
                "retained artifact range truncated"
            );
            bytes.extend_from_slice(&chunk);
        }
        ensure!(
            Digest::of(&bytes) == receipt.artifact.digest,
            "retained artifact digest mismatch"
        );
        Ok(bytes)
    }

    fn at(&self, method: Method, path: &str) -> reqwest::RequestBuilder {
        self.client.request(method, format!("{}{path}", self.base))
    }

    async fn post<T: DeserializeOwned>(&self, path: &str, value: &impl Serialize) -> Result<T> {
        let body = serde_json::to_vec(value)?;
        ensure!(
            body.len() <= MAX_EVENT_BYTES,
            "lifecycle request exceeds bound"
        );
        let request = self
            .at(Method::POST, path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(body);
        decode(request)
            .await
            .with_context(|| format!("POST {path}"))
    }
}

fn number(response: &reqwest::Response, name: &str) -> Option<u64> {
    let mut values = response.headers().get_all(name).iter();
    let value = values.next()?.to_str().ok()?.parse().ok()?;
    values.next().is_none().then_some(value)
}

async fn decode<T: DeserializeOwned>(request: reqwest::RequestBuilder) -> Result<T> {
    let body = crate::native_transport::body(send(request).await?, MAX_RESPONSE_BYTES).await?;
    serde_json::from_slice(&body).map_err(|_| anyhow!("invalid lifecycle response"))
}

async fn send(request: reqwest::RequestBuilder) -> Result<reqwest::Response> {
    let response = request
        .send()
        .await
        .map_err(|_| anyhow::Error::new(LifecycleUnconfirmed))?;
    if !response.status().is_success() {
        return Err(LifecycleStatus(response.status()).into());
    }
    Ok(response)
}
