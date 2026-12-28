//! One bounded HTTP/1.1 exchange from a local caller to a fixed AQ origin.
//!
//! Extracted from the B6b `AqApiProxy` (aq-worker
//! `native/runner/sandbox/proxy.rs`) and shared by it and the agent channel.
//! The framing rules are B6b's: fixed upstream, one request per connection,
//! no `Transfer-Encoding`, `Upgrade` or `Expect`, bounded head and body, no
//! redirects, identity encoding only, and a response that echoes injected
//! material is refused.
use reqwest::{
    Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use std::{sync::Arc, time::Duration};
use tokio::io::{AsyncRead, AsyncReadExt};
use zeroize::Zeroizing;

pub const MAX_HEAD: usize = 16384;
/// The largest request body read into memory, and the largest response body.
/// A registry command body above it is streamed instead ([`streams`]).
pub const MAX_BODY: usize = 4 * 1024 * 1024;
/// Registry commands: the only requests whose body may exceed [`MAX_BODY`].
const COMMANDS: &str = "/api/v1/commands/";

/// Whether the channel streams a body larger than [`MAX_BODY`] to `path`.
/// Only registry commands do (a file hand-in such as `result.present`):
/// aq-server's own request limit, not a constant here, decides how large an
/// upload may be, and its refusal reaches the caller. Paths the channel
/// answers or rewrites itself (`/v1/agent/...`) always have bounded bodies.
fn streams(rules: &Rules, path: &str) -> bool {
    rules.agent_paths && path.starts_with(COMMANDS)
}

/// Agent-facing prefixes the channel forwards (0006 §5.1). New commands live
/// under `/api/v1/commands`, so they never need a change here.
pub const AGENT_PREFIXES: &[&str] = &["/api/v1/commands/", "/api/v1/operations/", "/v1/agent/"];
/// Node and worker namespaces, refused by name.
pub const NODE_PREFIXES: &[&str] = &["/v1/worker/", "/v2/worker/", "/v1/execution/"];

/// Which origins an upstream may name.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum Origins {
    /// `https://<hostname>` only (no IP literal).
    MachineHostname,
    /// `http://127.0.0.1:<port>` only (fixtures and the local MS1 server).
    NumericLoopback,
    /// The node's own enrollment (`server_url`), under the rule its native
    /// transport applies (aq-worker `NativeClient::from_config`): `https://`
    /// with any host, or `http://` to a numeric loopback address. Never
    /// stricter than the connection the node already makes with its own
    /// credential, and never looser: no plaintext to a named or remote host.
    Node,
}

/// Whether `origin` is a node enrollment the channel can serve ([`Origins::Node`]).
pub fn node_origin(origin: &str) -> anyhow::Result<()> {
    Upstream::check(origin, Origins::Node).map(|_| ())
}

impl Origins {
    fn admits(self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or_default();
        let ip = host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse::<std::net::IpAddr>()
            .ok();
        let https = url.scheme() == "https" && !host.is_empty();
        let hostname = https && ip.is_none();
        let loopback =
            url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some();
        let node_loopback = url.scheme() == "http" && ip.is_some_and(|ip| ip.is_loopback());
        match self {
            Self::MachineHostname => hostname,
            Self::NumericLoopback => loopback,
            Self::Node => https || node_loopback,
        }
    }
}

pub(crate) struct Upstream {
    pub origin: Url,
    pub client: reqwest::Client,
}
impl Upstream {
    fn check(origin: &str, allowed: Origins) -> anyhow::Result<Url> {
        let url = Url::parse(origin)?;
        anyhow::ensure!(
            allowed.admits(&url),
            "AQ upstream must be HTTPS, or plain HTTP only to a numeric loopback address"
        );
        anyhow::ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.path() == "/"
                && url.query().is_none()
                && url.fragment().is_none(),
            "AQ proxy requires fixed origin"
        );
        Ok(url)
    }
    pub fn new(origin: &str, allowed: Origins, timeout: Duration) -> anyhow::Result<Self> {
        let url = Self::check(origin, allowed)?;
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            .timeout(timeout)
            .build()?;
        Ok(Self {
            origin: url,
            client,
        })
    }
}

/// Headers a listener injects into every forwarded request.
pub(crate) type Inject = Vec<(HeaderName, HeaderValue)>;

/// What a listener injects into one upstream send, taken just before it.
pub(crate) struct Taken {
    pub headers: Inject,
    /// Values a response must never echo.
    pub protected: Vec<Zeroizing<Vec<u8>>>,
    /// The credential version the headers carry; `None` never retries.
    pub version: Option<u64>,
}

/// The injected material, read as late as possible: a rotation that commits
/// while a caller is still writing its request is picked up by that request.
pub(crate) trait Credentials: Send + Sync {
    fn take(&self) -> Option<Taken>;
    fn suspension(&self) -> Option<Suspension<'_>> {
        None
    }
    /// The version held now; a change after [`Credentials::take`] means a
    /// rotation raced the send.
    fn version(&self) -> Option<u64> {
        None
    }
    /// The attempt's `aq environment try` checkpoint, when it has one; with a
    /// message, the commit it records on the attempt's history.
    #[cfg(feature = "environment-try")]
    fn checkpoint(&self, _record: Option<crate::CommitRecord>) -> Option<crate::CheckpointFuture> {
        None
    }
    /// The attempt's branch fetch ([`crate::FETCH_PATH`]), when it has one.
    #[cfg(feature = "environment-try")]
    fn fetch(&self, _reference: String) -> Option<crate::CheckpointFuture> {
        None
    }
}

pub(crate) struct Suspension<'a> {
    pub endpoint: Arc<dyn crate::SuspensionEndpoint>,
    pub exchanges: &'a tokio::sync::RwLock<()>,
    pub closed: &'a tokio::sync::watch::Sender<bool>,
    #[cfg(feature = "environment-try")]
    pub checkpointing: &'a tokio::sync::Mutex<()>,
}

pub(crate) struct Suspension<'a> {
    pub endpoint: Arc<dyn crate::SuspensionEndpoint>,
    pub exchanges: &'a tokio::sync::RwLock<()>,
    pub closed: &'a tokio::sync::watch::Sender<bool>,
    #[cfg(feature = "environment-try")]
    pub checkpointing: &'a tokio::sync::Mutex<()>,
}

/// Fixed headers (the B6b loopback's Access service token).
pub(crate) struct Fixed(pub Inject, pub Vec<Zeroizing<Vec<u8>>>);
impl Credentials for Fixed {
    fn take(&self) -> Option<Taken> {
        Some(Taken {
            headers: self.0.clone(),
            protected: self.1.clone(),
            version: None,
        })
    }
}

pub(crate) struct Rules {
    /// Required `Host` value (a TCP listener's authority); `None` accepts any
    /// (a Unix socket has no authority).
    pub host: Option<String>,
    /// Drop the caller's `Authorization`: the channel injects the attempt's.
    pub replace_authorization: bool,
    /// Forward only the agent-facing prefixes (0006 §5.1).
    pub agent_paths: bool,
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Failure {
    /// The path is outside the channel (`channel_refused`).
    Refused(&'static str),
    /// The request framing was refused or the caller went away.
    Framing,
    /// The upstream failed, redirected, encoded or echoed protected material.
    Upstream,
    /// A commit route is unavailable locally or explicitly refused upstream.
    CommitRouteRefused {
        code: &'static str,
        replacement_route: Option<String>,
    },
    /// The `aq environment try` checkpoint failed; nothing was forwarded.
    #[cfg(feature = "environment-try")]
    Checkpoint(crate::CheckpointError),
    /// Recording a commit ([`crate::COMMIT_PATH`]) failed; nothing was forwarded.
    #[cfg(feature = "environment-try")]
    Record(crate::CheckpointError),
    /// Fetching a branch ([`crate::FETCH_PATH`]) failed; nothing was forwarded.
    #[cfg(feature = "environment-try")]
    Fetch(crate::CheckpointError),
}

pub(crate) struct Forwarded {
    pub response: Vec<u8>,
    pub status: u16,
    /// The `code` of a 401 answer (`session_revoked`, `unauthorized`,
    /// `session_expired`): the attempt credential was not accepted.
    pub refused: Option<String>,
    /// The answer says `effect: not_applied`.
    pub not_applied: bool,
    /// The credential version the answered request carried.
    pub version: Option<u64>,
    /// The caller asked for an agent API version other than 1. aq-server's
    /// command surface answers that `unauthorized`, which says nothing about
    /// the credential.
    pub foreign_version: bool,
}

/// Method and path (no query) of a request, for logs. Never headers or bodies.
#[derive(Clone, Default)]
pub(crate) struct Seen {
    pub method: String,
    pub path: String,
}

/// Request headers a caller may send upstream. Everything else is dropped:
/// cookies, `Forwarded`/`X-Forwarded-*`/`X-Real-IP` and other proxy identity,
/// every `cf-*` header, `X-AQ-Dev-Email`, `Origin`. The aq CLI's channel mode
/// (aq-server `aq-human-http` `Client::channel`) sends `Host`, `Accept`,
/// `X-AQ-Request`, `Content-Type` and `Content-Length`; the B7 agent client
/// adds `X-AQ-Agent-API-Version` (and, on B6b, `Authorization`).
const FORWARDED: &[&str] = &[
    "accept",
    "content-type",
    "user-agent",
    "x-aq-request",
    "x-aq-agent-api-version",
    "x-aq-graph-api-version",
    "x-aq-refusal-version",
];

fn check(condition: bool, failure: Failure) -> Result<(), Failure> {
    if condition { Ok(()) } else { Err(failure) }
}

fn access_header(name: &str) -> bool {
    name.starts_with("cf-access-")
}

fn hop_header(name: &str) -> bool {
    matches!(
        name,
        "host"
            | "connection"
            | "keep-alive"
            | "proxy-authenticate"
            | "proxy-authorization"
            | "te"
            | "trailer"
            | "transfer-encoding"
            | "upgrade"
            | "content-length"
    )
}

fn holds(bytes: &[u8], protected: &[&[u8]]) -> bool {
    protected.iter().any(|value| {
        !value.is_empty()
            && bytes.len() >= value.len()
            && bytes.windows(value.len()).any(|part| part == *value)
    })
}

/// The coarse channel path rule (0006 §5.1): agent prefixes are forwarded,
/// node and worker namespaces and everything else are refused. Dot segments
/// and encoded separators are refused, so URL normalization can never move a
/// forwarded path into a refused namespace.
pub fn agent_path(path: &str) -> Result<(), &'static str> {
    if !normal_path(path) {
        return Err("the path is not in normal form");
    }
    if NODE_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return Err("node and worker routes are not reachable from a sandbox");
    }
    if path == "/api/v1/commands" || AGENT_PREFIXES.iter().any(|p| path.starts_with(p)) {
        return Ok(());
    }
    Err("the path is outside the agent channel")
}

fn normal_path(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    let dot_segments = path.split('/').any(|s| matches!(s, "." | ".."));
    let encoded = ["%2e", "%2f", "%5c", "%00"]
        .iter()
        .any(|e| lower.contains(e));
    !dot_segments && !encoded
}

fn connection_tokens(headers: &HeaderMap) -> Vec<String> {
    headers
        .get("connection")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .split(',')
        .map(|v| v.trim().to_ascii_lowercase())
        .collect()
}

pub(crate) struct Forwarder<'a> {
    pub upstream: &'a Upstream,
    pub rules: &'a Rules,
    pub credentials: &'a dyn Credentials,
}

struct Request {
    method: reqwest::Method,
    url: Url,
    headers: HeaderMap,
    body: Vec<u8>,
    /// Body bytes still on the caller's socket: a streamed upload ([`streams`]).
    streamed: usize,
}

impl Forwarder<'_> {
    pub async fn forward<S: AsyncRead + Unpin>(
        &self,
        socket: &mut S,
        seen: &mut Seen,
    ) -> Result<Forwarded, Failure> {
        let request = self.read_request(socket, seen).await?;
        let suspension = self.credentials.suspension();
        if self.rules.agent_paths && request.url.path() == crate::CHECKPOINT_PATH {
            let port =
                suspension.ok_or(Failure::Refused("this launch has no checkpoint endpoint"))?;
            check(request.url.query().is_none(), Failure::Framing)?;
            // Drain exchanges already admitted before accepting a checkpoint.
            let _quiet = port.exchanges.write().await;
            check(
                !*port.closed.borrow(),
                Failure::Refused("agent channel closed"),
            )?;
            // A timed-out workspace snapshot can still own its blocking job.
            #[cfg(feature = "environment-try")]
            let _snapshot = port
                .checkpointing
                .try_lock()
                .map_err(|_| Failure::Refused("a workspace snapshot is still running"))?;
            return crate::suspension::exchange(port.endpoint, request.method, request.body).await;
        }
        let _admitted = if let Some(port) = &suspension {
            let live = port.exchanges.read().await;
            check(
                !*port.closed.borrow(),
                Failure::Refused("agent channel closed"),
            )?;
            let endpoint = port.endpoint.clone();
            tokio::task::spawn_blocking(move || endpoint.admit(uuid::Uuid::new_v4()))
                .await
                .map_err(|_| Failure::Upstream)?
                .map_err(|_| Failure::Refused("agent input closed or unavailable"))?;
            Some(live)
        } else {
            None
        };
<<<<<<< HEAD
        self.dispatch(request).await
    }

    async fn dispatch(&self, request: Request) -> Result<Forwarded, Failure> {
        // Both local snapshot effects run after ordinary input admission.
        #[cfg(feature = "environment-try")]
        let request = if self.rules.agent_paths
            && request.method == reqwest::Method::POST
            && request.url.path() == crate::TRY_PATH
        {
            Request {
                body: crate::checkpoint::attest(&request.body, self.credentials).await?,
                ..request
            }
        } else {
            request
        };
        // The channel answers a recorded commit itself: aq-server never sees it.
=======
        if request.streamed > 0 {
            return self.stream(request, socket).await;
        }
        self.dispatch(request).await
    }

    /// Sends a streamed upload as it arrives, with its declared length. The
    /// credential is taken before the body is read and the request is never
    /// resent: its body is gone. When aq-server answers before the body ends
    /// (an upload over its limit), the rest is read and dropped so the caller
    /// can finish writing and read that answer. A caller that stops short
    /// aborts the upstream request, so no partial body is ever complete.
    async fn stream<S: AsyncRead + Unpin>(
        &self,
        mut request: Request,
        socket: &mut S,
    ) -> Result<Forwarded, Failure> {
        let length = request.streamed;
        request
            .headers
            .insert(reqwest::header::CONTENT_LENGTH, HeaderValue::from(length));
        let (mut sender, body) =
            http_body_util::channel::Channel::<bytes::Bytes, std::io::Error>::new(4);
        let pump = async move {
            let mut left = length;
            let mut chunk = vec![0; 64 * 1024];
            let mut open = true;
            while left > 0 {
                match socket.read(&mut chunk[..left.min(64 * 1024)]).await {
                    Ok(n) if n > 0 => {
                        left -= n;
                        let data = bytes::Bytes::copy_from_slice(&chunk[..n]);
                        open = open && sender.send_data(data).await.is_ok();
                    }
                    _ => {
                        sender.abort(std::io::ErrorKind::UnexpectedEof.into());
                        return false;
                    }
                }
            }
            true
        };
        let taken = self.credentials.take().ok_or(Failure::Upstream)?;
        let send = request.send_body(self.upstream, &taken, reqwest::Body::wrap(body));
        let (complete, done) = tokio::join!(pump, send);
        check(complete, Failure::Framing)?;
        done
    }

    async fn dispatch(&self, request: Request) -> Result<Forwarded, Failure> {
        // Both local snapshot effects run after ordinary input admission.
>>>>>>> refs/remotes/central/main
        #[cfg(feature = "environment-try")]
        let request = if self.rules.agent_paths
            && request.method == reqwest::Method::POST
            && request.url.path() == crate::TRY_PATH
        {
            Request {
                body: crate::checkpoint::attest(&request.body, self.credentials).await?,
                ..request
            }
        } else {
            request
        };
        // The channel answers a recorded commit itself: aq-server never sees it.
        if self.rules.agent_paths
            && request.method == reqwest::Method::POST
            && request.url.path() == crate::COMMIT_PATH
        {
            #[cfg(feature = "environment-try")]
            return crate::checkpoint::record(&request.body, self.credentials).await;
            #[cfg(not(feature = "environment-try"))]
            return Err(Failure::CommitRouteRefused {
                code: "upgrade_required",
                replacement_route: None,
            });
        }
        #[cfg(feature = "environment-try")]
        if self.rules.agent_paths
            && request.method == reqwest::Method::POST
            && request.url.path() == crate::FETCH_PATH
        {
            return crate::checkpoint::fetch(&request.body, self.credentials).await;
        }
        // Take credentials after reading the caller's body. If rotation raced an
        // unapplied request, retry once using the new credential.
        let taken = self.credentials.take().ok_or(Failure::Upstream)?;
        let done = request.send(self.upstream, &taken).await?;
        if done.rotation_raced(self.credentials) {
            let current = self.credentials.take().ok_or(Failure::Upstream)?;
            return request.send(self.upstream, &current).await;
        }
        Ok(done)
    }

    async fn read_request<S: AsyncRead + Unpin>(
        &self,
        socket: &mut S,
        seen: &mut Seen,
    ) -> Result<Request, Failure> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(socket.read_u8().await.map_err(|_| Failure::Framing)?);
            check(head.len() <= MAX_HEAD, Failure::Framing)?;
        }
        let text = std::str::from_utf8(&head).map_err(|_| Failure::Framing)?;
        let mut lines = text.split("\r\n");
        let (method, target) = request_line(lines.next().unwrap_or_default(), self.rules, seen)?;
        let (headers, length) = request_headers(lines, self.rules)?;
        let path = target.split('?').next().unwrap_or_default();
        let streamed = if length > MAX_BODY { length } else { 0 };
        check(streamed == 0 || streams(self.rules, path), Failure::Framing)?;
        let mut body = vec![0; length - streamed];
        socket
            .read_exact(&mut body)
            .await
            .map_err(|_| Failure::Framing)?;
        let url = self.upstream.request_url(target, self.rules.agent_paths)?;
        Ok(Request {
            method,
            url,
            headers,
            body,
            streamed,
        })
    }
}

fn request_line<'a>(
    line: &'a str,
    rules: &Rules,
    seen: &mut Seen,
) -> Result<(reqwest::Method, &'a str), Failure> {
    let mut first = line.split(' ');
    let method = reqwest::Method::from_bytes(first.next().unwrap_or_default().as_bytes())
        .map_err(|_| Failure::Framing)?;
    let target = first.next().unwrap_or_default();
    check(
        target.starts_with('/')
            && !target.starts_with("//")
            && !target.contains('#')
            && !target.contains('\\')
            && first.next() == Some("HTTP/1.1")
            && first.next().is_none(),
        Failure::Framing,
    )?;
    let path = target.split('?').next().unwrap_or_default();
    *seen = Seen {
        method: method.to_string(),
        path: path.chars().take(256).collect(),
    };
    if rules.agent_paths {
        agent_path(path).map_err(Failure::Refused)?;
    }
    // The try route is matched as a plain string: no encoding may disguise it.
    #[cfg(feature = "environment-try")]
    check(
        !(rules.agent_paths && path.starts_with("/v1/agent/environments/") && path.contains('%')),
        Failure::Refused("the path is not in normal form"),
    )?;
    Ok((method, target))
}

fn request_headers<'a>(
    lines: impl Iterator<Item = &'a str>,
    rules: &Rules,
) -> Result<(HeaderMap, usize), Failure> {
    let mut headers = HeaderMap::new();
    let mut names = std::collections::BTreeSet::new();
    let mut length = 0usize;
    let mut host = rules.host.is_none();
    for line in lines.filter(|line| !line.is_empty()) {
        let (name, value) = line.split_once(':').ok_or(Failure::Framing)?;
        let name = HeaderName::from_bytes(name.as_bytes()).map_err(|_| Failure::Framing)?;
        let value = HeaderValue::from_str(value.trim()).map_err(|_| Failure::Framing)?;
        check(names.insert(name.as_str().to_owned()), Failure::Framing)?;
        check(
            !matches!(name.as_str(), "transfer-encoding" | "upgrade" | "expect"),
            Failure::Framing,
        )?;
        if name == "host"
            && let Some(expected) = &rules.host
        {
            host = value.as_bytes() == expected.as_bytes();
        }
        if name == "content-length" {
            let text = value.to_str().map_err(|_| Failure::Framing)?;
            check(
                !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit()),
                Failure::Framing,
            )?;
            length = text.parse().map_err(|_| Failure::Framing)?;
        }
        headers.append(name, value);
    }
    check(host, Failure::Framing)?;
    filter_request_headers(&mut headers, rules)?;
    Ok((headers, length))
}

fn filter_request_headers(headers: &mut HeaderMap, rules: &Rules) -> Result<(), Failure> {
    let connection = connection_tokens(headers);
    // Connection-nominated Authorization cannot silently remove the credential.
    check(
        !connection.iter().any(|v| v == "authorization"),
        Failure::Framing,
    )?;
    let removed: Vec<_> = headers
        .keys()
        .filter(|name| {
            let name = name.as_str();
            let allowed = FORWARDED.contains(&name)
                || (!rules.replace_authorization && name == "authorization");
            !allowed || connection.iter().any(|v| v == name)
        })
        .cloned()
        .collect();
    for name in removed {
        headers.remove(name);
    }
    headers.insert(
        reqwest::header::ACCEPT_ENCODING,
        HeaderValue::from_static("identity"),
    );
    Ok(())
}

impl Upstream {
    fn request_url(&self, target: &str, agent_paths: bool) -> Result<Url, Failure> {
        let path = target.split('?').next().unwrap_or_default();
        // Concatenation preserves the fixed authority even for unusual paths.
        let url = Url::parse(&format!(
            "{}{}",
            self.origin.as_str().trim_end_matches('/'),
            target
        ))
        .map_err(|_| Failure::Framing)?;
        check(url.origin() == self.origin.origin(), Failure::Framing)?;
        if agent_paths {
            // Defence in depth: parsing must not have moved the path.
            check(
                url.path() == path,
                Failure::Refused("the path is not in normal form"),
            )?;
        }
        Ok(url)
    }
}

impl Request {
    async fn send(&self, upstream: &Upstream, taken: &Taken) -> Result<Forwarded, Failure> {
        self.send_body(upstream, taken, self.body.clone().into())
            .await
    }

    async fn send_body(
        &self,
        upstream: &Upstream,
        taken: &Taken,
        body: reqwest::Body,
    ) -> Result<Forwarded, Failure> {
        let mut sent = self.headers.clone();
        for (name, value) in &taken.headers {
            sent.insert(name.clone(), value.clone());
        }
        let response = upstream
            .client
            .request(self.method.clone(), self.url.clone())
            .headers(sent)
            .body(body)
            .send()
            .await
            .map_err(|_| Failure::Upstream)?;
        let protected: Vec<&[u8]> = taken.protected.iter().map(|v| v.as_slice()).collect();
        let commit_request =
            self.method == reqwest::Method::POST && self.url.path() == crate::COMMIT_PATH;
        let mut done = respond(response, &protected, commit_request).await?;
        done.version = taken.version;
        done.foreign_version = self
            .headers
            .get("x-aq-agent-api-version")
            .is_some_and(|value| value != "1");
        Ok(done)
    }
}

impl Forwarded {
    fn rotation_raced(&self, credentials: &dyn Credentials) -> bool {
        let unapplied = self.not_applied && self.refused.as_deref() == Some("unauthorized");
        unapplied && self.version.is_some() && credentials.version() != self.version
    }
}

fn forward_response_header(name: &str, connection: &[String]) -> bool {
    let cookie = matches!(name, "set-cookie" | "set-cookie2");
    let connection_header = hop_header(name) || connection.iter().any(|v| v == name);
    !(cookie || connection_header || access_header(name))
}

/// The caller-facing answer: no redirects, identity encoding, no hop-by-hop,
/// Access or cookie headers, nothing that echoes `protected`.
async fn respond(
    mut response: reqwest::Response,
    protected: &[&[u8]],
    commit_request: bool,
) -> Result<Forwarded, Failure> {
    check(!response.status().is_redirection(), Failure::Upstream)?;
    check(
        response
            .headers()
            .get_all("content-encoding")
            .iter()
            .all(|value| {
                value
                    .to_str()
                    .is_ok_and(|value| value.trim().eq_ignore_ascii_case("identity"))
            }),
        Failure::Upstream,
    )?;
    let status = response.status().as_u16();
    let mut result = format!("HTTP/1.1 {status} Upstream\r\nConnection: close\r\n").into_bytes();
    let response_connection = connection_tokens(response.headers());
    for (name, value) in response.headers() {
        check(!holds(value.as_bytes(), protected), Failure::Upstream)?;
        // `Set-Cookie` never reaches a sandbox (an Access edge sets `CF_Authorization`).
        if forward_response_header(name.as_str(), &response_connection) {
            result.extend_from_slice(name.as_str().as_bytes());
            result.extend_from_slice(b": ");
            result.extend_from_slice(value.as_bytes());
            result.extend_from_slice(b"\r\n");
        }
    }
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(|_| Failure::Upstream)? {
        check(
            body.len().saturating_add(chunk.len()) <= MAX_BODY,
            Failure::Upstream,
        )?;
        body.extend_from_slice(&chunk);
    }
    check(!holds(&body, protected), Failure::Upstream)?;
    let parsed = serde_json::from_slice::<serde_json::Value>(&body).unwrap_or_default();
    // The legacy loopback adapter still forwards HTTP rather than recording
    // locally. A known route refusal means no commit effect, never an uncertain
    // push failure. It must not participate in credential-rotation retries.
    let route_code = match parsed["code"].as_str() {
        Some("route_retired") => Some("route_retired"),
        Some("upgrade_required") => Some("upgrade_required"),
        _ if status == 404
            && (parsed.is_null()
                || parsed["code"] == "not_found"
                || parsed["error"] == "not_found") =>
        {
            Some("upgrade_required")
        }
        _ => None,
    };
    if commit_request
        && (400..500).contains(&status)
        && let Some(code) = route_code
    {
        let request_id = parsed["request_id"]
            .as_str()
            .and_then(|id| uuid::Uuid::parse_str(id).ok())
            .unwrap_or_else(uuid::Uuid::new_v4);
        return Ok(crate::channel::failure_response(
            Failure::CommitRouteRefused {
                code,
                replacement_route: parsed["replacement_route"].as_str().map(str::to_owned),
            },
            crate::COMMIT_PATH,
            request_id,
        ));
    }
    let refused = (status == 401)
        .then(|| parsed["code"].as_str())
        .flatten()
        .filter(|code| code.len() <= 64)
        .map(str::to_owned);
    result.extend_from_slice(format!("Content-Length: {}\r\n\r\n", body.len()).as_bytes());
    result.extend_from_slice(&body);
    Ok(Forwarded {
        response: result,
        status,
        refused,
        not_applied: parsed["effect"] == "not_applied",
        version: None,
        foreign_version: false,
    })
}
