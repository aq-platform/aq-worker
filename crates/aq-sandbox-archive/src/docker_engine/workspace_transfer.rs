//! Disk-backed workspace HTTP bodies. Ordinary JSON and artifact calls retain
//! their independent byte bounds and buffered transport contract.
use super::*;
use std::{
    pin::Pin,
    task::{Context, Poll},
};
use tokio::io::{AsyncRead, AsyncWriteExt, ReadBuf};

pub struct WorkspaceRequest {
    pub path: String,
    pub upload: Option<tempfile::NamedTempFile>,
}
#[derive(Debug)]
pub struct WorkspaceResponse {
    pub status: u16,
    /// A complete response archive, positioned at the beginning.
    pub archive: tempfile::NamedTempFile,
}
use std::sync::{
    Arc,
    atomic::{AtomicU64, Ordering},
};
struct FileBody(tokio::fs::File, Arc<AtomicU64>);
impl hyper::body::Body for FileBody {
    type Data = Bytes;
    type Error = std::io::Error;
    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<hyper::body::Frame<Bytes>, Self::Error>>> {
        let mut bytes = [0; 64 * 1024];
        let mut buf = ReadBuf::new(&mut bytes);
        match Pin::new(&mut self.0).poll_read(cx, &mut buf) {
            Poll::Pending => Poll::Pending,
            Poll::Ready(Err(e)) => Poll::Ready(Some(Err(e))),
            Poll::Ready(Ok(())) if buf.filled().is_empty() => Poll::Ready(None),
            Poll::Ready(Ok(())) => {
                self.1
                    .fetch_add(buf.filled().len() as u64, Ordering::Relaxed);
                Poll::Ready(Some(Ok(hyper::body::Frame::data(Bytes::copy_from_slice(
                    buf.filled(),
                )))))
            }
        }
    }
}
impl UnixSocketTransport {
    pub(super) async fn transfer_workspace(
        &self,
        request: WorkspaceRequest,
    ) -> Result<WorkspaceResponse, TransportError> {
        let progress = Arc::new(AtomicU64::new(0));
        let transfer = self.transfer_workspace_inner(request, progress.clone());
        tokio::pin!(transfer);
        let mut last = 0;
        loop {
            tokio::select! {
                result=&mut transfer=>return result,
                _=tokio::time::sleep(Duration::from_secs(60))=> {
                    let now=progress.load(Ordering::Relaxed);
                    if now==last {return Err(TransportError::io("workspace transfer made no progress for 60 seconds; check sandbox daemon and storage"));}
                    last=now;
                }
            }
        }
    }
    async fn transfer_workspace_inner(
        &self,
        request: WorkspaceRequest,
        progress: Arc<AtomicU64>,
    ) -> Result<WorkspaceResponse, TransportError> {
        let stream = tokio::net::UnixStream::connect(&self.socket)
            .await
            .map_err(TransportError::io)?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(TransportError::io)?;
        // Aborting on cancellation also drops the body file held by the connection.
        struct Connection(tokio::task::JoinHandle<()>);
        impl Drop for Connection {
            fn drop(&mut self) {
                self.0.abort();
            }
        }
        let _connection = Connection(tokio::spawn(async move {
            let _ = connection.await;
        }));
        let upload = request.upload.is_some();
        let file = match request.upload.as_ref() {
            Some(file) => file.reopen().map_err(TransportError::io)?,
            None => tempfile::tempfile().map_err(TransportError::io)?,
        };
        let len = file.metadata().map_err(TransportError::io)?.len();
        let http = hyper::Request::builder()
            .method(if upload {
                hyper::Method::PUT
            } else {
                hyper::Method::GET
            })
            .uri(&request.path)
            .header(hyper::header::HOST, "docker")
            .header(hyper::header::CONTENT_TYPE, "application/x-tar")
            .header(hyper::header::CONTENT_LENGTH, len)
            .body(FileBody(tokio::fs::File::from_std(file), progress.clone()))
            .map_err(TransportError::io)?;
        let response = sender
            .send_request(http)
            .await
            .map_err(TransportError::io)?;
        let status = response.status().as_u16();
        let archive = tempfile::NamedTempFile::new()
            .map_err(|e| TransportError::io(format!("create workspace staging file: {e}")))?;
        let mut output = tokio::fs::File::from_std(archive.reopen().map_err(TransportError::io)?);
        let mut body = response.into_body();
        let mut error_bytes = 0;
        while let Some(frame) = body.frame().await {
            let frame = frame.map_err(TransportError::io)?;
            if let Ok(bytes) = frame.into_data() {
                progress.fetch_add(bytes.len() as u64, Ordering::Relaxed);
                // Only successful downloads are unbounded; daemon errors stay bounded.
                if upload || status != 200 {
                    error_bytes += bytes.len();
                    if error_bytes > 64 * 1024 {
                        break;
                    }
                } else {
                    output.write_all(&bytes).await.map_err(|e| {
                        TransportError::io(format!(
                            "stage workspace transfer (check temporary storage): {e}"
                        ))
                    })?;
                }
            }
        }
        output.flush().await.map_err(TransportError::io)?;
        Ok(WorkspaceResponse { status, archive })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{tar::spool, workspace};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};

    /// A disposable daemon fixture. Both sides stream; the daemon never stores
    /// an archive in RAM, so RSS measurements cover the actual Unix HTTP path.
    async fn roundtrip(size: u64) {
        let root = tempfile::tempdir().unwrap();
        let source = root.path().join("source");
        let target = root.path().join("target");
        std::fs::create_dir(&source).unwrap();
        std::fs::create_dir(&target).unwrap();
        let mut file = std::fs::File::create(source.join("single")).unwrap();
        std::io::copy(
            &mut std::io::Read::take(std::io::repeat(9), size),
            &mut file,
        )
        .unwrap();
        std::fs::create_dir(source.join("tree")).unwrap();
        for i in 0..8 {
            let mut file = std::fs::File::create(source.join(format!("tree/{i}"))).unwrap();
            std::io::copy(
                &mut std::io::Read::take(std::io::repeat(i), size / 8),
                &mut file,
            )
            .unwrap();
        }
        let entries = workspace::collect_streamed(&source).unwrap();
        let upload = spool::archive("work", &entries, &|_| 0).unwrap();
        let archive_bytes = upload.as_file().metadata().unwrap().len();
        let socket = root.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let daemon = tokio::spawn(async move {
            let stored = tempfile::NamedTempFile::new().unwrap();
            for step in 0..2 {
                let (stream, _) = listener.accept().await.unwrap();
                let mut stream = BufReader::new(stream);
                let mut line = String::new();
                stream.read_line(&mut line).await.unwrap();
                assert!(line.starts_with(if step == 0 { "PUT " } else { "GET " }));
                let mut length = 0;
                loop {
                    line.clear();
                    stream.read_line(&mut line).await.unwrap();
                    if line == "\r\n" {
                        break;
                    }
                    if let Some(n) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                        length = n.trim().parse::<u64>().unwrap();
                    }
                }
                if step == 0 {
                    assert_eq!(length, archive_bytes);
                    let mut file = tokio::fs::File::from_std(stored.reopen().unwrap());
                    assert_eq!(
                        tokio::io::copy(&mut (&mut stream).take(length), &mut file)
                            .await
                            .unwrap(),
                        length
                    );
                    file.flush().await.unwrap();
                    stream
                        .get_mut()
                        .write_all(
                            b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
                        )
                        .await
                        .unwrap();
                } else {
                    let header = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {archive_bytes}\r\nConnection: close\r\n\r\n"
                    );
                    stream.get_mut().write_all(header.as_bytes()).await.unwrap();
                    let mut file = tokio::fs::File::from_std(stored.reopen().unwrap());
                    tokio::io::copy(&mut file, stream.get_mut()).await.unwrap();
                }
                stream.get_mut().shutdown().await.unwrap();
            }
        });
        let client = UnixSocketTransport::new(socket);
        assert_eq!(
            client
                .workspace(WorkspaceRequest {
                    path: "/upload".into(),
                    upload: Some(upload)
                })
                .await
                .unwrap()
                .status,
            200
        );
        let downloaded = client
            .workspace(WorkspaceRequest {
                path: "/download".into(),
                upload: None,
            })
            .await
            .unwrap();
        assert_eq!(downloaded.status, 200);
        let decoded = spool::read(downloaded.archive.as_file(), true, Some("work")).unwrap();
        workspace::sync_tree(&target, &decoded).unwrap();
        assert!(workspace::sync_tree(&target, &decoded).unwrap().is_empty());
        let returned = workspace::collect_streamed(&target).unwrap();
        assert_eq!(entries.len(), returned.len());
        for (a, b) in entries.iter().zip(&returned) {
            assert!(spool::same(a, b));
        }
        daemon.await.unwrap();
        println!(
            "single_bytes={size} tree_bytes={} total_bytes={} archive_bytes={archive_bytes} chunk_bytes=65536 hashes=match retry_writes=0",
            size / 8 * 8,
            size + size / 8 * 8
        );
    }
    #[tokio::test]
    async fn ordinary_small_workspaces_stream_over_unix_http() {
        roundtrip(1024).await;
    }

    /// Use two separate invocations of this existing test binary to measure RSS.
    #[tokio::test]
    #[ignore = "explicit separate-process memory measurement"]
    async fn workspace_streaming_memory_probe() {
        let size = std::env::var("AQ_STREAM_FIXTURE_BYTES")
            .unwrap()
            .parse()
            .unwrap();
        roundtrip(size).await;
    }

    #[tokio::test]
    async fn cancellation_removes_partial_download_and_stops_connection() {
        const CHILD: &str = "AQ_STREAM_CANCEL_CHILD";
        if std::env::var_os(CHILD).is_none() {
            let staging = tempfile::tempdir().unwrap();
            let status=std::process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact","docker_engine::workspace_transfer::tests::cancellation_removes_partial_download_and_stops_connection","--nocapture"])
                .env(CHILD,"1").env("TMPDIR",staging.path()).status().unwrap();
            assert!(status.success());
            assert_eq!(
                std::fs::read_dir(staging.path()).unwrap().count(),
                0,
                "partial downloads removed on cancellation"
            );
            return;
        }
        let root = tempfile::tempdir().unwrap();
        let socket = root.path().join("daemon.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let (ready, received) = tokio::sync::oneshot::channel();
        let daemon = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = [0; 4096];
            assert!(stream.read(&mut request).await.unwrap() > 0);
            stream
                .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 999999999\r\n\r\npartial")
                .await
                .unwrap();
            ready.send(()).unwrap();
            let mut byte = [0];
            assert_eq!(
                stream.read(&mut byte).await.unwrap(),
                0,
                "cancelled HTTP connection closed"
            );
        });
        let transport = UnixSocketTransport::new(socket);
        let transfer = tokio::spawn(async move {
            transport
                .workspace(WorkspaceRequest {
                    path: "/download".into(),
                    upload: None,
                })
                .await
        });
        received.await.unwrap();
        transfer.abort();
        assert!(transfer.await.unwrap_err().is_cancelled());
        daemon.await.unwrap();
    }
}
