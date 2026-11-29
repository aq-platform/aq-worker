use anyhow::{Context, Result, ensure};
use std::{path::Path, process::Stdio};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    process::Command,
};
pub async fn container_cli(
    exe: &Path,
    socket: &Path,
    args: &[&str],
    input: Option<&[u8]>,
) -> Result<Vec<u8>> {
    let mut cmd = Command::new(exe);
    cmd.args(["--remote", "--url"])
        .arg(format!("unix://{}", socket.display()))
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .stdin(if input.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        })
        .kill_on_drop(true);
    let mut child = cmd.spawn().context("start sandbox terminal client")?;
    if let Some(bytes) = input {
        child
            .stdin
            .take()
            .context("terminal client stdin")?
            .write_all(bytes)
            .await?;
    }
    let output = async {
        let mut bytes = Vec::new();
        child
            .stdout
            .take()
            .context("terminal client stdout")?
            .take(262145)
            .read_to_end(&mut bytes)
            .await?;
        ensure!(bytes.len() <= 262144, "terminal output exceeded bound");
        ensure!(
            child.wait().await?.success(),
            "sandbox terminal client refused operation"
        );
        Ok::<_, anyhow::Error>(bytes)
    };
    tokio::time::timeout(std::time::Duration::from_secs(5), output)
        .await
        .context("sandbox terminal client timed out")?
}
pub(crate) fn terminal_key(bytes: &[u8]) -> Option<&'static str> {
    Some(match bytes {
        b"\r" => "Enter",
        b"\t" => "Tab",
        b"\x1b" => "Escape",
        b"\x7f" | b"\x08" => "BSpace",
        b"\x03" => "C-c",
        b"\x04" => "C-d",
        b"\x1a" => "C-z",
        b"\x1b[A" | b"\x1bOA" => "Up",
        b"\x1b[B" | b"\x1bOB" => "Down",
        b"\x1b[C" | b"\x1bOC" => "Right",
        b"\x1b[D" | b"\x1bOD" => "Left",
        _ => return None,
    })
}
