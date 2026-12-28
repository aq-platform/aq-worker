//! HTTPS transport for the Google login route. TLS stays end-to-end.
use anyhow::{Context, Result, ensure};
use rustls::server::Acceptor;
use std::{net::Ipv4Addr, path::Path, time::Duration};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt, copy_bidirectional},
    net::{TcpStream, UnixStream},
    task::{JoinHandle, JoinSet},
    time::timeout,
};

pub const SOCKET: &str = "antigravity-login.sock";
pub const ENDPOINTS: [(&str, Ipv4Addr); 2] = [
    (
        "daily-cloudcode-pa.googleapis.com",
        Ipv4Addr::new(127, 0, 0, 2),
    ),
    ("oauth2.googleapis.com", Ipv4Addr::new(127, 0, 0, 3)),
];
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_HELLO: usize = 64 * 1024;

/// Container settings of a sandbox that serves the login routes itself.
pub fn confine(host_config: &mut serde_json::Value) {
    host_config["ExtraHosts"] =
        serde_json::json!(ENDPOINTS.map(|(host, addr)| format!("{host}:{addr}")));
    // The routes listen on loopback port 443 without capabilities; Podman, unlike
    // Docker, leaves the unprivileged port floor at 1024 in a new network namespace.
    host_config["Sysctls"] = serde_json::json!({ "net.ipv4.ip_unprivileged_port_start": "0" });
}

pub struct LoginEgress(JoinHandle<()>);

impl LoginEgress {
    pub fn start(directory: &Path) -> Result<Self> {
        let listener = crate::gemini_proxy::bind_attempt_socket(directory, SOCKET)?;
        Ok(Self(tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    peer = listener.accept(), if connections.len() < 16 => {
                        let Ok((stream, _)) = peer else { break };
                        connections.spawn(serve(stream));
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                }
            }
        })))
    }
}

impl Drop for LoginEgress {
    fn drop(&mut self) {
        self.0.abort();
    }
}

async fn serve(mut client: UnixStream) -> Result<()> {
    let (host, hello) = timeout(HANDSHAKE_TIMEOUT, destination(&mut client)).await??;
    let mut upstream = timeout(HANDSHAKE_TIMEOUT, TcpStream::connect((host, 443))).await??;
    upstream.write_all(&hello).await?;
    copy_bidirectional(&mut client, &mut upstream).await?;
    Ok(())
}

async fn destination(client: &mut UnixStream) -> Result<(&'static str, Vec<u8>)> {
    let index = client.read_u8().await?;
    let &(host, _) = ENDPOINTS
        .get(usize::from(index))
        .context("Antigravity egress host refused")?;
    Ok((host, client_hello(client, host).await?))
}

async fn client_hello(client: &mut UnixStream, host: &str) -> Result<Vec<u8>> {
    let mut acceptor = Acceptor::default();
    let mut hello = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let len = client.read(&mut chunk).await?;
        ensure!(
            len != 0 && hello.len() + len <= MAX_HELLO,
            "incomplete TLS ClientHello"
        );
        hello.extend_from_slice(&chunk[..len]);
        let mut tls = &chunk[..len];
        while !tls.is_empty() {
            ensure!(acceptor.read_tls(&mut tls)? != 0, "TLS ClientHello refused");
            if let Some(accepted) = acceptor.accept().map_err(|(error, _)| error)? {
                ensure!(
                    accepted.client_hello().server_name() == Some(host),
                    "Antigravity TLS server name refused"
                );
                return Ok(hello);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::{ClientConfig, ClientConnection, RootCertStore, pki_types::ServerName};
    use std::sync::Arc;

    #[tokio::test]
    async fn antigravity_egress_requires_an_allowed_route_and_matching_tls_host() {
        let config = Arc::new(
            ClientConfig::builder()
                .with_root_certificates(RootCertStore::empty())
                .with_no_client_auth(),
        );
        for (route, host, allowed) in [
            (0, ENDPOINTS[0].0, true),
            (1, ENDPOINTS[1].0, true),
            (0, ENDPOINTS[1].0, false),
            (0, "play.googleapis.com", false),
            (1, "accounts.google.com", false),
            (2, ENDPOINTS[0].0, false),
        ] {
            let server_name = ServerName::try_from(host).unwrap();
            let mut tls = ClientConnection::new(config.clone(), server_name).unwrap();
            let mut hello = Vec::new();
            tls.write_tls(&mut hello).unwrap();
            let (mut writer, mut reader) = UnixStream::pair().unwrap();
            writer.write_u8(route).await.unwrap();
            writer.write_all(&hello).await.unwrap();
            writer.shutdown().await.unwrap();
            let request = destination(&mut reader).await;
            assert_eq!(request.is_ok(), allowed);
            if let Ok((target, forwarded)) = request {
                assert_eq!(target, host);
                assert_eq!(forwarded, hello);
            }
        }
    }
}
