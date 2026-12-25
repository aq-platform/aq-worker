//! The node's authenticated link to aq-server (bearer, optional Cloudflare Access).
use crate::enrollment_file::EnrollmentFile;
use anyhow::{Context, Result, bail, ensure};
use aq_protocol::{ControlResponse, HandoffNotice, SlotsRequest, SlotsResponse, valid_machine_key};
use reqwest::header;
use serde::{Serialize, de::DeserializeOwned};
use std::time::Duration;
use zeroize::Zeroizing;

pub type TerminalStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub struct ServerLink {
    origin: url::Url,
    credential: Zeroizing<String>,
    access: Option<(String, Zeroizing<String>)>,
    http: reqwest::Client,
    control_schema: std::sync::atomic::AtomicU32,
    /// Spec 0022: the bundle report the next control request carries at
    /// `NODE_HARNESSES_SCHEMA_VERSION` (never at an older schema).
    harness_report: std::sync::Mutex<Vec<aq_protocol::HarnessBundleStatus>>,
    server_build: std::sync::Mutex<Option<String>>,
}
/// Names the server's build on the control reply. A header, since the reply's schema refuses
/// unknown fields.
const SERVER_BUILD_HEADER: &str = "x-aq-server-build";
/// Work of a finished attempt that never reached its task branch, kept on this node: `commit`
/// under `reference` in the node repository, or (both absent) only in the slot's archive.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct KeptPushReport {
    pub schema_version: u32,
    pub attempt_id: uuid::Uuid,
    pub reference: Option<String>,
    pub commit: Option<String>,
    pub reason: String,
}
/// The control schema a worker asks with first: with provider records it asks for the desired
/// harness set, and steps down to the older schemas when the server does not know it.
pub const FIRST_CONTROL_SCHEMA: u32 = if cfg!(feature = "provider_records") {
    aq_protocol::NODE_HARNESSES_SCHEMA_VERSION
} else {
    aq_protocol::NODE_SLOTS_SCHEMA_VERSION
};
/// The error of a non-2xx response; callers find it with `e.downcast_ref::<LinkError>()`.
#[derive(Debug, thiserror::Error)]
#[error("server answered {status}{}", code.as_deref().map(|c| format!(" ({c})")).unwrap_or_default())]
pub struct LinkError {
    pub status: u16,
    pub code: Option<String>,
}
#[derive(Debug, thiserror::Error)]
#[error("older machine schema does not recognize slot_availability")]
pub struct UnknownSlotAvailability;

#[derive(Debug, thiserror::Error)]
#[error("server does not accept recovery incidents")]
pub struct UnknownRecoveryIncidents;
impl LinkError {
    /// AQ itself refused the credential: 401 or 403 in AQ's own error schema.
    pub fn revoked(&self) -> bool {
        matches!(self.status, 401 | 403) && self.code.is_some()
    }
    /// A redirect, or a 401/403 without AQ's schema: an edge in front of AQ (Cloudflare
    /// Access) refused the request. That is a misconfigured Access token, never a revoke.
    pub fn edge_refused(&self) -> bool {
        (300..400).contains(&self.status)
            || (matches!(self.status, 401 | 403) && self.code.is_none())
    }
}
/// The node's server-origin rule: https to any host, plain http only to 127.0.0.1 or ::1;
/// no userinfo, query, fragment or path.
pub fn checked_origin(origin: &str) -> Result<url::Url> {
    let origin = url::Url::parse(origin).map_err(|_| anyhow::anyhow!("invalid server origin"))?;
    ensure!(
        secure_transport(&origin),
        "the server origin must be https (plain http only to 127.0.0.1 or ::1)"
    );
    ensure!(
        origin.host_str().is_some()
            && origin.username().is_empty()
            && origin.password().is_none()
            && origin.path() == "/"
            && origin.query().is_none()
            && origin.fragment().is_none(),
        "the server origin must be a bare scheme://host[:port]"
    );
    Ok(origin)
}
fn secure_transport(origin: &url::Url) -> bool {
    let local = match origin.host() {
        Some(url::Host::Ipv4(ip)) => ip == std::net::Ipv4Addr::LOCALHOST,
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    };
    origin.scheme() == "https" || (origin.scheme() == "http" && local)
}

impl ServerLink {
    /// A bounded, original-node WebSocket. Never follows a redirect or exposes credentials to a sandbox.
    pub async fn terminal_stream(&self, id: uuid::Uuid) -> Result<TerminalStream> {
        self.terminal_stream_path(&format!("/v1/worker/manual-agents/{id}/terminal-stream"))
            .await
    }
    /// The live terminal of a queued attempt this node runs.
    pub async fn attempt_terminal_stream(&self, id: uuid::Uuid) -> Result<TerminalStream> {
        self.attempt_terminal_stream_with_tui(id, false).await
    }
    /// Advertise the native keyboard only on this authenticated attachment.
    pub async fn attempt_terminal_stream_with_tui(
        &self,
        id: uuid::Uuid,
        antigravity_tui: bool,
    ) -> Result<TerminalStream> {
        let mode = if antigravity_tui {
            "?antigravity_tui=1"
        } else {
            ""
        };
        self.terminal_stream_path(&format!(
            "/v1/worker/attempt-terminals/{id}/terminal-stream{mode}"
        ))
        .await
    }
    pub async fn host_terminal_stream(&self, id: uuid::Uuid) -> Result<TerminalStream> {
        self.terminal_stream_path(&format!("/v1/worker/host-terminals/{id}/terminal-stream"))
            .await
    }
    pub async fn host_terminal_poll(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.post("/v1/worker/host-terminals", body).await
    }
    async fn terminal_stream_path(&self, path: &str) -> Result<TerminalStream> {
        use tokio_tungstenite::tungstenite::client::IntoClientRequest;
        let mut url = self.origin.join(path)?;
        let scheme = if url.scheme() == "https" { "wss" } else { "ws" };
        url.set_scheme(scheme)
            .map_err(|_| anyhow::anyhow!("invalid stream origin"))?;
        let mut request = url
            .as_str()
            .into_client_request()
            .map_err(|_| anyhow::anyhow!("invalid terminal stream request"))?;
        let mut bearer = header::HeaderValue::from_str(&format!("Bearer {}", &*self.credential))
            .map_err(|_| anyhow::anyhow!("invalid node credential"))?;
        bearer.set_sensitive(true);
        request.headers_mut().insert(header::AUTHORIZATION, bearer);
        if let Some((id, secret)) = &self.access {
            let mut value = header::HeaderValue::from_str(secret)
                .map_err(|_| anyhow::anyhow!("invalid Access secret"))?;
            value.set_sensitive(true);
            request
                .headers_mut()
                .insert("cf-access-client-id", header::HeaderValue::from_str(id)?);
            request
                .headers_mut()
                .insert("cf-access-client-secret", value);
        }
        let config = tokio_tungstenite::tungstenite::protocol::WebSocketConfig::default()
            .max_message_size(Some(131072))
            .max_frame_size(Some(131072));
        tokio::time::timeout(
            Duration::from_secs(10),
            tokio_tungstenite::connect_async_with_config(request, Some(config), false),
        )
        .await
        .map_err(|_| anyhow::anyhow!("terminal stream handshake timed out"))?
        .map(|(socket, _)| socket)
        .map_err(|_| anyhow::anyhow!("terminal stream handshake refused"))
    }
    pub async fn manual_poll(&self, body: &serde_json::Value) -> Result<serde_json::Value> {
        self.post("/v1/worker/manual-agents", body).await
    }
    pub async fn manual_conversation(
        &self,
        id: uuid::Uuid,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.post(&format!("/v1/worker/manual-agents/{id}/conversation"), body)
            .await
    }
    pub async fn attempt_conversation(
        &self,
        attempt: uuid::Uuid,
        body: &serde_json::Value,
    ) -> Result<serde_json::Value> {
        self.post(&format!("/v1/worker/attempts/{attempt}/conversation"), body)
            .await
    }
    /// Refuses an origin outside `checked_origin`'s rule and an empty or non-ASCII credential.
    pub fn new(origin: &str, credential: &str, access: Option<(&str, &str)>) -> Result<Self> {
        let origin = checked_origin(origin)?;
        ensure!(
            !credential.is_empty() && credential.bytes().all(|b| b.is_ascii_graphic()),
            "invalid node credential"
        );
        let http = crate::transport_health::tune(reqwest::Client::builder())
            .timeout(Duration::from_secs(10))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .context("build HTTP client")?;
        Ok(Self {
            origin,
            credential: Zeroizing::new(credential.to_owned()),
            access: access.map(|(id, secret)| (id.to_owned(), Zeroizing::new(secret.to_owned()))),
            http,
            control_schema: std::sync::atomic::AtomicU32::new(FIRST_CONTROL_SCHEMA),
            harness_report: Default::default(),
            server_build: Default::default(),
        })
    }
    pub fn from_enrollment(file: &EnrollmentFile) -> Result<Self> {
        let access = match (&file.cf_client_id, &file.cf_client_secret) {
            (Some(id), Some(secret)) => Some((id.as_str(), secret.as_str())),
            (None, None) => None,
            _ => bail!("Access client id and secret must both be set"),
        };
        Self::new(&file.server_url, &file.credential, access)
    }
    pub async fn slots(&self, req: &SlotsRequest) -> Result<SlotsResponse> {
        self.post("/v1/worker/slots", req).await
    }
    pub async fn control(&self) -> Result<ControlResponse> {
        use std::sync::atomic::Ordering;
        let version = self.control_schema.load(Ordering::SeqCst);
        let report = self.harness_report.lock().unwrap().clone();
        let (reply, version) = negotiate_control(version, |schema| {
            let request = aq_protocol::ControlRequest {
                schema_version: schema,
                harnesses: if schema == aq_protocol::NODE_HARNESSES_SCHEMA_VERSION {
                    report.clone()
                } else {
                    vec![]
                },
            };
            async move { self.post("/v1/worker/control", &request).await }
        })
        .await?;
        self.control_schema.store(version, Ordering::SeqCst);
        Ok(reply)
    }
    /// The bundle report the next control request carries (spec 0022).
    pub fn set_harness_report(&self, report: Vec<aq_protocol::HarnessBundleStatus>) {
        *self.harness_report.lock().unwrap() = report;
    }
    /// Declines an attempt this node holds and will not launch. The reply's `changed` is false
    /// for a repeat; 403, 404 and 409 come back as a `LinkError`.
    pub async fn decline(&self, decline: &aq_protocol::WorkerDecline) -> Result<serde_json::Value> {
        self.post("/v2/worker/launch-failure", decline).await
    }
    /// Reports a commit kept on this node instead of pushed. The server shows it on the task;
    /// a repeat changes nothing.
    pub async fn kept_push(&self, report: &KeptPushReport) -> Result<()> {
        self.post::<_, serde_json::Value>("/v1/worker/kept-pushes", report)
            .await
            .map(drop)
    }
    /// The server build the last control reply named (`x-aq-server-build`), once one did.
    pub fn server_build(&self) -> Option<String> {
        self.server_build.lock().unwrap().clone()
    }
    pub async fn handoff(&self, notice: &HandoffNotice) -> Result<()> {
        self.post::<_, serde_json::Value>("/v1/worker/handoffs", notice)
            .await
            .map(drop)
    }
    /// Sends the exact stored terminal retention request under the node credential.
    pub async fn confirm_terminal_retention(&self, bytes: Vec<u8>) -> Result<Vec<u8>> {
        self.bounded_json(
            "/v1/worker/profiled/terminal-retention",
            bytes,
            8192,
            "terminal retention",
        )
        .await
    }
    async fn bounded_json(
        &self,
        path: &str,
        bytes: Vec<u8>,
        limit: usize,
        operation: &str,
    ) -> Result<Vec<u8>> {
        ensure!(bytes.len() <= limit, "{operation} request size");
        let response = self.send(path, "application/json", bytes).await?;
        Self::bounded_reply(response, limit, operation).await
    }
    async fn bounded_reply(
        response: reqwest::Response,
        limit: usize,
        operation: &str,
    ) -> Result<Vec<u8>> {
        let status = response.status();
        if status != reqwest::StatusCode::OK {
            return Err(LinkError {
                status: status.as_u16(),
                code: None,
            }
            .into());
        }
        ensure!(
            response
                .headers()
                .get(header::CONTENT_TYPE)
                .and_then(|v| v.to_str().ok())
                .is_some_and(|v| v.split(';').next() == Some("application/json")),
            "{operation} response must be JSON"
        );
        Ok(crate::native_transport::body(response, limit)
            .await?
            .to_vec())
    }
    /// The authenticated node can only ask about its own current registration.
    /// Older servers expose only POST and have no candidate for the daemon.
    pub async fn lost_candidate(&self, boot: uuid::Uuid) -> Result<Option<Vec<u8>>> {
        let path = format!("/v1/worker/lost-attempts?boot_id={boot}");
        let request = self.authenticated(self.http.get(self.origin.join(path.as_str())?))?;
        let response = request.send().await.map_err(|e| e.without_url())?;
        if matches!(response.status().as_u16(), 404 | 405) {
            return Ok(None);
        }
        Self::bounded_reply(response, 16_384, "lost attempt")
            .await
            .map(Some)
    }
    /// A journal-less release must revalidate the same registration on the server.
    pub async fn release_candidate(
        &self,
        boot: uuid::Uuid,
        request: &aq_protocol::LostAttemptRelease,
    ) -> Result<aq_protocol::LostAttemptReleased> {
        let path = format!("/v1/worker/lost-attempts?boot_id={boot}");
        let reply = self
            .bounded_json(&path, serde_json::to_vec(request)?, 16_384, "lost attempt")
            .await?;
        Ok(serde_json::from_slice(&reply)?)
    }
    /// D2 ruling C: releases an attempt whose host was lost, with an outside stop proof.
    pub async fn lost_attempt(
        &self,
        r: &aq_protocol::LostAttemptRelease,
    ) -> Result<aq_protocol::LostAttemptReleased> {
        self.post("/v1/worker/lost-attempts", r).await
    }
    pub async fn machine_report<T: Serialize + Sync>(&self, report: &T) -> Result<()> {
        self.post::<_, serde_json::Value>("/v1/worker/machine", report)
            .await
            .map(drop)
    }
    /// Leases the newest stored login of hand-started session `id` (the server's login
    /// store is the one source of truth): the bytes and their stored version. A refusal
    /// carries the server's reason (`codex_login_stale: ...`), never login bytes.
    pub async fn session_login(&self, id: uuid::Uuid) -> Result<(Zeroizing<Vec<u8>>, i64)> {
        let path = format!("/v1/worker/manual-agents/{id}/login");
        let response = self
            .send(&path, "application/octet-stream", Vec::new())
            .await?;
        let status = response.status();
        let version = response.headers().get("aq-material-version");
        let version = version.and_then(|v| v.to_str().ok()?.parse().ok());
        let bytes = Zeroizing::new(response.bytes().await?.to_vec());
        if !status.is_success() {
            let reason = serde_json::from_slice::<aq_protocol::ApiError>(&bytes);
            let reason = reason.map_or_else(|_| status.to_string(), |e| e.message);
            bail!("{}", reason.chars().take(256).collect::<String>());
        }
        ensure!(bytes.len() <= 65536, "session login size");
        Ok((bytes, version.context("session login version")?))
    }
    /// Writes session `id`'s refreshed login back as version `base_version + 1`.
    /// `Ok((true, v))`: stored as (or already) version `v`; `Ok((false, v))`: a newer
    /// version `v` won and ours is discarded.
    pub async fn session_login_refresh(
        &self,
        id: uuid::Uuid,
        base_version: i64,
        login: &[u8],
    ) -> Result<(bool, i64)> {
        let path =
            format!("/v1/worker/manual-agents/{id}/login/refresh?base_version={base_version}");
        let response = self
            .send(&path, "application/octet-stream", login.to_vec())
            .await?;
        let status = response.status().as_u16();
        let outcome: serde_json::Value =
            serde_json::from_slice(&response.bytes().await?).unwrap_or_default();
        match (
            status,
            outcome["accepted"].as_bool(),
            outcome["version"].as_i64(),
        ) {
            (200, Some(true), Some(version)) => Ok((true, version)),
            (409, Some(false), Some(version)) => Ok((false, version)),
            _ => bail!("session login write-back refused (status {status})"),
        }
    }
    /// Every request: bearer, Access headers when set, JSON. A non-2xx answer becomes a
    /// `LinkError` carrying the status and the server's `error` code, never the request.
    async fn post<B: Serialize + Sync, T: DeserializeOwned>(
        &self,
        path: &str,
        body: &B,
    ) -> Result<T> {
        let response = self
            .send(path, "application/json", serde_json::to_vec(body)?)
            .await?;
        let status = response.status();
        if let Some(build) = (response.headers().get(SERVER_BUILD_HEADER))
            .and_then(|v| v.to_str().ok())
            .filter(|v| !v.is_empty())
        {
            *self.server_build.lock().unwrap() = Some(build.to_owned());
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|e| anyhow::anyhow!("read {path} reply: {}", e.without_url()))?;
        if !status.is_success() {
            let error = serde_json::from_slice::<aq_protocol::ApiError>(&bytes).ok();
            let unknown_slots = path == "/v1/worker/machine"
                && status.as_u16() == 400
                && error
                    .as_ref()
                    .is_some_and(|e| e.message.contains("unknown field `slot_availability`"));
            let unknown_recovery = path == "/v1/worker/machine"
                && status.as_u16() == 400
                && error
                    .as_ref()
                    .is_some_and(|e| e.message.contains("unknown field `recovery_incidents`"));
            let refusal = anyhow::Error::new(LinkError {
                status: status.as_u16(),
                code: error.map(|e| e.error),
            });
            return Err(if unknown_slots {
                refusal.context(UnknownSlotAvailability)
            } else if unknown_recovery {
                refusal.context(UnknownRecoveryIncidents)
            } else {
                refusal
            });
        }
        let bytes = if bytes.is_empty() {
            &b"null"[..]
        } else {
            &bytes[..]
        };
        serde_json::from_slice(bytes).with_context(|| format!("decode {path} reply"))
    }
}
impl ServerLink {
    /// One POST under the node credential (and Access headers when set).
    async fn send(
        &self,
        path: &str,
        content_type: &'static str,
        body: Vec<u8>,
    ) -> Result<reqwest::Response> {
        let request = self
            .http
            .post(self.origin.join(path)?)
            .header(header::CONTENT_TYPE, content_type)
            .body(body);
        let request = self.authenticated(request)?;
        let path = path.split('?').next().unwrap_or(path);
        crate::transport_health::observe(request.send().await).map_err(|e| {
            anyhow::anyhow!(
                "request to {path} failed: {}",
                crate::transport_health::chain(e)
            )
        })
    }
    fn authenticated(&self, request: reqwest::RequestBuilder) -> Result<reqwest::RequestBuilder> {
        let mut bearer = header::HeaderValue::from_str(&format!("Bearer {}", &*self.credential))
            .map_err(|_| anyhow::anyhow!("invalid node credential"))?;
        bearer.set_sensitive(true);
        let mut request = request.header(header::AUTHORIZATION, bearer);
        if let Some((id, secret)) = &self.access {
            let mut secret = header::HeaderValue::from_str(secret)
                .map_err(|_| anyhow::anyhow!("invalid Access secret"))?;
            secret.set_sensitive(true);
            request = request
                .header("cf-access-client-id", id)
                .header("cf-access-client-secret", secret);
        }
        Ok(request)
    }
}
pub fn validate_control(reply: &ControlResponse) -> Result<()> {
    use aq_protocol::{NODE_HARNESSES_SCHEMA_VERSION as HARNESSES, NODE_SLOTS_SCHEMA_VERSION};
    let schema = reply.schema_version;
    let slots_schema = matches!(schema, NODE_SLOTS_SCHEMA_VERSION | HARNESSES);
    ensure!(
        matches!(schema, 1 | NODE_SLOTS_SCHEMA_VERSION | HARNESSES)
            && reply
                .slots
                .is_none_or(|n| slots_schema && n <= aq_protocol::MAX_NODE_SLOTS)
            && (reply.limits.is_none() || slots_schema)
            && reply
                .harnesses
                .as_ref()
                .is_none_or(|set| { schema == HARNESSES && set.validate().is_ok() }),
        "invalid node control response"
    );
    Ok(())
}
async fn negotiate_control<F, T>(version: u32, mut post: F) -> Result<(ControlResponse, u32)>
where
    F: FnMut(u32) -> T,
    T: std::future::Future<Output = Result<ControlResponse>>,
{
    // An older server answers 400 `bad_request` to a schema it does not know: step down one
    // schema at a time (harnesses, slots, machine) and keep the one it answers.
    let mut version = version;
    let reply = loop {
        match post(version).await {
            Err(e)
                if version > aq_protocol::MACHINE_SCHEMA_VERSION
                    && version <= aq_protocol::NODE_HARNESSES_SCHEMA_VERSION
                    && e.downcast_ref::<LinkError>().is_some_and(|e| {
                        e.status == 400 && e.code.as_deref() == Some("bad_request")
                    }) =>
            {
                version -= 1;
            }
            other => break other?,
        }
    };
    validate_control(&reply)?;
    ensure!(
        reply.schema_version == version,
        "control response schema differs from request"
    );
    Ok((reply, version))
}
/// The aq-worker-ctl machine-config rule: lower-case, every byte outside [a-z0-9-] becomes '-',
/// cut to 63. None when the result is not a valid key (for example it starts with '-').
pub fn default_machine_key(hostname: &str) -> Option<String> {
    let key: String = hostname
        .to_lowercase()
        .bytes()
        .map(|b| {
            if matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'-') {
                b as char
            } else {
                '-'
            }
        })
        .take(63)
        .collect();
    valid_machine_key(&key).then_some(key)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::HeaderMap, routing::post};
    use std::sync::{Arc, Mutex};

    fn control_reply(version: u32, slots: Option<u32>) -> ControlResponse {
        ControlResponse {
            schema_version: version,
            slots,
            machine_key: "desk".into(),
            desired: aq_protocol::DesiredState::Running,
            generation: 1,
            handoff: vec![],
            qualification: None,
            limits: None,
            harnesses: None,
        }
    }
    #[tokio::test]
    async fn old_server_falls_back_once_and_missing_count_means_one() {
        let sent = std::sync::Mutex::new(vec![]);
        let (reply, version) = negotiate_control(2, |schema| {
            sent.lock().unwrap().push(schema);
            async move {
                if schema == 2 {
                    Err(LinkError {
                        status: 400,
                        code: Some("bad_request".into()),
                    }
                    .into())
                } else {
                    Ok(control_reply(1, None))
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(*sent.lock().unwrap(), vec![2, 1]);
        assert_eq!((version, reply.node_slots()), (1, 1));
        let (_, version) = negotiate_control(version, |schema| {
            assert_eq!(schema, 1);
            async { Ok(control_reply(1, None)) }
        })
        .await
        .unwrap();
        assert_eq!(version, 1);
        assert_eq!(control_reply(2, None).node_slots(), 1);
    }
    #[tokio::test]
    async fn revoked_credentials_and_edges_never_trigger_a_protocol_fallback() {
        for status in [401, 403, 500] {
            let mut sends = 0;
            assert!(
                negotiate_control(2, |_| {
                    sends += 1;
                    async move {
                        Err(LinkError {
                            status,
                            code: Some("unauthorized".into()),
                        }
                        .into())
                    }
                })
                .await
                .is_err()
            );
            assert_eq!(sends, 1);
        }
        assert!(validate_control(&control_reply(1, Some(3))).is_err());
        assert!(validate_control(&control_reply(2, Some(1025))).is_err());
    }
    #[tokio::test]
    async fn steps_down_one_schema_at_a_time() {
        let sent = std::sync::Mutex::new(vec![]);
        let (reply, version) = negotiate_control(3, |schema| {
            sent.lock().unwrap().push(schema);
            async move {
                if schema > 1 {
                    Err(LinkError {
                        status: 400,
                        code: Some("bad_request".into()),
                    }
                    .into())
                } else {
                    Ok(control_reply(1, None))
                }
            }
        })
        .await
        .unwrap();
        assert_eq!(*sent.lock().unwrap(), vec![3, 2, 1]);
        assert_eq!((version, reply.harnesses), (1, None));
        let mut wanted = control_reply(2, Some(1));
        wanted.harnesses = Some(aq_protocol::DesiredHarnessSet {
            harnesses: vec![],
            fetch_timeout_ms: 1,
            max_bundle_bytes: 1,
        });
        assert!(
            validate_control(&wanted).is_err(),
            "a desired set needs schema 3"
        );
        wanted.schema_version = 3;
        assert!(validate_control(&wanted).is_ok());
    }
    /// Spec 0022 (AC5): a server that does not know schema 3 is asked with schema 2 from then
    /// on, and its reply names no desired harness set; a server that knows it receives the
    /// node's bundle report and answers with the set.
    #[cfg(feature = "provider_records")]
    #[tokio::test]
    async fn an_old_server_is_asked_with_the_previous_schema() {
        let serve = |newest: u64| async move {
            let bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
            let log = bodies.clone();
            let app = Router::new().route(
                "/v1/worker/control",
                post(move |Json(body): Json<serde_json::Value>| {
                    let log = log.clone();
                    async move {
                        log.lock().unwrap().push(body.clone());
                        let schema = body["schema_version"].as_u64().unwrap();
                        if schema > newest {
                            let e = serde_json::json!({"error": "bad_request", "message": "schema"});
                            return (axum::http::StatusCode::BAD_REQUEST, Json(e));
                        }
                        let mut reply = serde_json::json!({"schema_version": schema,
                            "machine_key": "desk", "desired": "running", "generation": 1,
                            "handoff": [], "slots": 2});
                        if schema == 3 {
                            reply["harnesses"] = serde_json::json!({"harnesses": [{"name": "antigravity",
                                "version": "1.5.25", "bundle_digest": "a".repeat(64)}],
                                "fetch_timeout_ms": 1000, "max_bundle_bytes": 1000});
                        }
                        (axum::http::StatusCode::OK, Json(reply))
                    }
                }),
            );
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            (ServerLink::new(&origin, "c", None).unwrap(), bodies, server)
        };
        let report = vec![aq_protocol::HarnessBundleStatus {
            runnable_models: None,
            unsupported_models: None,
            name: "antigravity".into(),
            version: "1.5.25".into(),
            installed: true,
            waiting: None,
            bundle_digest: Some("a".repeat(64)),
        }];
        let (old, bodies, server) = serve(2).await;
        old.set_harness_report(report.clone());
        for _ in 0..2 {
            let reply = old.control().await.unwrap();
            assert_eq!((reply.schema_version, reply.node_slots()), (2, 2));
            assert_eq!(reply.harnesses, None);
        }
        server.abort();
        let sent: Vec<_> = bodies.lock().unwrap().clone();
        let schemas: Vec<_> = sent.iter().map(|b| b["schema_version"].as_u64()).collect();
        assert_eq!(schemas, [Some(3), Some(2), Some(2)]);
        assert!(sent[1].get("harnesses").is_none() && sent[2].get("harnesses").is_none());

        let (new, bodies, server) = serve(3).await;
        new.set_harness_report(report.clone());
        let reply = new.control().await.unwrap();
        server.abort();
        assert_eq!(reply.harnesses.unwrap().harnesses[0].name, "antigravity");
        let sent = bodies.lock().unwrap().clone();
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0]["harnesses"], serde_json::to_value(&report).unwrap());
        assert_eq!(sent[0]["harnesses"][0]["bundle_digest"], "a".repeat(64));
    }
    /// Provider records 8b: without `provider_records` the node asks with the slots schema and
    /// its control request carries no harness report, so no `bundle_digest` byte reaches the
    /// server even if a report holding one was set.
    #[cfg(not(feature = "provider_records"))]
    #[tokio::test]
    async fn the_default_build_sends_no_harness_report() {
        let bodies = Arc::new(Mutex::new(Vec::<serde_json::Value>::new()));
        let log = bodies.clone();
        let app = Router::new().route(
            "/v1/worker/control",
            post(move |Json(body): Json<serde_json::Value>| {
                log.lock().unwrap().push(body);
                async {
                    Json(
                        serde_json::json!({"schema_version": 2, "machine_key": "desk",
                        "desired": "running", "generation": 1, "handoff": [], "slots": 2}),
                    )
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let link = ServerLink::new(&origin, "c", None).unwrap();
        link.set_harness_report(vec![aq_protocol::HarnessBundleStatus {
            runnable_models: None,
            unsupported_models: None,
            name: "antigravity".into(),
            version: "1.5.25".into(),
            installed: true,
            waiting: None,
            bundle_digest: Some("a".repeat(64)),
        }]);
        link.control().await.unwrap();
        server.abort();
        let sent = bodies.lock().unwrap().clone();
        assert_eq!(sent, [serde_json::json!({"schema_version": 2})]);
    }
    #[test]
    fn refuses_plain_http_off_loopback() {
        assert!(ServerLink::new("http://10.0.0.5:8081", "c", None).is_err());
        assert!(ServerLink::new("http://127.0.0.1:28081", "c", None).is_ok());
        assert!(ServerLink::new("http://[::1]:28081", "c", None).is_ok());
        assert!(ServerLink::new("https://aq.example.com", "c", None).is_ok());
        assert!(ServerLink::new("https://u:p@aq.example.com", "c", None).is_err());
        assert!(ServerLink::new("https://aq.example.com/x", "c", None).is_err());
    }
    #[tokio::test]
    async fn candidate_get_is_authenticated_scoped_bounded_and_optional_on_old_servers() {
        use axum::{extract::Query, routing::get};
        let boot = uuid::Uuid::new_v4();
        let app = Router::new().route(
            "/v1/worker/lost-attempts",
            get(move |headers: HeaderMap, Query(query): Query<std::collections::BTreeMap<String, String>>| async move {
                assert_eq!(headers["authorization"], "Bearer node-cred");
                assert_eq!(headers["cf-access-client-id"], "cid");
                assert_eq!(headers["cf-access-client-secret"], "csecret");
                let id = &query["boot_id"];
                if id == &boot.to_string() {
                    Json(serde_json::json!({"schema_version":1,"candidate":null}))
                } else {
                    Json(serde_json::json!("x".repeat(16_384)))
                }
            }),
        );
        let old = Router::new().route("/v1/worker/lost-attempts", post(|| async {}));
        for (app, legacy) in [(app, false), (old, true), (Router::new(), true)] {
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let link = ServerLink::new(&origin, "node-cred", Some(("cid", "csecret"))).unwrap();
            assert_eq!(link.lost_candidate(boot).await.unwrap().is_none(), legacy);
            if !legacy {
                assert!(link.lost_candidate(uuid::Uuid::nil()).await.is_err());
            }
            server.abort();
        }
    }
    #[tokio::test]
    async fn sends_bearer_and_access_headers() {
        let seen = Arc::new(Mutex::new(Vec::<(String, String, String, String)>::new()));
        let log = seen.clone();
        let handler = move |name: &'static str| {
            let log = log.clone();
            post(move |h: HeaderMap, Json(_): Json<serde_json::Value>| {
                let log = log.clone();
                async move {
                    let get = |k: &str| {
                        h.get(k)
                            .map(|v| v.to_str().unwrap().to_owned())
                            .unwrap_or_default()
                    };
                    log.lock().unwrap().push((
                        name.into(),
                        get("authorization"),
                        get("cf-access-client-id"),
                        get("cf-access-client-secret"),
                    ));
                    Json(serde_json::json!(null))
                }
            })
        };
        let app = Router::new()
            .route("/v1/worker/handoffs", handler("handoffs"))
            .route("/v1/worker/machine", handler("machine"));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let link = ServerLink::new(&origin, "node-cred", Some(("cid", "csecret"))).unwrap();
        link.handoff(&HandoffNotice {
            schema_version: 1,
            attempt_id: uuid::Uuid::nil(),
            reason: aq_protocol::HandoffReason::Restart,
        })
        .await
        .unwrap();
        link.machine_report(&serde_json::json!({"a": 1}))
            .await
            .unwrap();
        server.abort();
        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.iter().map(|s| s.0.as_str()).collect::<Vec<_>>(),
            ["handoffs", "machine"]
        );
        for s in seen.iter() {
            assert_eq!(
                (s.1.as_str(), s.2.as_str(), s.3.as_str()),
                ("Bearer node-cred", "cid", "csecret")
            );
        }
    }
    #[tokio::test]
    async fn error_carries_status_not_secrets() {
        let app = Router::new().route(
            "/v1/worker/control",
            post(|| async {
                (
                    axum::http::StatusCode::UNAUTHORIZED,
                    Json(serde_json::json!({"error": "unauthorized", "message": "no"})),
                )
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let link = ServerLink::new(&origin, "very-secret-credential", None).unwrap();
        let error = link.control().await.unwrap_err();
        server.abort();
        let e = error.downcast_ref::<LinkError>().unwrap();
        assert_eq!((e.status, e.code.as_deref()), (401, Some("unauthorized")));
        assert!(!format!("{error:#}").contains("very-secret"));
    }
    /// Review M5: only AQ's own 401/403 is a revoke; an edge's redirect or bare 403 is not.
    #[tokio::test]
    async fn edge_refusals_are_not_revocations() {
        use axum::http::{StatusCode, header::LOCATION};
        let app = Router::new()
            .route(
                "/v1/worker/control",
                post(|| async {
                    (
                        StatusCode::FOUND,
                        [(LOCATION, "https://team.cloudflareaccess.com/login")],
                        "",
                    )
                }),
            )
            .route(
                "/v1/worker/handoffs",
                post(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        "<html>Forbidden. You don't have permission</html>",
                    )
                }),
            )
            .route(
                "/v1/worker/machine",
                post(|| async {
                    (
                        StatusCode::FORBIDDEN,
                        Json(serde_json::json!({"error": "revoked", "message": "no"})),
                    )
                }),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let link = ServerLink::new(&origin, "c", None).unwrap();
        let notice = HandoffNotice {
            schema_version: 1,
            attempt_id: uuid::Uuid::nil(),
            reason: aq_protocol::HandoffReason::Restart,
        };
        let errors = [
            link.control().await.map(drop).unwrap_err(),
            link.handoff(&notice).await.unwrap_err(),
            link.machine_report(&serde_json::json!({}))
                .await
                .unwrap_err(),
        ];
        server.abort();
        let kinds: Vec<_> = (errors.iter())
            .map(|e| e.downcast_ref::<LinkError>().unwrap())
            .map(|l| (l.status, l.revoked(), l.edge_refused()))
            .collect();
        assert_eq!(
            kinds,
            [(302, false, true), (403, false, true), (403, true, false)]
        );
    }
    #[test]
    fn default_machine_key_follows_the_ctl_rule() {
        assert_eq!(
            default_machine_key("DESKTOP-7Q").as_deref(),
            Some("desktop-7q")
        );
        assert_eq!(
            default_machine_key("my_box.local").as_deref(),
            Some("my-box-local")
        );
        assert_eq!(default_machine_key("-x"), None);
        assert_eq!(default_machine_key(&"a".repeat(80)).unwrap().len(), 63);
    }
}
