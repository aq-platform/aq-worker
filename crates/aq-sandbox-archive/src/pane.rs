//! The node driver's side of an interactive sandbox terminal: the hijacked
//! container attach, and the byte relay between it and the session host's pane.
//! Output is redacted before it reaches the pane, so no later relay, tail or
//! history ever holds a credential the node knows.
use crate::redact::Redactor;
use anyhow::{Context, Result, ensure};
use std::{
    io::{Read, Write},
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use zeroize::Zeroizing;

/// Masks exact occurrences of known secrets in a byte stream, including one
/// split across reads: a tail that could still become a secret is held back
/// until the next bytes decide it. Bytes that cannot start a secret pass at once.
pub struct ExactRedactor {
    secrets: Vec<Zeroizing<Vec<u8>>>,
    held: Vec<u8>,
    /// A secret was masked.
    pub leaked: bool,
}
impl ExactRedactor {
    pub fn new(secrets: Vec<Zeroizing<Vec<u8>>>) -> Self {
        Self {
            secrets: secrets.into_iter().filter(|s| !s.is_empty()).collect(),
            held: Vec::new(),
            leaked: false,
        }
    }
    pub fn frame(&mut self, bytes: &[u8]) -> Vec<u8> {
        self.held.extend_from_slice(bytes);
        for secret in &self.secrets {
            let mut at = 0;
            while at + secret.len() <= self.held.len() {
                if self.held[at..at + secret.len()] == secret[..] {
                    self.held[at..at + secret.len()].fill(b'*');
                    self.leaked = true;
                    at += secret.len();
                } else {
                    at += 1;
                }
            }
        }
        let held = &self.held;
        let keep = (1..=held.len())
            .rev()
            .find(|n| {
                let tail = &held[held.len() - n..];
                (self.secrets.iter()).any(|s| s.len() > *n && s.starts_with(tail))
            })
            .unwrap_or(0);
        let cut = self.held.len() - keep;
        self.held.drain(..cut).collect()
    }
}

/// The pane the driver runs in. `tty`: its input is a terminal, put in raw
/// mode for the time of the relay.
pub struct Pane {
    pub input: Box<dyn Read + Send>,
    pub output: Box<dyn Write + Send>,
    pub tty: bool,
}
impl Pane {
    /// This process's own terminal (the session host's tmux pane).
    pub fn stdio() -> Self {
        Self {
            input: pane_input_of(terminal_of(&[0, 1])),
            output: Box::new(std::io::stdout()),
            tty: terminal_of(&[0, 1]).is_some(),
        }
    }
}
/// The session host may give the pane program its startup input on stdin; the pane
/// itself is then stdout. Keys, query replies and the window size are read from the
/// pane, never from that startup input.
fn terminal_of(fds: &[i32]) -> Option<i32> {
    fds.iter()
        .copied()
        .find(|fd| unsafe { libc::isatty(*fd) } == 1)
}
fn pane_input_of(terminal: Option<i32>) -> Box<dyn Read + Send> {
    match terminal {
        Some(fd) if fd != 0 => {
            let copy = unsafe { libc::dup(fd) };
            if copy < 0 {
                return Box::new(std::io::stdin());
            }
            // SAFETY: `copy` is a fresh descriptor this File alone owns.
            Box::new(unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(copy) })
        }
        _ => Box::new(std::io::stdin()),
    }
}
/// Columns and rows of this process's terminal (the pane).
pub fn window_size() -> Option<(u16, u16)> {
    size_of(terminal_of(&[0, 1])?)
}
fn size_of(fd: i32) -> Option<(u16, u16)> {
    let mut size: libc::winsize = unsafe { std::mem::zeroed() };
    (unsafe { libc::ioctl(fd, libc::TIOCGWINSZ, &mut size) } == 0 && size.ws_col > 0)
        .then_some((size.ws_col, size.ws_row))
}
/// The pane's terminal in raw mode. A cooked pane echoes what tmux writes to its input
/// (its replies to the program's DA1/XTVERSION queries) onto the screen as `^[P>|tmux 3.4…`.
struct Raw(libc::termios, i32);
impl Raw {
    fn enter() -> Option<Self> {
        let fd = terminal_of(&[0, 1])?;
        let mut old: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut old) } != 0 {
            return None;
        }
        let mut raw = old;
        unsafe { libc::cfmakeraw(&mut raw) };
        (unsafe { libc::tcsetattr(fd, libc::TCSANOW, &raw) } == 0).then_some(Self(old, fd))
    }
}
impl Drop for Raw {
    fn drop(&mut self) {
        unsafe { libc::tcsetattr(self.1, libc::TCSANOW, &self.0) };
    }
}

/// A running relay. Pane input goes to the sandbox terminal as typed; sandbox
/// output goes to the pane with the known secrets and credential shapes masked.
pub struct Relay {
    leaked: Arc<AtomicBool>,
    /// Set once when the pane write fails; the attach is then closed.
    failure: tokio::sync::watch::Receiver<Option<PaneWriteError>>,
    output: tokio::task::JoinHandle<()>,
    input: tokio::task::JoinHandle<()>,
    _raw: Option<Raw>,
}
fn pane_input(mut input: Box<dyn Read + Send>) -> tokio::sync::mpsc::Receiver<Vec<u8>> {
    let (keys, typed) = tokio::sync::mpsc::channel::<Vec<u8>>(16);
    // A plain thread: a blocked terminal read must never hold the process open.
    std::thread::spawn(move || {
        let mut buffer = [0u8; 4096];
        let mut replies = crate::query_replies::ReplyFilter::default();
        while let Ok(n @ 1..) = input.read(&mut buffer) {
            let typed = replies.feed(&buffer[..n]);
            if !typed.is_empty() && keys.blocking_send(typed).is_err() {
                break;
            }
        }
    });
    typed
}

/// The pane could not take the sandbox terminal's output: forwarding has stopped, so the
/// relay ends the attach instead of leaving a live terminal nobody sees.
#[derive(Clone, Debug, thiserror::Error)]
#[error("sandbox terminal output could not be written to the pane ({forwarded} bytes forwarded)")]
pub struct PaneWriteError {
    /// Bytes written to the pane before the failure.
    pub forwarded: u64,
    #[source]
    pub source: Arc<std::io::Error>,
}

async fn pane_output<R: AsyncRead + Unpin>(
    mut from: R,
    mut out: Box<dyn Write + Send>,
    secrets: Vec<Zeroizing<Vec<u8>>>,
    leaked: Arc<AtomicBool>,
) -> std::result::Result<(), PaneWriteError> {
    let (mut exact, mut shapes) = (ExactRedactor::new(secrets), Redactor::default());
    let mut buffer = vec![0u8; 65536];
    let mut forwarded = 0u64;
    while let Ok(n @ 1..) = from.read(&mut buffer).await {
        let frame = shapes.frame(&exact.frame(&buffer[..n]));
        leaked.fetch_or(exact.leaked, Ordering::SeqCst);
        if let Err(source) = out.write_all(&frame).and_then(|()| out.flush()) {
            let error = PaneWriteError {
                forwarded,
                source: Arc::new(source),
            };
            tracing::error!(error = %error, cause = %error.source, "sandbox terminal relay ended");
            return Err(error);
        }
        forwarded += frame.len() as u64;
    }
    Ok(())
}

impl Relay {
    pub fn start<S>(stream: S, pane: Pane, secrets: Vec<Zeroizing<Vec<u8>>>) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
    {
        Self::start_inner(stream, pane, secrets, None::<fn() -> Result<()>>)
    }

    /// Hold the returned admission guard until the terminal write completes.
    pub fn start_with_admission<S, G>(
        stream: S,
        pane: Pane,
        secrets: Vec<Zeroizing<Vec<u8>>>,
        admit: impl Fn() -> Result<G> + Send + Sync + 'static,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
        G: Send + 'static,
    {
        Self::start_inner(stream, pane, secrets, Some(admit))
    }

    fn start_inner<S, G>(
        stream: S,
        pane: Pane,
        secrets: Vec<Zeroizing<Vec<u8>>>,
        admit: Option<impl Fn() -> Result<G> + Send + Sync + 'static>,
    ) -> Self
    where
        S: AsyncRead + AsyncWrite + Send + 'static,
        G: Send + 'static,
    {
        let raw = pane.tty.then(Raw::enter).flatten();
        let (from, mut to) = tokio::io::split(stream);
        let mut typed = pane_input(pane.input);
        let admit = admit.map(Arc::new);
        let input = tokio::spawn(async move {
            while let Some(bytes) = typed.recv().await {
                let written = if let Some(admit) = &admit {
                    let admit = admit.clone();
                    let Ok(Ok(_admitted)) = tokio::task::spawn_blocking(move || admit()).await
                    else {
                        break;
                    };
                    tokio::time::timeout(Duration::from_secs(2), to.write_all(&bytes))
                        .await
                        .is_ok_and(|result| result.is_ok())
                } else {
                    to.write_all(&bytes).await.is_ok()
                };
                if !written {
                    break;
                }
            }
        });
        let leaked = Arc::new(AtomicBool::new(false));
        let forwarding = pane_output(from, pane.output, secrets, leaked.clone());
        let (failed, failure) = tokio::sync::watch::channel(None::<PaneWriteError>);
        let input_side = input.abort_handle();
        let output = tokio::spawn(async move {
            if let Err(error) = forwarding.await {
                // The read half is gone; ending the input side drops the write half, so the
                // attach closes instead of staying open with nothing forwarded.
                input_side.abort();
                failed.send_replace(Some(error));
            }
        });
        Self {
            leaked,
            failure,
            output,
            input,
            _raw: raw,
        }
    }
    /// Resolves when the pane could not take the terminal's output. The relay has then
    /// closed the attach; the caller ends the attempt with this error. Never resolves
    /// while forwarding works or after the terminal ended normally.
    pub async fn failed(&mut self) -> PaneWriteError {
        if let Ok(failure) = self.failure.wait_for(Option::is_some).await
            && let Some(error) = failure.clone()
        {
            return error;
        }
        std::future::pending().await
    }
    /// Runs `work` (the driver's wait for the attempt's end) unless the pane fails first:
    /// a pane failure ends it with the typed [`PaneWriteError`], never a silent live attach.
    pub async fn guard<T>(&mut self, work: impl Future<Output = Result<T>>) -> Result<T> {
        tokio::select! {
            ended = work => ended,
            error = self.failed() => Err(error).context("sandbox terminal relay"),
        }
    }
    /// Waits (bounded) for the last output of an ended terminal, restores the
    /// pane's mode and says whether a known secret was masked.
    pub async fn finish(mut self) -> bool {
        if tokio::time::timeout(Duration::from_secs(2), &mut self.output)
            .await
            .is_err()
        {
            // Wait for the cancelled task: the pane writer is released before we return.
            self.output.abort();
            let _ = (&mut self.output).await;
        }
        self.input.abort();
        self.leaked.load(Ordering::SeqCst)
    }
}

/// Attaches to a container's terminal over the daemon's Unix socket
/// (`POST <path>` with a connection upgrade). The returned stream is the raw
/// terminal: no byte of it is consumed here.
pub async fn attach_unix(socket: &Path, path: &str) -> Result<tokio::net::UnixStream> {
    let mut stream = tokio::net::UnixStream::connect(socket).await?;
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: docker\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n"
    );
    stream.write_all(request.as_bytes()).await?;
    let mut head = Vec::new();
    while !head.ends_with(b"\r\n\r\n") {
        ensure!(head.len() < 8192, "terminal attach response too long");
        head.push(stream.read_u8().await.context("terminal attach closed")?);
    }
    ensure!(
        head.starts_with(b"HTTP/1.1 101") || head.starts_with(b"HTTP/1.1 200"),
        "terminal attach refused: {}",
        String::from_utf8_lossy(&head).lines().next().unwrap_or("")
    );
    Ok(stream)
}

#[cfg(test)]
mod tests {
    use super::*;
    fn secret(s: &str) -> Zeroizing<Vec<u8>> {
        Zeroizing::new(s.as_bytes().to_vec())
    }
    #[test]
    fn a_known_secret_is_masked_at_every_split_and_other_bytes_are_not_delayed() {
        let sample = b"login eyJhbGciOi-secret-0123456789 done, eyJ is no secret\r\n";
        for at in 0..=sample.len() {
            let mut r =
                ExactRedactor::new(vec![secret("eyJhbGciOi-secret-0123456789"), secret("")]);
            let mut out = r.frame(&sample[..at]);
            // Nothing that could still become the secret has left yet.
            assert!(!String::from_utf8_lossy(&out).contains("eyJhbGciOi-secret-01234567"));
            out.extend(r.frame(&sample[at..]));
            assert_eq!(
                String::from_utf8(out).unwrap(),
                "login **************************** done, eyJ is no secret\r\n",
                "split at {at}"
            );
            assert!(r.leaked);
        }
        let mut r = ExactRedactor::new(vec![secret("token-abc")]);
        assert_eq!(r.frame(b"plain x"), b"plain x");
        assert_eq!(r.frame(b"to"), b"", "a possible start is held");
        assert_eq!(r.frame(b"p"), b"top");
        assert!(!r.leaked);
    }
    /// The session host's pane program gets its startup input on stdin (not a terminal):
    /// keys and the window size still come from the pane on stdout.
    #[test]
    fn a_pane_behind_startup_stdin_is_read_and_sized_from_stdout() {
        let (mut master, mut slave) = (-1, -1);
        let size = libc::winsize {
            ws_row: 31,
            ws_col: 90,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        assert_eq!(
            unsafe {
                libc::openpty(
                    &mut master,
                    &mut slave,
                    std::ptr::null_mut(),
                    std::ptr::null(),
                    &size,
                )
            },
            0
        );
        let (startup, _writer) = std::io::pipe().unwrap();
        let startup = std::os::fd::AsRawFd::as_raw_fd(&startup);
        let pane = terminal_of(&[startup, slave]);
        assert_eq!(pane, Some(slave));
        assert_eq!(size_of(slave), Some((90, 31)));
        let mut input = pane_input_of(pane);
        let mut keys = unsafe { <std::fs::File as std::os::fd::FromRawFd>::from_raw_fd(master) };
        keys.write_all(b"x\r").unwrap();
        let mut typed = [0u8; 1];
        input.read_exact(&mut typed).unwrap();
        assert_eq!(&typed, b"x");
        unsafe { libc::close(slave) };
    }
    #[tokio::test]
    async fn relay_carries_typed_bytes_in_and_redacted_output_back() {
        let (ours, mut sandbox) = tokio::io::duplex(1024);
        let (input, mut keys) = std::io::pipe().unwrap();
        let (mut screen, output) = std::io::pipe().unwrap();
        let pane = Pane {
            input: Box::new(input),
            output: Box::new(output),
            tty: false,
        };
        let relay = Relay::start(ours, pane, vec![secret("login-token-0123456789")]);
        keys.write_all(b"hi\r").unwrap();
        let mut typed = [0u8; 3];
        sandbox.read_exact(&mut typed).await.unwrap();
        assert_eq!(&typed, b"hi\r");
        let credential = format!("aqa_{}", "Q".repeat(43));
        let text = format!("a login-token-0123456789 b {credential}\n");
        sandbox.write_all(text.as_bytes()).await.unwrap();
        drop(sandbox);
        assert!(relay.finish().await, "the login token was seen");
        let mut shown = String::new();
        screen.read_to_string(&mut shown).unwrap();
        assert_eq!(shown.len(), text.len());
        assert!(shown.starts_with("a ********************** b aqa_***"));
        assert!(!shown.contains("QQQ"));
    }

<<<<<<< HEAD
=======
    /// Shut down the reader explicitly: close alone can leave a pipe readable by a
    /// concurrently spawned child until exec, allowing the output write to succeed.
    /// Keep the reader alive to model that inherited descriptor deterministically.
    fn broken_pane() -> (Pane, std::io::PipeWriter, std::os::unix::net::UnixStream) {
        let (input, keys) = std::io::pipe().unwrap();
        let (screen, output) = std::os::unix::net::UnixStream::pair().unwrap();
        screen.shutdown(std::net::Shutdown::Read).unwrap();
        let pane = Pane {
            input: Box::new(input),
            output: Box::new(output),
            tty: false,
        };
        (pane, keys, screen)
    }
    /// stall_reproduction (aq-server stall bug 4d2b8e61): a broken pane write ended output
    /// forwarding while the attach stayed open, so the attempt looked alive and showed
    /// nothing. The attach must close. The clock is paused: on the old code the read
    /// below never completes, the idle runtime advances the clock and the timeout fails it.
    #[tokio::test(start_paused = true)]
    async fn stall_reproduction_a_broken_pane_write_ends_the_attach() {
        let (ours, mut sandbox) = tokio::io::duplex(1024);
        let (pane, _keys, _inherited_screen) = broken_pane();
        let relay = Relay::start(ours, pane, vec![]);
        sandbox.write_all(b"codex output\r\n").await.unwrap();
        let mut rest = [0u8; 16];
        let closed = tokio::time::timeout(Duration::from_secs(600), sandbox.read(&mut rest))
            .await
            .expect("the attach stayed open after forwarding stopped");
        assert_eq!(closed.unwrap(), 0, "the attach is closed, not just quiet");
        drop(relay);
    }
    #[tokio::test(start_paused = true)]
    async fn a_broken_pane_write_is_a_typed_error_and_no_keys_reach_the_terminal_after_it() {
        let (ours, mut sandbox) = tokio::io::duplex(1024);
        let (pane, mut keys, _inherited_screen) = broken_pane();
        let mut relay = Relay::start(ours, pane, vec![]);
        sandbox.write_all(b"codex output\r\n").await.unwrap();
        let error = tokio::time::timeout(Duration::from_secs(600), relay.failed())
            .await
            .expect("a pane write error is reported");
        assert_eq!(error.source.kind(), std::io::ErrorKind::BrokenPipe);
        assert_eq!(error.forwarded, 0);
        let shown = format!("{:#}", anyhow::Error::new(error.clone()));
        assert!(
            shown.contains("could not be written to the pane"),
            "{shown}"
        );
        // Asking again (the driver's wait loop polls it each round) gives the same error.
        assert_eq!(relay.failed().await.forwarded, 0);
        keys.write_all(b"late\r").unwrap();
        let mut rest = Vec::new();
        sandbox.read_to_end(&mut rest).await.unwrap();
        assert!(rest.is_empty());
        assert!(!relay.finish().await);
    }
    /// The driver's wait for the attempt's end never finishes by itself here: the
    /// relay's guard ends it with the typed pane error instead of a silent live attach.
    #[tokio::test(start_paused = true)]
    async fn a_guarded_wait_ends_with_the_pane_write_error() {
        let (ours, mut sandbox) = tokio::io::duplex(1024);
        let (pane, _keys, _inherited_screen) = broken_pane();
        let mut relay = Relay::start(ours, pane, vec![]);
        sandbox.write_all(b"codex output\r\n").await.unwrap();
        let wait = std::future::pending::<Result<()>>();
        let ended = tokio::time::timeout(Duration::from_secs(600), relay.guard(wait))
            .await
            .expect("the driver observes the relay's end");
        let error = ended.unwrap_err();
        assert!(
            error.downcast_ref::<PaneWriteError>().is_some(),
            "{error:#}"
        );
        assert!(format!("{error:#}").starts_with("sandbox terminal relay: "));
    }
    /// A terminal that ended normally never reports a pane failure.
    #[tokio::test(start_paused = true)]
    async fn a_normally_ended_terminal_reports_no_pane_failure() {
        let (ours, mut sandbox) = tokio::io::duplex(1024);
        let (input, _keys) = std::io::pipe().unwrap();
        let (mut screen, output) = std::io::pipe().unwrap();
        let pane = Pane {
            input: Box::new(input),
            output: Box::new(output),
            tty: false,
        };
        let mut relay = Relay::start(ours, pane, vec![]);
        sandbox.write_all(b"bye\r\n").await.unwrap();
        drop(sandbox);
        (&mut relay.output).await.unwrap();
        let failed = tokio::time::timeout(Duration::from_secs(600), relay.failed()).await;
        assert!(failed.is_err(), "no failure after a normal end");
        let mut shown = [0u8; 5];
        screen.read_exact(&mut shown).unwrap();
        assert_eq!(&shown, b"bye\r\n");
    }

>>>>>>> refs/remotes/central/main
    #[tokio::test]
    async fn relay_rejects_terminal_bytes_after_input_closes() {
        let (ours, mut sandbox) = tokio::io::duplex(1024);
        let (input, mut keys) = std::io::pipe().unwrap();
        let pane = Pane {
            input: Box::new(input),
            output: Box::new(std::io::sink()),
            tty: false,
        };
        let closed = Arc::new(AtomicBool::new(false));
        let gate = closed.clone();
        let mut relay = Relay::start_with_admission(ours, pane, vec![], move || {
            ensure!(!gate.load(Ordering::SeqCst), "test fence closed");
            Ok(())
        });
        keys.write_all(b"before\r").unwrap();
        let mut typed = [0u8; 7];
        sandbox.read_exact(&mut typed).await.unwrap();
        assert_eq!(&typed, b"before\r");
        closed.store(true, Ordering::SeqCst);
        keys.write_all(b"after\r").unwrap();
        drop(keys);
        (&mut relay.input).await.unwrap();
        sandbox.shutdown().await.unwrap();
        relay.finish().await;
        let mut remaining = vec![];
        sandbox.read_to_end(&mut remaining).await.unwrap();
        assert!(remaining.is_empty());
    }
}
