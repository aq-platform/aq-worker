//! P19: a loopback front that reads and then drops its first `drops` connections, as a
//! restarting server does, and relays every later connection to the real peer.
use std::{
    net::SocketAddr,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};
use tokio::{io::AsyncReadExt, net::TcpListener, task::JoinHandle};

pub struct DroppingFront {
    pub addr: SocketAddr,
    /// Connections accepted, dropped ones included.
    pub connections: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}
impl DroppingFront {
    pub async fn new(target: SocketAddr, drops: usize) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let seen = connections.clone();
        let task = tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                if seen.fetch_add(1, Ordering::SeqCst) < drops {
                    let _ = socket.read(&mut [0; 1024]).await;
                    continue; // dropped unanswered
                }
                tokio::spawn(async move {
                    let mut peer = tokio::net::TcpStream::connect(target).await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut socket, &mut peer).await;
                });
            }
        });
        Self {
            addr,
            connections,
            task,
        }
    }
    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }
}
impl Drop for DroppingFront {
    fn drop(&mut self) {
        self.task.abort();
    }
}
