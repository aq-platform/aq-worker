//! Attach agy to its own controlling terminal so even TUI stderr and output
//! during an OAuth refresh pass through the login filter before Docker sees it.
//! Completion comes from the native Stop hook, never from screen contents.
use super::login;
use anyhow::{Context, Result, bail, ensure};
use std::{
    fs::File,
    io::{self, Read, Write},
    os::fd::{AsRawFd, FromRawFd},
    path::Path,
    process::ExitStatus,
    time::Duration,
};
use tokio::{
    io::{Interest, unix::AsyncFd},
    process::Command,
    time::{interval, timeout},
};

mod screen;
use screen::Screen;

fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
    if rc < 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(rc)
    }
}

struct Raw {
    terminal: File,
    saved: libc::termios,
}
impl Raw {
    fn enter(terminal: &File) -> io::Result<Self> {
        let terminal = terminal.try_clone()?;
        let fd = terminal.as_raw_fd();
        unsafe {
            let mut saved = std::mem::zeroed();
            check(libc::tcgetattr(fd, &mut saved))?;
            let mut raw = saved;
            libc::cfmakeraw(&mut raw);
            check(libc::tcsetattr(fd, libc::TCSANOW, &raw))?;
            Ok(Self { terminal, saved })
        }
    }
}
impl Drop for Raw {
    fn drop(&mut self) {
        unsafe {
            libc::tcsetattr(self.terminal.as_raw_fd(), libc::TCSANOW, &self.saved);
        }
    }
}

fn size(from: &File, to: &File) -> io::Result<()> {
    unsafe {
        let mut window: libc::winsize = std::mem::zeroed();
        check(libc::ioctl(from.as_raw_fd(), libc::TIOCGWINSZ, &mut window))?;
        if window.ws_row == 0 || window.ws_col == 0 {
            window.ws_row = 30;
            window.ws_col = 120;
        }
        check(libc::ioctl(to.as_raw_fd(), libc::TIOCSWINSZ, &window))?;
    }
    Ok(())
}

fn pair() -> io::Result<(File, File)> {
    unsafe {
        let (mut master, mut slave) = (-1, -1);
        check(libc::openpty(
            &mut master,
            &mut slave,
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(),
        ))?;
        let master = File::from_raw_fd(master);
        let slave = File::from_raw_fd(slave);
        for fd in [master.as_raw_fd(), slave.as_raw_fd()] {
            check(libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC))?;
        }
        Ok((master, slave))
    }
}

fn asynchronous(file: File) -> io::Result<AsyncFd<File>> {
    let fd = file.as_raw_fd();
    unsafe {
        let flags = check(libc::fcntl(fd, libc::F_GETFL))?;
        check(libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK))?;
    }
    // SAFETY: AsyncFd owns this File, which keeps its descriptor stable until drop.
    unsafe { AsyncFd::register(file).map_err(Into::into) }
}

async fn send(to: &AsyncFd<File>, mut bytes: &[u8]) -> io::Result<()> {
    while !bytes.is_empty() {
        let n = to
            .async_io(Interest::WRITABLE, |mut file| file.write(bytes))
            .await?;
        if n == 0 {
            return Err(io::ErrorKind::WriteZero.into());
        }
        bytes = &bytes[n..];
    }
    Ok(())
}

async fn relay(
    from: &AsyncFd<File>,
    to: &AsyncFd<File>,
    mut screen: Option<Screen<'_>>,
) -> Result<()> {
    let mut buf = zeroize::Zeroizing::new([0u8; 8192]);
    loop {
        let n = match from
            .async_io(Interest::READABLE, |mut file| file.read(&mut buf[..]))
            .await
        {
            Err(e) if e.raw_os_error() == Some(libc::EIO) && screen.is_some() => return Ok(()),
            result => result?,
        };
        if n == 0 {
            return Ok(());
        }
        if let Some(filter) = &mut screen {
            send(to, &filter.frame(&buf[..n]).await?).await?;
        } else {
            send(to, &buf[..n]).await?;
        }
    }
}

pub(super) async fn run(
    command: Command,
    home: &Path,
    login: Option<&login::Login>,
    capability: Option<&str>,
    stop: impl Future<Output = Result<()>>,
) -> Result<ExitStatus> {
    use std::io::IsTerminal;
    ensure!(
        io::stdin().is_terminal() && io::stdout().is_terminal(),
        "Antigravity requires a terminal"
    );
    // Reopen rather than dup so O_NONBLOCK doesn't affect the parent shell.
    let outer = File::options()
        .read(true)
        .write(true)
        .open("/proc/self/fd/0")?;
    attach(command, outer, Screen::new(home, login, capability)?, stop).await
}

async fn attach(
    mut command: Command,
    outer: File,
    screen: Screen<'_>,
    stop: impl Future<Output = Result<()>>,
) -> Result<ExitStatus> {
    let (master, slave) = pair()?;
    let _raw = Raw::enter(&outer)?;
    size(&outer, &master)?;
    let pane = asynchronous(outer)?;
    let cli = asynchronous(master)?;
    command
        .env("TERM", "xterm-256color")
        .stdin(slave.try_clone()?)
        .stdout(slave.try_clone()?)
        .stderr(slave)
        .kill_on_drop(true);
    unsafe {
        command.pre_exec(|| {
            check(libc::setsid())?;
            check(libc::ioctl(0, libc::TIOCSCTTY, 0))?;
            Ok(())
        });
    }
    let mut child = command.spawn().context("start Antigravity TUI")?;
    drop(command);
    let output = relay(&cli, &pane, Some(screen));
    let input = relay(&pane, &cli, None);
    tokio::pin!(output, input, stop);
    let mut resize = interval(Duration::from_millis(300));
    let mut deadline = None;
    let mut drained = false;
    let mut exits = 0;
    loop {
        tokio::select! {
            result = &mut output, if !drained => {
                result?;
                drained = true;
            }
            result = &mut input, if deadline.is_none() && !drained => {
                result?;
                bail!("Antigravity terminal input closed");
            }
            _ = resize.tick(), if !drained => size(pane.get_ref(),cli.get_ref())?,
            result = &mut stop, if deadline.is_none() => {
                result?;
                // Stop fires while agy is still displaying the final response.
                // The input widget can discard Ctrl-D during that transition.
                deadline = Some(tokio::time::Instant::now() + Duration::from_millis(300));
            }
            _ = async { tokio::time::sleep_until(deadline.unwrap()).await }, if deadline.is_some() => {
                if exits == 3 { bail!("Antigravity did not exit after Stop"); }
                if !drained {
                    timeout(Duration::from_secs(1), send(&cli, b"\x04")).await.context("send Antigravity exit")??;
                }
                exits += 1;
                let delay = if exits < 3 { 550 } else { 6500 };
                deadline = Some(tokio::time::Instant::now() + Duration::from_millis(delay));
            }
            status = child.wait() => {
                if !drained {
                    timeout(Duration::from_secs(2), &mut output).await.context("drain Antigravity terminal")??;
                }
                return Ok(status?);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[tokio::test]
    async fn inner_terminal_passes_keys_and_redraws_and_quits_on_confirmed_stop() -> Result<()> {
        let (master, slave) = pair()?;
        let owner = asynchronous(master)?;
        let view = slave.try_clone()?;
        let mut command = Command::new("sh");
        command.arg("-ec").arg(
            r#"
            test -t 0 && test -t 1 && test -t 2 || exit 91
            stty raw -echo
            printf '\033[31mready!\033[0m'
            test "$(dd bs=1 count=1 2>/dev/null)" = x
            printf 'token-a' >&2
            printf 'bc done!' >&2
            test "$(dd bs=1 count=2 2>/dev/null | od -An -tu1 | xargs)" = '4 4'
        "#,
        );
        let screen = Screen::new(Path::new("/unused"), None, Some("token-abc"))?;
        let (tx, rx) = tokio::sync::oneshot::channel();
        let runner = attach(command, slave, screen, async {
            rx.await?;
            Ok(())
        });
        let watch = async {
            let mut out = vec![];
            let mut sent = false;
            while !out.ends_with(b"done!") {
                let mut buf = [0; 256];
                let n = owner
                    .async_io(Interest::READABLE, |mut fd| fd.read(&mut buf))
                    .await?;
                ensure!(n > 0);
                out.extend_from_slice(&buf[..n]);
                if !sent && out.ends_with(b"\x1b[0m") {
                    send(&owner, b"x").await?;
                    sent = true;
                }
            }
            assert_eq!(out, b"\x1b[31mready!\x1b[0m********* done!");
            tx.send(()).unwrap();
            Ok::<_, anyhow::Error>(())
        };
        let (status, ()) = timeout(Duration::from_secs(6), async {
            tokio::try_join!(runner, watch)
        })
        .await??;
        ensure!(status.success(), "test TUI exited {status}");
        let mut settings = unsafe { std::mem::zeroed() };
        check(unsafe { libc::tcgetattr(view.as_raw_fd(), &mut settings) })?;
        assert_ne!(settings.c_lflag & libc::ICANON, 0);
        Ok(())
    }
}
