use super::*;
use aq_node_service::link::TerminalStream;
use base64::Engine;

/// Terminal-stream protocol version 1: aq-server `protocol/terminal-stream/v1/README.md`
/// (`aq_manual_sessions::terminal_stream::VERSION`). A viewer opts in with
/// `"protocol":1` on `attach`; without it the relay keeps the unversioned behaviour.
const PROTOCOL: u64 = 1;
/// Most decoded bytes a v1 snapshot carries; leading rows are dropped to fit.
const SNAPSHOT_BYTES: usize = 65536;
/// How often a v1 relay checks whether the pane changed size under its viewer.
const SIZE_WATCH: Duration = Duration::from_secs(1);

struct Viewer {
    connection: Uuid,
    generation: u64,
    /// The PTY size this viewer's tmux client draws at, as `ready` reports it.
    size: (u16, u16),
    pty: pty::Pty,
}

struct Relay<'a> {
    target: Attachment<'a>,
    viewer: Option<Viewer>,
    read_only: bool,
    /// The current viewer attached with `"protocol":1`.
    v1: bool,
    redactor: redact::Redactor,
}

impl Relay<'_> {
    async fn handle(&mut self, message: &Value) -> Result<Vec<Message>> {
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
                self.v1 = message["protocol"].as_u64() == Some(PROTOCOL);
                manual.then(|| size(message)).transpose()?
            }
            Some("repaint") if current => None,
            Some("resize") if current && !self.read_only => Some(size(message)?),
            // A view-only viewer never resizes the pane; it is shown the pane's size.
            Some("resize") if current => None,
            Some(kind) if current => {
                self.control(kind, message).await?;
                return Ok(Vec::new());
            }
            _ => return Ok(Vec::new()),
        };
        let ready = self.show(connection, generation, requested).await?;
        let mut replies = vec![ready];
        // Watch start: a v1 viewer gets the screen as it is, before any binary output.
        // A snapshot is at most once per `ready`: a failed capture skips it, and tmux's
        // full redraw still follows.
        if self.v1 && message["kind"] == "attach" {
            match self.snapshot().await {
                Ok(snapshot) => replies.push(snapshot),
                Err(error) => tracing::warn!(%error, "terminal snapshot skipped"),
            }
        }
        Ok(replies)
    }

    /// A v1 viewer is re-sent `ready` and a full redraw whenever the pane's size no
    /// longer matches the size it draws at, such as after a resize through the
    /// command channel. A failed size query is retried at the next check.
    async fn follow_size(&mut self) -> Result<Option<Message>> {
        let Some(viewer) = self.viewer.as_ref().filter(|_| self.v1) else {
            return Ok(None);
        };
        let (connection, generation, size) = (viewer.connection, viewer.generation, viewer.size);
        match self.target.pane_size().await {
            Ok(pane) if pane != size => self.show(connection, generation, None).await.map(Some),
            _ => Ok(None),
        }
    }

    /// The v1 `snapshot` of the current viewer's pane: `capture-pane -p -e`, redacted
    /// like live output, at the size its `ready` reported.
    async fn snapshot(&self) -> Result<Message> {
        let viewer = self.viewer.as_ref().context("snapshot viewer")?;
        let screen = self.target.screen().await?;
        Ok(snapshot(viewer.connection, viewer.size, screen))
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
            size: (columns, rows),
            pty,
        });
        let mut ready =
            json!({"kind":"ready", "connection_id":connection, "columns":columns, "rows":rows});
        if self.v1 {
            ready["version"] = PROTOCOL.into();
        }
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

/// A v1 `snapshot` frame. `columns`/`rows` are the viewer's `ready` size; the cursor
/// is zero-based and kept inside it. Content over [`SNAPSHOT_BYTES`] loses whole leading
/// rows (all of them if the last row alone is too long) and is marked `truncated`.
pub(super) fn snapshot(
    connection: Uuid,
    (columns, rows): (u16, u16),
    screen: aq_manual_session::Screen,
) -> Message {
    let content = redact::Redactor::default().frame(&screen.content);
    let mut start = 0;
    while content.len() - start > SNAPSHOT_BYTES {
        start = content[start..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(content.len(), |line| start + line + 1);
    }
    let (column, row) = screen.cursor;
    let snapshot = json!({
        "kind": "snapshot",
        "version": PROTOCOL,
        "connection_id": connection,
        "columns": columns,
        "rows": rows,
        "cursor": {"column": column.min(columns - 1), "row": row.min(rows - 1)},
        "alternate_screen": screen.alternate_screen,
        "truncated": start > 0,
        "content": base64::engine::general_purpose::STANDARD.encode(&content[start..]),
    });
    Message::Text(snapshot.to_string().into())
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
        v1: false,
    };
    let mut watch = tokio::time::interval(SIZE_WATCH);
    watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    loop {
        tokio::select! {
            frame = source.next() => match frame {
                Some(Ok(Message::Text(text))) => {
                    for reply in relay.handle(&serde_json::from_str(&text)?).await? {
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
            _ = watch.tick() => {
                if let Some(ready) = relay.follow_size().await? {
                    sink.send(ready).await?;
                }
            }
        }
    }
    Ok(())
}
