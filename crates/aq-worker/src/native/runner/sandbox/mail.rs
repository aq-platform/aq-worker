//! Runner mail loop: poll and ack AQ mail under the delegated permit, and
//! deliver each `delivery_id` at most once, either to the agent's inbox or to
//! a qualified safe-boundary hook. The journal is the exactly-once fence; it
//! is written durably before every effect.
//!
//! Stages per delivery, each a create-new durable file in the journal:
//! - `received`: `{message_id, payload_digest, receipt_op}`; a replay must match.
//! - `receipt-acked`: the deferred `received_by_node` receipt was acked.
//! - `intent`: an injection is about to be attempted; never retried.
//! - `outcome`: `{disposition, ack_op}`; the final disposition.
//! - `acked`: the server receipt for the outcome was validated.
//!
//! Keystrokes are never typed at an unknown prompt: native delivery happens
//! only through `SafeBoundary`, and an uncertain injection is
//! `delivery_unknown`.
use super::auth::{RunnerHttp, RunnerRoute};
use anyhow::{Context as _, Result, ensure};
use aq_agent_client::mail;
use aq_session_protocol::SessionIdentity;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::{
    collections::BTreeSet,
    fs,
    os::unix::fs::DirBuilderExt,
    path::{Path, PathBuf},
};
use uuid::Uuid;

/// Envelopes requested per poll (server maximum).
pub const POLL_LIMIT: usize = 16;
const MAX_POLL_REQUEST: usize = 4096;
const MAX_POLL_RESPONSE: usize = 1024 * 1024;
const MAX_ACK_REQUEST: usize = 4096;
const MAX_ACK_RESPONSE: usize = 16 * 1024;

/// What a qualified boundary reports after an injection attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Injection {
    /// The harness accepted the message at a safe boundary.
    Handed,
    /// The outcome is uncertain; it is reported and never retried.
    Unknown,
}
/// A qualified adapter readiness/composer guard. H3 nudges use this hook.
pub trait SafeBoundary: Send {
    /// Whether the harness is at a safe boundary now. `false` defers delivery
    /// to a later replay with nothing injected.
    fn ready(&mut self) -> bool;
    /// Inject one delivery envelope (body included) at the safe boundary.
    fn inject(&mut self, delivery: &Value) -> Injection;
}
/// Where accepted mail goes for this attempt's harness.
pub enum Delivery<'a> {
    /// The agent reads mail with `aq-agent message inbox`.
    Inbox,
    /// The qualified adapter hands mail to the harness at a safe boundary.
    Native(&'a mut dyn SafeBoundary),
}
/// Whether the attempt still accepts input. A stopped or suspending attempt
/// rejects new deliveries as `stale`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AttemptInput {
    Accepting,
    Rejecting,
}

impl AttemptInput {
    pub(crate) fn for_host(running: bool, suspension: Option<&Path>) -> Self {
        let open = suspension.is_none_or(|dir| {
            !dir.is_dir()
                || aq_node_service::agent_checkpoint::InputGate::new(dir)
                    .and_then(|gate| gate.quiescing())
                    .is_ok_and(|quiescing| !quiescing)
        });
        if running && open {
            Self::Accepting
        } else {
            Self::Rejecting
        }
    }
}

#[derive(Serialize, Deserialize, PartialEq)]
struct Received {
    message_id: Uuid,
    payload_digest: String,
    receipt_op: Uuid,
}
#[derive(Serialize, Deserialize)]
struct Outcome {
    disposition: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    refusal: Option<SenderRefusal>,
    ack_op: Uuid,
}

/// A sender refusal is local to one delivery and survives runner restarts.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum SenderRefusal {
    UnknownSystemComponent,
    MalformedSender,
}
fn sender_refusal(sender: &Value) -> Option<SenderRefusal> {
    if mail::valid("MessageSender", sender) {
        None
    } else if sender["kind"] == "system"
        && sender.as_object().is_some_and(|o| o.len() == 2)
        && sender["component"].is_string()
    {
        Some(SenderRefusal::UnknownSystemComponent)
    } else {
        Some(SenderRefusal::MalformedSender)
    }
}

pub struct MailLoop {
    http: MailHttp,
    dir: PathBuf,
    identity: Value,
    attempt: Value,
}
enum MailHttp {
    Permit(RunnerHttp),
    Node(Box<crate::native::http::NativeClient>),
}
impl MailHttp {
    async fn post(
        &self,
        route: RunnerRoute,
        request: &Value,
        max_request: usize,
        max_response: usize,
    ) -> Result<Vec<u8>> {
        match self {
            Self::Permit(http) => {
                http.post_bounded(route, &http.binding(), request, max_request, max_response)
                    .await
            }
            Self::Node(http) => {
                http.mail_post(route, request, max_request, max_response)
                    .await
            }
        }
    }
}
impl MailLoop {
    /// Open (or resume) the journal for this execution's attempt.
    pub fn open(http: RunnerHttp, journal_dir: &Path) -> Result<Self> {
        Self::with_session(
            MailHttp::Permit(http.clone()),
            http.launch_binding().session,
            journal_dir,
        )
    }
    /// Node-owned attempts use the node transport; the server checks the live
    /// attempt's grant (including message.read). No agent credential is minted.
    pub fn for_node(
        http: crate::native::http::NativeClient,
        session: SessionIdentity,
        journal_dir: &Path,
    ) -> Result<Self> {
        Self::with_session(MailHttp::Node(Box::new(http)), session, journal_dir)
    }
    fn with_session(http: MailHttp, session: SessionIdentity, journal_dir: &Path) -> Result<Self> {
        let SessionIdentity::Remote {
            node_id,
            boot_id,
            attempt_id,
            assignment_generation,
            session_id,
        } = session
        else {
            anyhow::bail!("runner mail requires a remote session");
        };
        fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(journal_dir)?;
        // Persist the journal directory entry as well as each stage file.
        fs::File::open(journal_dir.parent().context("mail journal parent")?)?.sync_all()?;
        Ok(Self {
            http,
            dir: journal_dir.to_owned(),
            identity: json!({"node_id":node_id,"boot_id":boot_id}),
            attempt: json!({"attempt_id":attempt_id,"session_id":session_id,
                "generation":assignment_generation}),
        })
    }
    /// Drive inbox delivery beside the execution owner, never blocking permit
    /// renewal or stop. Current exec/docker adapters have no qualified atomic
    /// composer hook, so they use this inbox fallback rather than terminal input.
    /// Re-evaluate input after the held poll returns so a stop
    /// or suspension during HTTP cannot admit new mail. The server inbox keeps
    /// the body readable through the attempt's existing agent channel.
    pub async fn run_inbox(&mut self, mut input: impl FnMut() -> AttemptInput) {
        let mut delay = std::time::Duration::from_secs(1);
        loop {
            let result = tokio::time::timeout(
                std::time::Duration::from_secs(5),
                self.poll_with_input(&mut input, &mut Delivery::Inbox),
            )
            .await;
            if matches!(result, Ok(Ok(_))) {
                delay = std::time::Duration::from_secs(1);
            } else {
                tracing::debug!("attempt mail unavailable; retrying after backoff");
                delay = (delay * 2).min(std::time::Duration::from_secs(30));
            }
            tokio::time::sleep(delay).await;
        }
    }
    /// Best-effort final rejection, bounded independently of physical stop.
    pub async fn reject_pending(&mut self) {
        let _ = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            self.poll_once(AttemptInput::Rejecting, Delivery::Inbox),
        )
        .await;
    }
    fn path(&self, id: Uuid, stage: &str) -> PathBuf {
        self.dir.join(format!("{id}.{stage}.json"))
    }
    fn has(&self, id: Uuid, stage: &str) -> bool {
        self.path(id, stage).exists()
    }
    fn write(&self, id: Uuid, stage: &str, value: &impl Serialize) -> Result<()> {
        aq_session_host::durable_new(&self.path(id, stage), &serde_json::to_vec(value)?)
    }
    fn read<T: for<'de> Deserialize<'de>>(&self, id: Uuid, stage: &str) -> Result<T> {
        Ok(serde_json::from_slice(&fs::read(self.path(id, stage))?)?)
    }
    /// Journal the receipt of a delivery, or require a replay to match it.
    fn receive(&self, id: Uuid, message_id: Uuid, digest: &str) -> Result<()> {
        if self.has(id, "received") {
            let known: Received = self.read(id, "received")?;
            ensure!(
                known.message_id == message_id && known.payload_digest == digest,
                "mail delivery {id} replayed with a different message"
            );
            return Ok(());
        }
        self.write(
            id,
            "received",
            &Received {
                message_id,
                payload_digest: digest.to_owned(),
                receipt_op: Uuid::new_v4(),
            },
        )
    }
    /// Durably record that an injection of `delivery_id` is being attempted.
    /// After this, the delivery is never injected again.
    pub fn record_intent(&self, delivery_id: Uuid, message_id: Uuid, digest: &str) -> Result<()> {
        self.receive(delivery_id, message_id, digest)?;
        self.write(delivery_id, "intent", &json!({"message_id":message_id}))
    }
    fn decide(&self, id: Uuid, disposition: &str, refusal: Option<SenderRefusal>) -> Result<()> {
        self.write(
            id,
            "outcome",
            &Outcome {
                disposition: disposition.to_owned(),
                refusal,
                ack_op: Uuid::new_v4(),
            },
        )
    }
    async fn ack(&self, id: Uuid, operation_id: Uuid, disposition: &str) -> Result<()> {
        let request = json!({"operation_id":operation_id,"identity":self.identity,
            "attempt":self.attempt,"delivery_id":id,"disposition":disposition});
        ensure!(
            mail::valid("MessageNodeAck", &request),
            "mail ack contract refused"
        );
        let bytes = self
            .http
            .post(
                RunnerRoute::MailAck,
                &request,
                MAX_ACK_REQUEST,
                MAX_ACK_RESPONSE,
            )
            .await?;
        let receipt: Value = serde_json::from_slice(&bytes).context("mail ack receipt")?;
        ensure!(
            mail::valid("MessageNodeAckReceipt", &receipt)
                && receipt["operation_id"] == json!(operation_id)
                && receipt["delivery_id"] == json!(id)
                && receipt["attempt"] == self.attempt
                && receipt["disposition"] == disposition,
            "mail ack receipt does not match the ack"
        );
        Ok(())
    }
    /// One poll pass. Returns the `(delivery_id, disposition)` pairs acked.
    pub async fn poll_once(
        &mut self,
        input: AttemptInput,
        mut delivery: Delivery<'_>,
    ) -> Result<Vec<(Uuid, &'static str)>> {
        self.poll_with_input(|| input, &mut delivery).await
    }
    async fn poll_with_input(
        &mut self,
        mut input: impl FnMut() -> AttemptInput,
        delivery: &mut Delivery<'_>,
    ) -> Result<Vec<(Uuid, &'static str)>> {
        let deliveries = self.poll().await?;
        let mut acked = vec![];
        for item in self.receive_batch(&deliveries)? {
            if let Some(disposition) = self.handle(&item, input(), delivery).await? {
                acked.push((item.id, disposition));
            }
        }
        Ok(acked)
    }
    async fn poll(&self) -> Result<Vec<Value>> {
        let request = json!({"identity":self.identity,"attempt":self.attempt,"limit":POLL_LIMIT});
        ensure!(
            mail::valid("MessageNodePoll", &request),
            "mail poll contract refused"
        );
        let bytes = self
            .http
            .post(
                RunnerRoute::MailPoll,
                &request,
                MAX_POLL_REQUEST,
                MAX_POLL_RESPONSE,
            )
            .await?;
        let batch: Value = serde_json::from_slice(&bytes).context("mail poll batch")?;
        let deliveries = batch["deliveries"].as_array().cloned().unwrap_or_default();
        // Validate all envelope fields strictly, but classify sender failures per
        // delivery below. A malformed sender must not poison unrelated mail.
        let mut envelope = batch.clone();
        if let Some(items) = envelope.get_mut("deliveries").and_then(Value::as_array_mut) {
            for item in items {
                if let Some(object) = item.as_object_mut() {
                    object.insert(
                        "sender".to_owned(),
                        json!({"kind":"owner","user_id":Uuid::from_u128(1)}),
                    );
                }
            }
        }
        ensure!(
            mail::valid("MessageNodeBatch", &envelope)
                && batch["attempt"] == self.attempt
                && deliveries.len() <= POLL_LIMIT,
            "mail poll batch refused"
        );
        Ok(deliveries)
    }
    fn receive_batch<'a>(&self, deliveries: &'a [Value]) -> Result<Vec<Item<'a>>> {
        // Journal (or match) every receipt before any effect in this batch.
        let mut seen = BTreeSet::new();
        let mut items = vec![];
        for d in deliveries {
            let id: Uuid = serde_json::from_value(d["delivery_id"].clone())?;
            let message_id: Uuid = serde_json::from_value(d["message_id"].clone())?;
            ensure!(seen.insert(id), "mail batch repeats delivery {id}");
            self.receive(
                id,
                message_id,
                d["payload_digest"].as_str().unwrap_or_default(),
            )?;
            items.push(Item {
                id,
                message_id,
                delivery: d,
            });
        }
        Ok(items)
    }
    async fn handle(
        &self,
        item: &Item<'_>,
        input: AttemptInput,
        delivery: &mut Delivery<'_>,
    ) -> Result<Option<&'static str>> {
        let id = item.id;
        if self.has(id, "acked") {
            return Ok(None);
        }
        if !self.has(id, "outcome") {
            let refusal = sender_refusal(&item.delivery["sender"]);
            let receipt = if refusal.is_none()
                && input == AttemptInput::Accepting
                && matches!(delivery, Delivery::Native(_))
            {
                self.ack_deferred(id).await?
            } else {
                None
            };
            // The published node ack contract has no `refused` disposition.
            // `stale` is its terminal non-delivery receipt; keep the typed
            // refusal in the journal rather than inventing a wire value.
            let disposition = if refusal.is_some() {
                "stale"
            } else {
                let Some(disposition) = self.attempt_delivery(item, input, delivery)? else {
                    return Ok(receipt);
                };
                disposition
            };
            self.decide(id, disposition, refusal)?;
        }
        let outcome: Outcome = self.read(id, "outcome")?;
        let disposition = disposition(&outcome.disposition)?;
        self.ack(id, outcome.ack_op, disposition).await?;
        self.write(id, "acked", &json!({"disposition":disposition}))?;
        Ok(Some(disposition))
    }
    fn attempt_delivery(
        &self,
        item: &Item<'_>,
        input: AttemptInput,
        delivery: &mut Delivery<'_>,
    ) -> Result<Option<&'static str>> {
        if self.has(item.id, "intent") {
            return Ok(Some("delivery_unknown"));
        }
        if input == AttemptInput::Rejecting {
            return Ok(Some("stale"));
        }
        let Delivery::Native(boundary) = delivery else {
            return Ok(Some("received_by_node"));
        };
        if !boundary.ready() {
            return Ok(None);
        }
        let digest = item.delivery["payload_digest"].as_str().unwrap_or_default();
        self.record_intent(item.id, item.message_id, digest)?;
        Ok(Some(match boundary.inject(item.delivery) {
            Injection::Handed => "handed_to_harness",
            Injection::Unknown => "delivery_unknown",
        }))
    }
    async fn ack_deferred(&self, id: Uuid) -> Result<Option<&'static str>> {
        // Acknowledge receipt once; injection may still happen on a later replay.
        if self.has(id, "receipt-acked") {
            return Ok(None);
        }
        let received: Received = self.read(id, "received")?;
        self.ack(id, received.receipt_op, "received_by_node")
            .await?;
        self.write(id, "receipt-acked", &json!({}))?;
        Ok(Some("received_by_node"))
    }
}
struct Item<'a> {
    id: Uuid,
    message_id: Uuid,
    delivery: &'a Value,
}
fn disposition(value: &str) -> Result<&'static str> {
    [
        "received_by_node",
        "handed_to_harness",
        "delivery_unknown",
        "stale",
    ]
    .into_iter()
    .find(|d| *d == value)
    .context("journaled mail disposition")
}
