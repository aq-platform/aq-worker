//! Unprivileged side of the per-attempt game socket. Never reads node config.
use anyhow::{Context, Result, ensure};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs::{self, File},
    io::{BufRead, BufReader, Read, Write},
    os::unix::{
        fs::{MetadataExt, OpenOptionsExt},
        net::UnixStream,
    },
    path::{Path, PathBuf},
    time::Duration,
};

#[derive(clap::Args)]
pub(super) struct Args {
    /// sync, run, restart, try, verify, input, state, logs, events, shot, clip, perf, status or stop
    op: String,
    /// JSON object with operation parameters. "try" also accepts a steps array in this object.
    #[arg(default_value = "{}")]
    params: String,
    /// Relative game directory inside /aq/work
    #[arg(long, default_value = ".")]
    project: PathBuf,
    /// For isolated qualification only. The socket determines authority.
    #[arg(long, default_value = "/aq/channel/play.sock")]
    socket: PathBuf,
}

type Manifest = BTreeMap<String, (u64, String)>;
type Stamp = (u64, u64, i64, i64);
type Cache = BTreeMap<String, (Stamp, String)>;
fn regular(path: &Path) -> Result<File> {
    let file = File::options()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)?;
    ensure!(file.metadata()?.is_file(), "expected file");
    Ok(file)
}
fn scan(
    base: &Path,
    dir: &Path,
    files: &mut Manifest,
    stamps: &mut BTreeMap<String, Stamp>,
    cache: Option<&Cache>,
) -> Result<()> {
    for item in fs::read_dir(dir)? {
        let item = item?;
        let path = item.path();
        let name = item.file_name();
        let name = name.to_str().context("non UTF8 name")?;
        if matches!(
            name,
            ".git" | ".godot" | ".aq" | ".env" | ".ssh" | ".import" | ".export" | ".cache"
        ) || name.starts_with(".env.")
        {
            continue;
        }
        let kind = item.file_type()?;
        if kind.is_dir() {
            scan(base, &path, files, stamps, cache)?;
            continue;
        }
        ensure!(kind.is_file(), "unsupported game input {name}");
        let rel = path
            .strip_prefix(base)?
            .to_str()
            .context("invalid path")?
            .to_owned();
        let m = item.metadata()?;
        stamps.insert(rel.clone(), (m.ino(), m.len(), m.ctime(), m.ctime_nsec()));
        ensure!(
            stamps.len() <= 50000 && m.len() <= 512 << 20,
            "live project limit"
        );
        if let Some(cache) = cache {
            if let Some((stamp, sha)) = cache.get(&rel)
                && *stamp == stamps[&rel]
            {
                files.insert(rel, (m.len(), sha.clone()));
                continue;
            }
            let mut digest = Sha256::new();
            std::io::copy(&mut regular(&path)?, &mut digest)?;
            files.insert(rel, (m.len(), format!("{:x}", digest.finalize())));
        }
    }
    Ok(())
}

fn response(stream: &mut BufReader<UnixStream>) -> Result<Value> {
    let mut line = String::new();
    stream.take(8 << 20).read_line(&mut line)?;
    ensure!(line.ends_with('\n'), "incomplete broker response");
    let v: Value = serde_json::from_str(&line)?;
    ensure!(v.get("error").is_none(), "{v}");
    Ok(v)
}
pub(super) fn execute(args: Args) -> Result<()> {
    let sync = matches!(args.op.as_str(), "sync" | "try" | "verify");
    let mut files = Manifest::new();
    let mut stamps = BTreeMap::new();
    let base = args.project.canonicalize()?;
    let key = format!("{:x}", Sha256::digest(base.as_os_str().as_encoded_bytes()));
    let index = Path::new("/tmp").join(format!("aq-play-{key}.index"));
    if sync {
        if args.socket == Path::new("/aq/channel/play.sock") {
            ensure!(base.starts_with("/aq/work"), "game outside workspace");
        }
        let cache: Cache = regular(&index)
            .ok()
            .and_then(|f| serde_json::from_reader(f.take(16 << 20)).ok())
            .unwrap_or_default();
        scan(&base, &base, &mut files, &mut stamps, Some(&cache))?;
    }
    let params: Value = serde_json::from_str(&args.params)?;
    let mut stream = UnixStream::connect(args.socket).context("live play unavailable")?;
    stream.set_read_timeout(Some(Duration::from_secs(100)))?;
    stream.set_write_timeout(Some(Duration::from_secs(30)))?;
    let req = json!({"op":args.op,"params":params,"files":files,"id":uuid::Uuid::new_v4()});
    writeln!(stream, "{req}")?;
    let mut reader = BufReader::new(stream.try_clone()?);
    if sync {
        let reply = response(&mut reader)?;
        for item in reply["need"].as_array().context("missing transfer plan")? {
            let key = item.as_str().context("bad transfer path")?;
            let len = files.get(key).context("unknown transfer path")?.0;
            let f = regular(&base.join(key))?;
            ensure!(
                std::io::copy(&mut f.take(len), &mut stream)? == len,
                "changed file"
            );
        }
        let mut after = BTreeMap::new();
        scan(&base, &base, &mut Manifest::new(), &mut after, None)?;
        ensure!(stamps == after, "tree changed during sync, retry");
        let cache: Cache = stamps
            .into_iter()
            .map(|(k, v)| {
                let sha = files[&k].1.clone();
                (k, (v, sha))
            })
            .collect();
        let temp = tempfile::NamedTempFile::new_in("/tmp")?;
        serde_json::to_writer(temp.as_file(), &cache)?;
        temp.persist(index)?;
        stream.write_all(b"commit\n")?;
    }
    let mut result = response(&mut reader)?;
    if let Some(images) = result["media"].as_array_mut() {
        ensure!(images.len() <= 32, "too many images");
        let dir = tempfile::Builder::new()
            .prefix("aq-play-")
            .tempdir_in("/tmp")?;
        for (i, image) in images.iter_mut().enumerate() {
            let n = image["bytes"].as_u64().context("missing byte count")?;
            ensure!(n <= 32 << 20, "media limit");
            let mut bytes = vec![0; n as usize];
            reader.read_exact(&mut bytes)?;
            ensure!(
                format!("{:x}", Sha256::digest(&bytes)) == image["sha256"],
                "media checksum"
            );
            let path = dir.path().join(format!("{i}.png"));
            fs::write(&path, bytes)?;
            image["path"] = json!(path);
        }
        let _ = dir.keep();
    }
    println!("{result}");
    ensure!(result["ok"] == true, "scenario failed");
    Ok(())
}
