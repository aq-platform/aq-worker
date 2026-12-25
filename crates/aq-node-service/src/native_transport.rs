//! Bounded retries for native HTTP requests; callers supply their boot clock.
use anyhow::{Result, ensure};
use rand::Rng;
use reqwest::{Response, StatusCode, header};
use std::{future::Future, time::Duration};
/// A refused native request: its status and the `Retry-After` seconds it carried.
#[derive(Debug)]
pub struct HttpStatus(pub StatusCode, pub Option<Duration>);
impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "native endpoint returned {}", self.0)
    }
}
impl std::error::Error for HttpStatus {}
/// A definite pre-launch refusal: the offered inputs are no longer current.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdmissionRace {
    PinnedPhaseInputsChanged,
    CapabilitySnapshotChanged,
}
impl std::fmt::Display for AdmissionRace {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::PinnedPhaseInputsChanged => "pinned_phase_execution_inputs_changed",
            Self::CapabilitySnapshotChanged => "capability_snapshot_changed",
        })
    }
}
impl std::error::Error for AdmissionRace {}
impl AdmissionRace {
    fn from_payload(status: StatusCode, payload: &serde_json::Value) -> Option<Self> {
        if status != StatusCode::CONFLICT {
            return None;
        }
        // A specific machine code takes precedence over any explanatory text.
        let code = payload["code"]
            .as_str()
            .or_else(|| payload["error"].as_str());
        match code {
            Some("pinned_phase_execution_inputs_changed") => Some(Self::PinnedPhaseInputsChanged),
            Some("capability_snapshot_changed") => Some(Self::CapabilitySnapshotChanged),
            None | Some("Conflict" | "conflict") => {
                match payload["reason"]
                    .as_str()
                    .or_else(|| payload["message"].as_str())
                {
                    Some("pinned phase execution inputs changed") => {
                        Some(Self::PinnedPhaseInputsChanged)
                    }
                    Some("capability snapshot changed") => Some(Self::CapabilitySnapshotChanged),
                    _ => None,
                }
            }
            _ => None,
        }
    }
}
/// A send that failed in transport (connect, timeout, reset): its disposition is unknown.
#[derive(Debug)]
pub struct TransportFailed(pub &'static str);
impl std::fmt::Display for TransportFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}
impl std::error::Error for TransportFailed {}
/// Logs a refused response (its body cut to 400 characters) and returns its `HttpStatus`.
pub async fn refused(response: Response) -> anyhow::Error {
    refusal(response).await.0
}

// A start may be replayed only when the server explicitly declined the row lock.
async fn refusal(response: Response) -> (anyhow::Error, bool) {
    let status = response.status();
    let path = response.url().path().to_owned();
    let retry_after = (response.headers().get(header::RETRY_AFTER))
        .and_then(|v| v.to_str().ok()?.trim().parse().ok())
        .map(Duration::from_secs);
    let body = response.text().await.unwrap_or_default();
    let payload = serde_json::from_str::<serde_json::Value>(&body).ok();
    let body: String = body.chars().take(400).collect();
    tracing::warn!(%path, %status, %body, "native endpoint refused");
    let gone = status == StatusCode::CONFLICT && body.contains("execution cancelled"); // released: 410, never retried
    let error = anyhow::Error::from(HttpStatus(
        [status, StatusCode::GONE][gone as usize],
        retry_after,
    ));
    // The owner's login age limit is a refusal the node shows, not only logs.
    let error = match payload
        .as_ref()
        .and_then(|v| AdmissionRace::from_payload(status, v))
    {
        Some(race) => error.context(race),
        None => error,
    };
    let contention = status == StatusCode::SERVICE_UNAVAILABLE
        && payload.as_ref().is_some_and(|v| {
            v["error"] == "overloaded"
                && v["message"] == "row lock contended; retry the same operation"
        });
    let error = match payload {
        Some(v)
            if v["message"]
                .as_str()
                .is_some_and(|m| m.starts_with("codex_login_stale")) =>
        {
            error.context(v["message"].as_str().unwrap_or_default().to_owned())
        }
        _ => error,
    };
    (error, contention)
}
/// How often one request is resent after a `503`, and the first and longest wait between sends.
pub const SAME_TRIES: u32 = 8;
pub const SAME_BACKOFF: (Duration, Duration) =
    (Duration::from_millis(60), Duration::from_millis(480));
/// A `503` (a row-lock contention or an `unavailable` failure) says nothing was applied and
/// asks for the same operation again. `true` after a jittered wait — honouring a carried
/// `Retry-After` (never shorter) — when the caller should resend the identical request;
/// `false` when the response is final, the `SAME_TRIES` attempts are used up, or a wait would
/// pass `deadline_ns`. A transport failure is never resent here.
pub async fn retry_same(response: &Response, tries: &mut u32, deadline_ns: u64, now: u64) -> bool {
    let retry_after = response
        .headers()
        .get(header::RETRY_AFTER)
        .and_then(|v| v.to_str().ok()?.trim().parse().ok())
        .map(Duration::from_secs);
    let Some(wait) = retry_schedule(
        response.status(),
        tries,
        deadline_ns,
        now,
        retry_after,
        &mut rand::thread_rng(),
    ) else {
        return false;
    };
    tracing::warn!(path = %response.url().path(), attempt = *tries, "native endpoint answered 503; same operation resent in {wait:?}");
    tokio::time::sleep(wait).await;
    true
}
/// The wait before one more 503 resend, or `None`: a non-retryable (non-`503`) status;
/// `SAME_TRIES` are used up; or a wait would end at or past `deadline_ns`. The equal-jitter
/// ceiling doubles from `SAME_BACKOFF.0` to `SAME_BACKOFF.1`; waits are at least half that
/// ceiling, or a carried `Retry-After` when longer. A seeded `rng` drives the jitter and only the
/// supplied clocks (`now_ns`, `deadline_ns`) are read, so a test can read the whole schedule with
/// no sleep; a production send sleeps the computed wait.
pub fn retry_schedule(
    status: StatusCode,
    tries: &mut u32,
    deadline_ns: u64,
    now_ns: u64,
    retry_after: Option<Duration>,
    rng: &mut impl Rng,
) -> Option<Duration> {
    if status != StatusCode::SERVICE_UNAVAILABLE {
        return None;
    }
    if *tries + 1 >= SAME_TRIES {
        return None;
    }
    let (base, cap) = SAME_BACKOFF;
    let backoff = crate::backoff::equal_jittered(*tries, base, cap, rng);
    // Retry-After is a minimum, even when it exceeds the backoff cap.
    let wait = retry_after.map_or(backoff, |after| after.max(backoff));
    if now_ns.saturating_add(wait.as_nanos() as u64) >= deadline_ns {
        return None;
    }
    *tries += 1;
    Some(wait)
}
async fn wait_for_replay(path: &str, tries: &mut u32, deadline_ns: u64, now: u64) -> bool {
    let Some(wait) = retry_schedule(
        StatusCode::SERVICE_UNAVAILABLE,
        tries,
        deadline_ns,
        now,
        None,
        &mut rand::thread_rng(),
    ) else {
        return false;
    };
    tracing::warn!(%path, attempt = *tries, "native endpoint answered 503; same operation resent in {wait:?}");
    tokio::time::sleep(wait).await;
    true
}
/// Start and stop reports carry durable operation IDs. Resend their exact request on
/// explicit contention while the caller still owns its deadline and shutdown handling.
pub async fn phase_terminal_response(
    request: reqwest::RequestBuilder,
    endpoint: &str,
) -> Result<Response> {
    let response = send_terminal_report(request, endpoint).await?;
    if !response.status().is_success() {
        return Err(refused(response).await);
    }
    check_terminal_headers(response.headers())?;
    Ok(response)
}

async fn send_terminal_report(
    request: reqwest::RequestBuilder,
    endpoint: &str,
) -> Result<Response> {
    let mut tries = 0;
    loop {
        let next = request
            .try_clone()
            .ok_or_else(|| anyhow::anyhow!("terminal request body is not replayable"))?;
        let response = next
            .send()
            .await
            .map_err(|_| TransportFailed("phase terminal transport failed; disposition unknown"))?;
        if endpoint == "started" && response.status() == StatusCode::SERVICE_UNAVAILABLE {
            let (error, contention) = refusal(response).await;
            if contention && wait_for_replay(endpoint, &mut tries, u64::MAX, boot_ns()?).await {
                continue;
            }
            return Err(error);
        }
        if endpoint == "stopped" && retry_same(&response, &mut tries, u64::MAX, boot_ns()?).await {
            continue;
        }
        return Ok(response);
    }
}

fn check_terminal_headers(headers: &header::HeaderMap) -> Result<()> {
    let mut versions = headers.get_all("aq-phase-terminal-api-version").iter();
    ensure!(
        versions.next().is_some_and(|v| v == "1")
            && versions.next().is_none()
            && headers
                .get(header::CONTENT_TYPE)
                .is_some_and(|v| v == "application/json"),
        "phase terminal response version/type"
    );
    Ok(())
}
/// A read-only preparation fetch gives up only after `FETCH_TRIES` tries and `FETCH_SPAN`
/// (deadline permitting); its backoff (equal jitter) starts at 500 ms and is capped at 8 s.
pub const FETCH_TRIES: u32 = 5;
pub const FETCH_SPAN: Duration = Duration::from_secs(10);
pub const FETCH_BACKOFF: (Duration, Duration) =
    (Duration::from_millis(500), Duration::from_secs(8));
/// The wait before retry `attempt` (0-based) of a read-only fetch that failed with `e`, or None
/// when `e` is final: only 502/503/504, 408, 429 and transport failures are transient. A
/// `Retry-After` longer than the backoff is waited instead; one beyond the cap ends the retries.
pub fn fetch_retry_wait(e: &anyhow::Error, attempt: u32) -> Option<Duration> {
    let (base, cap) = FETCH_BACKOFF;
    let after = match e.downcast_ref::<HttpStatus>() {
        Some(HttpStatus(s, after)) if matches!(s.as_u16(), 408 | 429 | 502 | 503 | 504) => *after,
        Some(_) => return None,
        None => {
            e.downcast_ref::<TransportFailed>()?;
            None
        }
    };
    let backoff = crate::backoff::equal_jittered(attempt, base, cap, &mut rand::thread_rng());
    after.map_or(Some(backoff), |d| (d <= cap).then_some(d.max(backoff)))
}
/// Retries an idempotent read while it fails transiently, until it has had `FETCH_TRIES` tries
/// and `FETCH_SPAN` has passed, and only while the next wait ends before `deadline_ns` (R1: one
/// `503 overloaded` failed a whole attempt; R5: five fast tries did not outlast a restart).
pub async fn fetch_retried<T, F>(
    deadline_ns: u64,
    mut call: impl FnMut() -> F,
    now: impl Fn() -> Result<u64>,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let (mut attempt, started) = (0, tokio::time::Instant::now());
    loop {
        let e = match call().await {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        let ends = |w: &Duration| now().is_ok_and(|n| n + (w.as_nanos() as u64) < deadline_ns);
        let more = attempt + 1 < FETCH_TRIES || started.elapsed() < FETCH_SPAN;
        let wait = fetch_retry_wait(&e, attempt).filter(|w| more && ends(w));
        let Some(wait) = wait else {
            (attempt > 0).then(|| tracing::warn!(tries = attempt + 1, "{e:#}; not retried again"));
            return Err(e);
        };
        attempt += 1;
        tracing::warn!(attempt, "{e:#}; retrying in {wait:?}");
        tokio::time::sleep(wait).await;
    }
}

/// P19: the wait before an operation whose server was unreachable is resent, or None when
/// that wait would end at or past `deadline_ns`. Resending is safe: the request keeps its
/// operation id, so the server applies it once.
pub fn unreachable_wait(tries: &mut u32, deadline_ns: u64, now: u64) -> Option<Duration> {
    let (base, cap) = FETCH_BACKOFF;
    let wait = crate::backoff::equal_jittered(*tries, base, cap, &mut rand::thread_rng());
    (now.saturating_add(wait.as_nanos() as u64) < deadline_ns).then(|| {
        *tries += 1;
        wait
    })
}
/// How often a request the server refused with a retryable failure (`500 handler_error`,
/// `408`, `429`) is sent in all before the caller gets [`ResendsExhausted`].
pub const SERVER_FAILURE_TRIES: u32 = 6;
/// The resends after a retryable server failure ran out: the request was refused each time and
/// is still undelivered. The caller keeps the request and sends it again later.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResendsExhausted {
    pub tries: u32,
}
impl std::fmt::Display for ResendsExhausted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "request still refused after {} sends", self.tries)
    }
}
impl std::error::Error for ResendsExhausted {}
/// A refusal that says the server failed while handling the request, not that the request is
/// wrong: the same request may succeed when sent again.
pub fn server_failure(e: &anyhow::Error) -> bool {
    matches!(e.downcast_ref::<HttpStatus>(),
        Some(HttpStatus(s, _)) if matches!(s.as_u16(), 408 | 429 | 500))
}
/// P19: sends the same request until it is answered. A transport failure or a 502, 503 or 504
/// is resent until `deadline_ns` (`u64::MAX`: until the server acknowledges it). A retryable
/// server failure ([`server_failure`], e.g. `500 handler_error`) is resent with backoff at most
/// [`SERVER_FAILURE_TRIES`] sends in all; the last refusal then carries [`ResendsExhausted`].
pub async fn resend_while_unreachable<T, F>(
    deadline_ns: u64,
    mut call: impl FnMut() -> F,
    now: impl Fn() -> Result<u64>,
) -> Result<T>
where
    F: Future<Output = Result<T>>,
{
    let (mut tries, mut failures) = (0, 0);
    loop {
        let e = match call().await {
            Ok(value) => return Ok(value),
            Err(e) => e,
        };
        let unreachable = e.downcast_ref::<TransportFailed>().is_some()
            || matches!(e.downcast_ref::<HttpStatus>(),
                Some(HttpStatus(s, _)) if matches!(s.as_u16(), 502..=504));
        let failed = server_failure(&e);
        if failed {
            failures += 1;
            if failures >= SERVER_FAILURE_TRIES {
                tracing::warn!(tries = failures, "{e:#}; not resent again here");
                return Err(e.context(ResendsExhausted { tries: failures }));
            }
        }
        let wait = (unreachable || failed)
            .then(|| unreachable_wait(&mut tries, deadline_ns, now().ok()?))
            .flatten();
        let Some(wait) = wait else {
            return Err(if failed {
                e.context(ResendsExhausted { tries: failures })
            } else {
                e
            });
        };
        tracing::warn!(tries, "{e:#}; the same request is resent in {wait:?}");
        tokio::time::sleep(wait).await;
    }
}

/// Linux monotonic clock including suspended time.
pub fn boot_ns() -> Result<u64> {
    let mut time = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    ensure!(
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut time) } == 0,
        "boot clock unavailable"
    );
    let seconds = u64::try_from(time.tv_sec)?;
    let nanos = u64::try_from(time.tv_nsec)?;
    seconds
        .checked_mul(1_000_000_000)
        .and_then(|n| n.checked_add(nanos))
        .ok_or_else(|| anyhow::anyhow!("boot clock overflow"))
}

pub async fn body(mut response: Response, limit: usize) -> Result<zeroize::Zeroizing<Vec<u8>>> {
    ensure!(
        response.content_length().is_none_or(|n| n <= limit as u64),
        "native response size"
    );
    let mut bytes = zeroize::Zeroizing::new(Vec::new());
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| anyhow::anyhow!("native response read failed"))?
    {
        ensure!(
            chunk.len() <= limit.saturating_sub(bytes.len()),
            "native response size"
        );
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

/// On `POST /v1/worker/profiled/inventory-v2`: the digest (`sha256:<hex>`) of the template image
/// the node launches, as its sandbox daemon resolved it when the worker started. Absent = the
/// node's template is not present locally, or the worker predates the header. It travels beside
/// the pinned `InventoryV2` document, like `aq-node-slots` beside `Register`.
pub const SANDBOX_TEMPLATE_HEADER: &str = "aq-sandbox-template";
/// On `POST /v1/worker/profiled/inventory-v2`: the most bytes one attempt's sources (Home, read-only
/// projects and `/aq/git-source` together) may take in this node's sandbox, as decimal bytes: the
/// host's `max_workspace_bytes`, the bound staging enforces. A task whose source exceeds it fails
/// here. Absent = no sandbox executor, or the worker predates the header.
pub const SANDBOX_COPY_BOUND_HEADER: &str = "aq-sandbox-copy-bound";
/// On `POST /v1/worker/profiled/inventory-v2`: `1` when this node can run a task PostgreSQL (a
/// `project_environments` build whose sandbox daemon maps the runner and database accounts), `0`
/// when it cannot. Absent = the worker predates the header.
pub const TASK_POSTGRES_HEADER: &str = "aq-task-postgres";

/// Headers a node sends beside the pinned document of a profiled route, each on its own route
/// only: spec 0015's slot headers on `poll` and `register`, the launch template on inventories.
#[derive(Clone, Debug, Default)]
pub struct RouteHeaders(Vec<(&'static str, &'static str, header::HeaderValue)>);
impl RouteHeaders {
    /// Sends `name: value` on each request to `route`, replacing an earlier value; `None`, none.
    pub fn on(
        mut self,
        route: &'static str,
        name: &'static str,
        value: Option<header::HeaderValue>,
    ) -> Self {
        self.0.retain(|&(r, n, _)| (r, n) != (route, name));
        self.0.extend(value.map(|value| (route, name, value)));
        self
    }
    /// `request`, a request to `route`, with the headers that route carries.
    pub fn apply(&self, request: reqwest::RequestBuilder, route: &str) -> reqwest::RequestBuilder {
        let carried = self.0.iter().filter(|(r, ..)| *r == route);
        carried.fold(request, |request, (_, name, value)| {
            request.header(*name, value.clone())
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn route_headers_go_only_on_their_route_and_a_later_value_replaces_one() {
        let headers = |routes: &RouteHeaders, route| {
            let request = routes.apply(reqwest::Client::new().post("http://127.0.0.1:9"), route);
            request.build().unwrap().headers().clone()
        };
        let value = |v: &str| Some(header::HeaderValue::from_str(v).unwrap());
        let routes = RouteHeaders::default()
            .on("poll", "aq-node-slot", value("1"))
            .on("poll", "aq-node-slot", value("2"))
            .on("inventory-v2", SANDBOX_TEMPLATE_HEADER, value("sha256:c"));
        assert_eq!(headers(&routes, "poll").len(), 1);
        assert_eq!(headers(&routes, "poll")["aq-node-slot"], "2");
        assert_eq!(
            headers(&routes, "inventory-v2")[SANDBOX_TEMPLATE_HEADER],
            "sha256:c"
        );
        assert!(headers(&routes, "register").is_empty());
        let cleared = routes.on("inventory-v2", SANDBOX_TEMPLATE_HEADER, None);
        assert!(headers(&cleared, "inventory-v2").is_empty());
    }
    use std::sync::{
        Arc,
        atomic::{AtomicU32, Ordering},
    };
    /// Sends as the control callers do: the identical request again while `retry_same` says so.
    async fn send(url: &str) -> (StatusCode, u32) {
        let (mut tries, mut sends) = (0, 0);
        loop {
            let response = reqwest::Client::new()
                .post(url)
                .body("same")
                .send()
                .await
                .unwrap();
            sends += 1;
            if !retry_same(&response, &mut tries, u64::MAX, 0).await {
                return (response.status(), sends);
            }
        }
    }
    #[tokio::test]
    async fn a_503_is_resent_in_place_and_other_refusals_are_final() {
        use axum::{Router, extract::State, routing::post};
        let seen = Arc::new(AtomicU32::new(0));
        let contended = |State(seen): State<Arc<AtomicU32>>, body: String| async move {
            assert_eq!(body, "same");
            match seen.fetch_add(1, Ordering::SeqCst) {
                0 => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    r#"{"error":"overloaded","message":"row lock contended; retry the same operation"}"#,
                ),
                1 => (
                    StatusCode::SERVICE_UNAVAILABLE,
                    r#"{"kind":"failure","body":{"schema_version":1,"code":"unavailable","operation_id":null}}"#,
                ),
                _ => (StatusCode::OK, "{}"),
            }
        };
        let app = Router::new()
            .route("/proposal", post(contended))
            .route("/conflict", post(|| async { StatusCode::CONFLICT }))
            .route("/down", post(|| async { StatusCode::SERVICE_UNAVAILABLE }))
            .with_state(seen.clone());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(send(&format!("{base}/proposal")).await, (StatusCode::OK, 3));
        assert_eq!(
            send(&format!("{base}/conflict")).await,
            (StatusCode::CONFLICT, 1)
        );
        // Bounded: a server that stays unavailable ends the operation after SAME_TRIES sends.
        assert_eq!(
            send(&format!("{base}/down")).await,
            (StatusCode::SERVICE_UNAVAILABLE, SAME_TRIES)
        );
        // And never past the caller's send deadline.
        let response = reqwest::Client::new()
            .post(format!("{base}/down"))
            .send()
            .await
            .unwrap();
        assert!(!retry_same(&response, &mut 0, 1_000, 999).await);
    }
    #[tokio::test]
    async fn contended_start_and_stop_resend_identical_bytes_and_preserve_the_receipt() {
        for endpoint in ["started", "stopped"] {
            use axum::{Json, Router, extract::State, response::IntoResponse, routing::post};
            let calls = Arc::new(AtomicU32::new(0));
            let stop = |State(calls): State<Arc<AtomicU32>>,
                        headers: header::HeaderMap,
                        body: String| async move {
                assert_eq!(headers["aq-phase-terminal-api-version"], "1");
                assert_eq!(
                    body,
                    r#"{"operation_id":"synthetic-terminal","outcome":"success"}"#
                );
                if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                    return (
                        StatusCode::SERVICE_UNAVAILABLE,
                        Json(serde_json::json!({
                            "error": "overloaded",
                            "message": "row lock contended; retry the same operation"
                        })),
                    )
                        .into_response();
                }
                ([("aq-phase-terminal-api-version", "1")], Json("receipt")).into_response()
            };
            let app = Router::new()
                .route(&format!("/{endpoint}"), post(stop))
                .with_state(calls.clone());
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
            let url = format!("http://{}/{endpoint}", listener.local_addr().unwrap());
            let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
            let request = reqwest::Client::new()
                .post(url)
                .header("aq-phase-terminal-api-version", "1")
                .body(r#"{"operation_id":"synthetic-terminal","outcome":"success"}"#);
            let receipt = phase_terminal_response(request, endpoint).await.unwrap();
            assert_eq!(receipt.text().await.unwrap(), r#""receipt""#);
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            server.abort();
        }
    }
    /// R13: a Started report that got no answer counts as unreachable, so the run loop resends it.
    #[tokio::test]
    async fn an_unanswered_started_report_is_resent() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}/started", listener.local_addr().unwrap());
        let server = tokio::spawn(async move {
            let app = axum::Router::new().fallback(|| async {
                (
                    [("aq-phase-terminal-api-version", "1")],
                    axum::Json("receipt"),
                )
            });
            drop(listener.accept().await.unwrap()); // the outage
            axum::serve(listener, app).await.unwrap();
        });
        let sends = AtomicU32::new(0);
        let answer = resend_while_unreachable(
            u64::MAX,
            || {
                sends.fetch_add(1, Ordering::SeqCst);
                phase_terminal_response(reqwest::Client::new().post(&url).body("{}"), "started")
            },
            boot_ns,
        )
        .await
        .unwrap();
        assert_eq!(answer.text().await.unwrap(), r#""receipt""#);
        assert_eq!(sends.load(Ordering::SeqCst), 2);
        server.abort();
    }
    /// The owner's login age limit is refused by the server with a reason the node shows,
    /// on the attempt's material fetch (`refused`) and on the session lease alike.
    #[tokio::test]
    async fn a_stale_login_refusal_keeps_the_servers_reason() {
        use axum::{Json, Router, http::StatusCode as Status, routing::post};
        const REASON: &str = "codex_login_stale: stored Codex login is 10 days old (limit 7): import your current login";
        let stale = || async {
            let body = serde_json::json!({"error": "conflict", "message": REASON});
            (Status::CONFLICT, Json(body))
        };
        let other = || async {
            let body = serde_json::json!({"error": "conflict", "message": "private material delivery is not currently authorized"});
            (Status::CONFLICT, Json(body))
        };
        let id = uuid::Uuid::from_u128(7);
        let app = Router::new()
            .route("/stale", post(stale))
            .route("/other", post(other))
            .route(&format!("/v1/worker/manual-agents/{id}/login"), post(stale));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let post = |path: &'static str| {
            reqwest::Client::new()
                .post(format!("{origin}{path}"))
                .send()
        };
        let error = refused(post("/stale").await.unwrap()).await;
        assert_eq!(
            format!("{error:#}"),
            format!("{REASON}: native endpoint returned 409 Conflict")
        );
        assert_eq!(
            error.downcast_ref::<HttpStatus>().unwrap().0,
            StatusCode::CONFLICT
        );
        let error = refused(post("/other").await.unwrap()).await;
        assert_eq!(error.to_string(), "native endpoint returned 409 Conflict");
        let link =
            crate::link::ServerLink::new(&origin, "node-credential-0123456789", None).unwrap();
        assert_eq!(
            link.session_login(id).await.unwrap_err().to_string(),
            REASON
        );
    }
    /// A `500 handler_error` is resent with backoff and a bounded number of sends; when it
    /// persists the caller gets the refusal tagged [`ResendsExhausted`]. Other refusals stay final.
    #[tokio::test(start_paused = true)]
    async fn a_500_handler_error_is_resent_with_bounded_backoff() {
        let refuse = |status: u16| {
            Err::<(), _>(anyhow::Error::from(HttpStatus(
                StatusCode::from_u16(status).unwrap(),
                None,
            )))
        };
        let sends = AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let recovered = resend_while_unreachable(
            u64::MAX,
            || {
                let n = sends.fetch_add(1, Ordering::SeqCst);
                async move { if n < 2 { refuse(500) } else { Ok(()) } }
            },
            || Ok(0),
        )
        .await;
        assert!(recovered.is_ok());
        assert_eq!(sends.load(Ordering::SeqCst), 3);
        assert!(
            started.elapsed() >= FETCH_BACKOFF.0 / 2,
            "resends wait between sends"
        );

        let sends = AtomicU32::new(0);
        let started = tokio::time::Instant::now();
        let e = resend_while_unreachable(
            u64::MAX,
            || {
                sends.fetch_add(1, Ordering::SeqCst);
                async { refuse(500) }
            },
            || Ok(0),
        )
        .await
        .unwrap_err();
        assert_eq!(sends.load(Ordering::SeqCst), SERVER_FAILURE_TRIES);
        assert_eq!(
            e.downcast_ref::<ResendsExhausted>(),
            Some(&ResendsExhausted {
                tries: SERVER_FAILURE_TRIES
            })
        );
        assert!(server_failure(&e), "the refusal itself is kept");
        let most = FETCH_BACKOFF.1 * SERVER_FAILURE_TRIES;
        assert!(
            started.elapsed() <= most,
            "bounded: {:?}",
            started.elapsed()
        );

        let sends = AtomicU32::new(0);
        let e = resend_while_unreachable(
            u64::MAX,
            || {
                sends.fetch_add(1, Ordering::SeqCst);
                async { refuse(400) }
            },
            || Ok(0),
        )
        .await
        .unwrap_err();
        assert_eq!(sends.load(Ordering::SeqCst), 1);
        assert!(e.downcast_ref::<ResendsExhausted>().is_none());
    }
}

#[cfg(test)]
mod admission_race_tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn admission_race_requires_conflict_and_exact_structured_code_or_legacy_reason() {
        for (code, reason, expected) in [
            (
                "pinned_phase_execution_inputs_changed",
                "pinned phase execution inputs changed",
                AdmissionRace::PinnedPhaseInputsChanged,
            ),
            (
                "capability_snapshot_changed",
                "capability snapshot changed",
                AdmissionRace::CapabilitySnapshotChanged,
            ),
        ] {
            for payload in [
                json!({"code":code}),
                json!({"error":code}),
                json!({"code":"Conflict","reason":reason}),
                json!({"error":"conflict","message":reason}),
            ] {
                assert_eq!(
                    AdmissionRace::from_payload(StatusCode::CONFLICT, &payload),
                    Some(expected)
                );
                assert_eq!(
                    AdmissionRace::from_payload(StatusCode::BAD_REQUEST, &payload),
                    None
                );
            }
            assert_eq!(
                AdmissionRace::from_payload(
                    StatusCode::CONFLICT,
                    &json!({"code":"unrelated","reason":reason})
                ),
                None
            );
            assert_eq!(
                AdmissionRace::from_payload(
                    StatusCode::CONFLICT,
                    &json!({"message":format!("prefix {reason}")})
                ),
                None
            );
        }
    }
}
