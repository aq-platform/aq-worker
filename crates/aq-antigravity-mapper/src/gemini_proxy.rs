//! Runner-held Gemini API forwarding (SBX7). The agent sees only a derived
//! per-attempt capability; this listener swaps it for the provider key and
//! forwards only model-generation paths to the fixed upstream origin.
mod policy;
mod request;
mod response;
use crate::{CAPABILITY_PREFIX, is_capability};
use anyhow::{Result, ensure};
use reqwest::{
    Url,
    header::{HeaderMap, HeaderName, HeaderValue},
};
use std::{
    fmt::Write as _,
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::Path,
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, UnixListener},
    sync::{Semaphore, watch},
    task::{JoinHandle, JoinSet},
};
use zeroize::Zeroizing;

pub const GEMINI_UPSTREAM: &str = "https://generativelanguage.googleapis.com";
const MAX_HEAD: usize = 16384;
const MAX_BODY: usize = 4 * 1024 * 1024;
const MAX_RESPONSE: usize = 16 * 1024 * 1024;
/// One model turn streams for minutes; the whole exchange stays bounded.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);
const KEY_HEADER: &str = "x-goog-api-key";
const METHODS: [&str; 3] = ["streamGenerateContent", "generateContent", "countTokens"];

struct State {
    origin: Url,
    key: Zeroizing<String>,
    capability: Zeroizing<String>,
    client: reqwest::Client,
    authority: String,
}

pub struct GeminiApiProxy {
    origin: String,
    capability: Zeroizing<String>,
    stop: watch::Sender<bool>,
    task: Option<JoinHandle<()>>,
}

impl GeminiApiProxy {
    pub async fn tcp(origin: Url, key: Zeroizing<String>) -> Result<Self> {
        let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await?;
        let authority = listener.local_addr()?.to_string();
        Self::start(origin, key, authority, Listener::Tcp(listener))
    }

    pub fn unix(key: &[u8], directory: &Path, authority: &str) -> Result<Self> {
        let key = parse_key(key)?;
        let listener = bind_attempt_socket(directory, crate::docker_local::SOCKET)?;
        Self::start(
            Url::parse(GEMINI_UPSTREAM)?,
            key,
            authority.to_owned(),
            Listener::Unix(listener),
        )
    }

    fn start(
        origin: Url,
        key: Zeroizing<String>,
        authority: String,
        listener: Listener,
    ) -> Result<Self> {
        ensure!(
            origin.username().is_empty()
                && origin.password().is_none()
                && origin.path() == "/"
                && origin.query().is_none()
                && origin.fragment().is_none(),
            "Gemini proxy requires fixed origin"
        );
        let mut capability = Zeroizing::new(String::from(CAPABILITY_PREFIX));
        for byte in rand::random::<[u8; 32]>() {
            write!(capability, "{byte:02x}")?;
        }
        debug_assert!(is_capability(&capability));
        let client = reqwest::Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(10))
            .timeout(REQUEST_TIMEOUT)
            .build()?;
        let state = Arc::new(State {
            origin,
            key,
            capability: capability.clone(),
            client,
            authority: authority.clone(),
        });
        let (stop, stopped) = watch::channel(false);
        let task = tokio::spawn(serve(listener, state, stopped));
        Ok(Self {
            origin: format!("http://{authority}"),
            capability,
            stop,
            task: Some(task),
        })
    }
    pub fn origin(&self) -> &str {
        &self.origin
    }
    /// The per-attempt value the agent presents as `GEMINI_API_KEY`.
    pub fn local_capability(&self) -> &str {
        &self.capability
    }
    pub async fn stop(mut self) -> Result<()> {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            task.await?;
        }
        Ok(())
    }
}

pub(crate) fn bind_attempt_socket(directory: &Path, name: &str) -> Result<UnixListener> {
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(directory)?;
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == 0o700,
        "Antigravity forwarding requires an owner-only transcript directory"
    );
    // Bind relative to the opened directory to fit long node state paths.
    let socket = format!("/proc/self/fd/{}/{name}", dir.as_raw_fd());
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

impl Drop for GeminiApiProxy {
    fn drop(&mut self) {
        let _ = self.stop.send(true);
        if let Some(task) = self.task.take() {
            task.abort();
        }
    }
}

pub fn parse_key(bytes: &[u8]) -> Result<Zeroizing<String>> {
    let key = std::str::from_utf8(bytes)
        .map_err(|_| anyhow::anyhow!("invalid Gemini key file"))?
        .trim();
    ensure!(
        !key.is_empty()
            && key.len() <= 512
            && key
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_'),
        "invalid Gemini key file"
    );
    Ok(Zeroizing::new(key.to_owned()))
}
enum Listener {
    Tcp(TcpListener),
    Unix(UnixListener),
}
trait ProxyStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> ProxyStream for T {}

impl Listener {
    async fn accept(&self) -> std::io::Result<Option<Box<dyn ProxyStream>>> {
        match self {
            Self::Tcp(listener) => {
                let (stream, peer) = listener.accept().await?;
                Ok(peer
                    .ip()
                    .is_loopback()
                    .then(|| Box::new(stream) as Box<dyn ProxyStream>))
            }
            Self::Unix(listener) => {
                let (stream, _) = listener.accept().await?;
                Ok(Some(Box::new(stream)))
            }
        }
    }
}

async fn serve(listener: Listener, state: Arc<State>, mut stopped: watch::Receiver<bool>) {
    let slots = Arc::new(Semaphore::new(16));
    let mut requests = JoinSet::new();
    loop {
        tokio::select! {
            biased;
            _ = stopped.changed() => break,
            Some(_) = requests.join_next(), if !requests.is_empty() => {},
            incoming = listener.accept() => {
                let Ok(stream) = incoming else { break };
                let Some(mut stream) = stream else { continue };
                let Ok(slot) = slots.clone().try_acquire_owned() else { continue };
                let state = state.clone();
                requests.spawn(async move {
                    let _slot = slot;
                    let result = tokio::time::timeout(REQUEST_TIMEOUT + Duration::from_secs(5), forward(&state, &mut stream)).await;
                    match result {
                        Ok(Ok(bytes)) => { let _ = tokio::time::timeout(Duration::from_secs(5), stream.write_all(&bytes)).await; }
                        _ => { let _ = tokio::time::timeout(Duration::from_secs(1), stream.write_all(b"HTTP/1.1 502 Bad Gateway\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")).await; }
                    }
                });
            }
        }
    }
}
async fn forward(state: &State, socket: &mut (impl AsyncReadExt + Unpin)) -> Result<Vec<u8>> {
    let (target, headers, length) = request::read(state, socket).await?;
    let mut body = vec![0; length];
    socket.read_exact(&mut body).await?;
    let url = Url::parse(&format!(
        "{}{}",
        state.origin.as_str().trim_end_matches('/'),
        target
    ))?;
    ensure!(
        url.origin() == state.origin.origin(),
        "Gemini upstream authority changed"
    );
    let response = state
        .client
        .post(url)
        .headers(headers)
        .body(body)
        .send()
        .await?;
    response::encode(state, response).await
}
