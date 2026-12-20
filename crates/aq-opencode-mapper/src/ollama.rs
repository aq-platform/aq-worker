//! OpenCode on a node's local Ollama server: no credential and no login lease.
//!
//! The node names its Ollama endpoint (`executor.settings.opencode.ollama`,
//! loopback or link-local only). Inside the sandbox OpenCode reaches
//! `127.0.0.1:11434` ([`SANDBOX_ROUTE`]), the sandbox's own loopback, where a
//! bridge started before the runner ([`with_bridge`]) relays each connection
//! to [`SOCKET`] in the attempt's owner-only transcript mount. On the node,
//! [`NodeRelay`] accepts on that socket and connects only to the configured
//! endpoint. No host port is published and the sandbox gains no other route.
use crate::{OpenCodeRoute, docker_local::OPENCODE_HOME, magnitude};
use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};
use std::{
    net::{Ipv4Addr, SocketAddrV4},
    os::{
        fd::AsRawFd,
        unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt},
    },
    path::{Path, PathBuf},
};
use tokio::{
    io::copy_bidirectional,
    net::{TcpStream, UnixListener},
    task::{JoinHandle, JoinSet},
};

/// The provider id an offer names for this route.
pub const PROVIDER: &str = "ollama";
/// The port OpenCode reaches on the sandbox's own loopback.
pub const SANDBOX_PORT: u16 = 11434;
/// OpenCode's route inside the sandbox.
pub const SANDBOX_ROUTE: OpenCodeRoute = OpenCodeRoute::Ollama {
    host: Ipv4Addr::LOCALHOST,
    port: SANDBOX_PORT,
};
/// The relay socket, in the transcript mount (`<OPENCODE_HOME>/events`).
pub const SOCKET: &str = "ollama.sock";
/// The private material of an Ollama attempt: an empty OpenCode credential
/// store, so the fixed runner's `auth.json` holds no login at all.
pub const MATERIAL: &[u8] = b"{}";
/// The inventory qualification key a node advertises only with an endpoint.
pub const QUALIFICATION: &str = "opencode-ollama";
const MAX_CONNECTIONS: usize = 16;

/// A node's Ollama endpoint. The origin rule of [`OpenCodeRoute::Ollama`]
/// holds here too: loopback or link-local, never a name or a routable address,
/// so the relay cannot be pointed at another host.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "SocketAddrV4", into = "SocketAddrV4")]
pub struct OllamaEndpoint(SocketAddrV4);

impl TryFrom<SocketAddrV4> for OllamaEndpoint {
    type Error = anyhow::Error;
    fn try_from(addr: SocketAddrV4) -> Result<Self> {
        ensure!(
            addr.port() > 0 && (addr.ip().is_loopback() || addr.ip().is_link_local()),
            "OpenCode Ollama endpoint must be a loopback or link-local address with a port"
        );
        Ok(Self(addr))
    }
}

impl From<OllamaEndpoint> for SocketAddrV4 {
    fn from(endpoint: OllamaEndpoint) -> Self {
        endpoint.0
    }
}

/// Both endpoints share the existing local, credential-free transport.
#[derive(Clone, Copy, Debug)]
pub struct Endpoints {
    pub ollama: OllamaEndpoint,
    pub magnitude: Option<magnitude::Endpoint>,
}

/// A driver receives exactly one destination. Keep legacy Ollama addresses
/// byte-compatible and bind Magnitude to the attempt's model.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
pub enum Target {
    Ollama(OllamaEndpoint),
    Magnitude {
        endpoint: magnitude::Endpoint,
        model: String,
    },
}
impl From<OllamaEndpoint> for Target {
    fn from(value: OllamaEndpoint) -> Self {
        Self::Ollama(value)
    }
}

/// The transcript mount target of an OpenCode attempt.
pub fn transcript_dir() -> String {
    format!("{OPENCODE_HOME}/events")
}

/// The fixed runner with the in-sandbox bridge in front when `ollama` is set.
/// The bridge is the template's Node (`/opt/aq/node`), listening on the
/// sandbox's loopback only; the runner starts once it listens.
pub fn with_bridge(runner: &str, ollama: bool) -> String {
    if !ollama {
        return runner.to_owned();
    }
    let script = concat!(
        r#"const net=require("net"),fs=require("fs");const[s,r]=process.argv.slice(1);"#,
        r#"net.createServer(c=>{const u=net.connect(s);const e=()=>{c.destroy();u.destroy()};"#,
        r#"c.on("error",e);u.on("error",e);c.pipe(u);u.pipe(c)})"#,
    );
    format!(
        "b={dir}/{SOCKET}; r=/tmp/aq-ollama-bridge.ready; rm -f \"$r\"\n\
         [ -S \"$b\" ] || {{ echo \"aq-runner: Ollama relay socket missing\"; exit 94; }}\n\
         /opt/aq/node/bin/node -e '{script}.listen({SANDBOX_PORT},\"127.0.0.1\",()=>fs.writeFileSync(r,\"\"))' \"$b\" \"$r\" &\n\
         for _ in $(seq 200); do [ -e \"$r\" ] && break; sleep 0.05; done\n\
         [ -e \"$r\" ] || {{ echo \"aq-runner: Ollama bridge not listening\"; exit 94; }}\n\
         {runner}",
        dir = transcript_dir(),
    )
}

/// The node half of the route: accepts on [`SOCKET`] in the attempt's
/// transcript directory and connects each stream to the endpoint only.
pub struct NodeRelay(JoinHandle<()>);

impl NodeRelay {
    /// `transcript` is the driver's transcript mount (node directory, target).
    pub fn start(
        transcript: Option<&(PathBuf, String)>,
        target: impl Into<Target>,
    ) -> Result<Self> {
        #[derive(Clone)]
        enum Destination {
            Ollama(SocketAddrV4),
            Magnitude(std::sync::Arc<magnitude::relay::Relay>),
        }
        let endpoint = match target.into() {
            Target::Ollama(addr) => Destination::Ollama(addr.0),
            Target::Magnitude { endpoint, model } => {
                Destination::Magnitude(magnitude::relay::Relay::new(endpoint, model)?)
            }
        };
        let (directory, target) = transcript.context("OpenCode transcript mount absent")?;
        ensure!(
            *target == transcript_dir(),
            "OpenCode Ollama relay requires the OpenCode transcript mount"
        );
        let listener = bind(directory)?;
        Ok(Self(tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    peer = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                        let Ok((mut client, _)) = peer else { break };
                        let endpoint = endpoint.clone();
                        connections.spawn(async move {
                            match endpoint {
                                Destination::Ollama(addr) => if let Ok(mut upstream) = TcpStream::connect(addr).await {
                                    let _ = copy_bidirectional(&mut client, &mut upstream).await;
                                },
                                Destination::Magnitude(relay) => relay.serve(client).await,
                            }
                        });
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        })))
    }
}

impl Drop for NodeRelay {
    fn drop(&mut self) {
        self.0.abort();
    }
}

/// Binds [`SOCKET`] 0600 in an owner-only directory, relative to the opened
/// directory so long node state paths fit.
fn bind(directory: &Path) -> Result<UnixListener> {
    let dir = std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_DIRECTORY)
        .open(directory)?;
    let meta = dir.metadata()?;
    ensure!(
        meta.uid() == unsafe { libc::geteuid() } && meta.mode() & 0o777 == 0o700,
        "OpenCode Ollama relay requires an owner-only transcript directory"
    );
    let socket = format!("/proc/self/fd/{}/{SOCKET}", dir.as_raw_fd());
    let listener = UnixListener::bind(&socket)?;
    std::fs::set_permissions(socket, std::fs::Permissions::from_mode(0o600))?;
    Ok(listener)
}

#[cfg(test)]
mod tests;
