use super::*;
use aq_node_service::link::TerminalStream;

struct Viewer {
    connection: Uuid,
    generation: u64,
    pty: pty::Pty,
}

struct Relay<'a> {
    target: Attachment<'a>,
    viewer: Option<Viewer>,
    read_only: bool,
    redactor: redact::Redactor,
}

impl Relay<'_> {
    async fn handle(&mut self, message: &Value) -> Result<Option<Message>> {
        let connection = serde_json::from_value(message["connection_id"].clone())?;
        let generation = message["generation"]
            .as_u64()
            .context("terminal generation")?;
        let current = self.viewer.as_ref().is_some_and(|viewer| {
            viewer.connection == connection && viewer.generation == generation
        });
        let manual = matches!(self.target, Attachment::Manual { .. });
        let requested = match message["kind"].as_str() {
            Some("attach") => {
                // A hand-started session has one writable viewer that brings its size;
                // an attempt viewer states its mode and is shown the pane as it is.
                self.read_only = !manual
                    && message["read_only"]
                        .as_bool()
                        .context("attempt viewer mode")?;
                manual.then(|| size(message)).transpose()?
            }
            Some("repaint") if current => None,
            Some("resize") if current && !self.read_only => Some(size(message)?),
            // A view-only viewer never resizes the pane; it is shown the pane's size.
            Some("resize") if current => None,
            Some(kind) if current => {
                self.control(kind, message).await?;
                return Ok(None);
            }
            _ => return Ok(None),
        };
        self.show(connection, generation, requested).await.map(Some)
    }

    /// The resize policy (`docs/operations/terminal-stream.md`): a size a writable viewer
    /// asked for is applied to the pane first and confirmed; then a fresh viewer is
    /// attached at the pane's actual size, which `ready` reports. The pane and the viewer
    /// never differ, and every attach, repaint or resize is answered by exactly one
    /// `ready` followed by tmux's full redraw at that size.
    async fn show(
        &mut self,
        connection: Uuid,
        generation: u64,
        requested: Option<(u16, u16)>,
    ) -> Result<Message> {
        self.viewer = None;
        self.redactor = redact::Redactor::default();
        if let Some(requested) = requested {
            self.target.resize_pane(requested).await?;
        }
        let (columns, rows) = self.target.pane_size().await?;
        let pty = self.target.open((columns, rows), self.read_only)?;
        self.viewer = Some(Viewer {
            connection,
            generation,
            pty,
        });
        let ready =
            json!({"kind":"ready", "connection_id":connection, "columns":columns, "rows":rows});
        Ok(Message::Text(ready.to_string().into()))
    }

    async fn control(&mut self, kind: &str, message: &Value) -> Result<()> {
        let pty = &self.viewer.as_ref().expect("current viewer").pty;
        let fixed = matches!(self.target, Attachment::Attempt { .. });
        match kind {
            "input" if !self.read_only => {
                let bytes = input_bytes(message)?;
                ensure!(
                    !fixed || complete_terminal_input(&bytes, false),
                    "incomplete terminal input"
                );
                pty.write(&bytes).await?;
            }
            "escape" if fixed && !self.read_only => pty.write(b"\x1b").await?,
            "detach" => self.viewer = None,
            _ => {}
        }
        Ok(())
    }

    async fn read(&self) -> Result<(Uuid, Vec<u8>)> {
        match &self.viewer {
            Some(viewer) => Ok((viewer.connection, viewer.pty.read().await?)),
            None => std::future::pending().await,
        }
    }
}

fn input_bytes(message: &Value) -> Result<Vec<u8>> {
    let bytes = message["bytes"].as_array().context("terminal bytes")?;
    ensure!(
        bytes.len() <= aq_session_protocol::MAX_INPUT_BYTES,
        "terminal input bound"
    );
    bytes
        .iter()
        .map(|b| {
            b.as_u64()
                .and_then(|n| u8::try_from(n).ok())
                .context("terminal byte")
        })
        .collect()
}

pub(super) async fn relay(socket: TerminalStream, id: Uuid, target: Attachment<'_>) -> Result<()> {
    tracing::info!(session_id=%id,"manual terminal relay connected");
    let (mut sink, mut source) = socket.split();
    let mut relay = Relay {
        target,
        viewer: None,
        redactor: redact::Redactor::default(),
        read_only: false,
    };
    loop {
        tokio::select! {
            frame = source.next() => match frame {
                Some(Ok(Message::Text(text))) => {
                    if let Some(reply) = relay.handle(&serde_json::from_str(&text)?).await? {
                        sink.send(reply).await?;
                    }
                }
                Some(Ok(Message::Ping(_))) => sink.flush().await?,
                Some(Ok(Message::Pong(_))) => {}
                _ => break,
            },
            output = relay.read() => {
                let (connection, bytes) = output?;
                let mut data = connection.as_bytes().to_vec();
                data.extend_from_slice(&relay.redactor.frame(&bytes));
                tokio::time::timeout(Duration::from_secs(2), sink.send(Message::Binary(data.into()))).await??;
            }
        }
    }
    Ok(())
}
