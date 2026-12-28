//! The Codex helper programs a sandbox session needs beside the Codex executable
//! (its shell tool does not start without them). One pinned source for every
//! Codex launch, hand-started or queued: `packaging/native-runtime/pins.json`.
use crate::tar::TreeEntry;
use anyhow::{Context, Result, ensure};
use serde_json::Value;
use sha2::Digest as _;
use std::{io::Read, path::Path};

const HELPERS: [&str; 3] = [
    "codex-code-mode-host",
    "codex-path/rg",
    "codex-resources/bwrap",
];
/// Where the helpers are in the pinned Codex npm package (`scripts/prepare-native-runtime-inputs.py`).
const PACKAGE_PREFIX: &str = "package/vendor/x86_64-unknown-linux-musl/";

fn pins() -> Result<Value> {
    let pins: Value =
        serde_json::from_str(include_str!("../../../packaging/native-runtime/pins.json"))?;
    Ok(pins["inputs"].clone())
}

/// The npm package the pinned helpers come from: the catalog's Codex version.
pub fn package_url() -> String {
    let codex = aq_harness_catalog::catalog()
        .harness("codex")
        .expect("catalog Codex");
    let version = &codex.cli_version;
    format!("https://registry.npmjs.org/@openai/codex/-/codex-{version}-linux-x64.tgz")
}

/// Each helper's bytes under `path`, checked against its pin. An error names the file, the
/// expected and the found value.
fn helpers(path: &Path, pins: &Value) -> Result<Vec<(&'static str, Vec<u8>)>> {
    HELPERS
        .iter()
        .map(|name| {
            let pin = &pins[name];
            let expected = pin["bytes"].as_u64().context("Codex helper size")?;
            let want = pin["sha256"].as_str().context("Codex helper digest")?;
            let file = path.join(name);
            let found = std::fs::metadata(&file).with_context(|| {
                format!("Codex helper {name} unavailable at {}", file.display())
            })?;
            ensure!(
                found.is_file() && found.len() == expected,
                "Codex helper {name} size mismatch: expected {expected} bytes, found {}",
                found.len()
            );
            let mut bytes = Vec::new();
            std::fs::File::open(&file)?
                .take(expected + 1)
                .read_to_end(&mut bytes)?;
            let digest = format!("{:x}", sha2::Sha256::digest(&bytes));
            ensure!(
                bytes.len() as u64 == expected && digest == want,
                "Codex helper {name} digest mismatch: expected {want}, found {digest}"
            );
            Ok((*name, bytes))
        })
        .collect()
}

/// Whether the helpers under `path` match their pins.
pub fn check(path: &Path) -> Result<()> {
    helpers(path, &pins()?).map(drop)
}

/// The files under `/aq/in` of a session: `codex-digest` (the pinned Codex
/// executable these helpers belong to) and `codex-runtime/`. Only these public,
/// exact-version artifacts may enter a session; other bytes are refused.
pub fn bundle(path: &Path) -> Result<Vec<TreeEntry>> {
    let file = |path: &str, data: Vec<u8>| TreeEntry::File {
        path: path.into(),
        mode: 0o600,
        data,
    };
    let digest = &aq_harness_catalog::catalog()
        .harness("codex")
        .expect("catalog Codex")
        .bundle
        .binary_sha256;
    let mut entries = vec![file("codex-digest", digest.as_bytes().to_vec())];
    for name in [
        "codex-runtime",
        "codex-runtime/codex-path",
        "codex-runtime/codex-resources",
    ] {
        entries.push(TreeEntry::Dir {
            path: name.into(),
            mode: 0o700,
        });
    }
    for (name, bytes) in helpers(path, &pins()?)? {
        entries.push(file(&format!("codex-runtime/{name}"), bytes));
    }
    Ok(entries)
}

/// Checks the helpers under `path` and, when one differs from its pin, reinstalls them once
/// from the pinned Codex package `fetch` returns (a gzip tarball), then checks again. The
/// error of that second check names the file still wrong.
pub async fn ensure<F>(path: &Path, fetch: impl FnOnce() -> F) -> Result<()>
where
    F: Future<Output = Result<std::fs::File>>,
{
    ensure_with(path, pins()?, fetch).await
}

async fn ensure_with<F>(path: &Path, pins: Value, fetch: impl FnOnce() -> F) -> Result<()>
where
    F: Future<Output = Result<std::fs::File>>,
{
    let path = path.to_owned();
    let (at, check) = (path.clone(), pins.clone());
    let checked = tokio::task::spawn_blocking(move || helpers(&at, &check).map(drop));
    let Err(first) = checked.await? else {
        return Ok(());
    };
    tracing::warn!(path = %path.display(), "Codex helpers differ from their pins; reinstalling them once: {first:#}");
    let reinstalled = async {
        let package = fetch().await?;
        let (at, pins) = (path.clone(), pins.clone());
        tokio::task::spawn_blocking(move || repair(&at, package, &pins)).await?
    };
    if let Err(e) = reinstalled.await {
        tracing::warn!(path = %path.display(), "Codex helper reinstall failed: {e:#}");
    }
    tokio::task::spawn_blocking(move || helpers(&path, &pins).map(drop))
        .await?
        .context("Codex helpers differ from their pins after one reinstall")
}

/// Replaces the helpers under `path` with the members of `package`, each checked against its
/// pin in a staging directory beside `path` before it is moved into place.
fn repair(path: &Path, package: impl Read, pins: &Value) -> Result<()> {
    let parent = path
        .parent()
        .context("Codex helper directory has no parent")?;
    let stage = parent.join(format!(".codex-helpers-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir(&stage)?;
    let staged = stage_helpers(&stage, package, pins).and_then(|()| {
        for name in HELPERS {
            let target = path.join(name);
            std::fs::create_dir_all(target.parent().context("helper parent")?)?;
            std::fs::rename(stage.join(name), &target)
                .with_context(|| format!("install Codex helper {}", target.display()))?;
        }
        Ok(())
    });
    let _ = std::fs::remove_dir_all(&stage);
    staged
}

fn stage_helpers(stage: &Path, package: impl Read, pins: &Value) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let member = |name: &str| {
        let source = pins[name]["source_path"].as_str().unwrap_or(name);
        format!("{PACKAGE_PREFIX}{source}")
    };
    let mut archive = tar::Archive::new(flate2::read::GzDecoder::new(package));
    let mut found = 0;
    for entry in archive.entries()? {
        let mut entry = entry?;
        let path = entry.path()?.to_string_lossy().into_owned();
        let Some(name) = HELPERS.into_iter().find(|name| member(name) == path) else {
            continue;
        };
        let expected = pins[name]["bytes"].as_u64().context("Codex helper size")?;
        ensure!(
            entry.header().entry_type().is_file() && entry.size() == expected,
            "Codex package member {name} is not the pinned file"
        );
        let target = stage.join(name);
        std::fs::create_dir_all(target.parent().context("helper parent")?)?;
        let mut out = std::fs::File::create(&target)?;
        std::io::copy(&mut (&mut entry).take(expected), &mut out)?;
        out.set_permissions(std::fs::Permissions::from_mode(0o755))?;
        out.sync_all()?;
        found += 1;
    }
    ensure!(
        found == HELPERS.len(),
        "Codex package lacks a pinned helper"
    );
    // Only files that match their pins are moved into place.
    helpers(stage, pins).map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn pin(bytes: &[u8]) -> Value {
        serde_json::json!({
            "bytes": bytes.len(),
            "sha256": format!("{:x}", sha2::Sha256::digest(bytes)),
        })
    }
    fn contents(name: &str) -> Vec<u8> {
        format!("pinned {name}").into_bytes()
    }
    fn pins() -> Value {
        let mut pins = serde_json::json!({});
        for name in HELPERS {
            pins[name] = pin(&contents(name));
        }
        pins["codex-code-mode-host"]["source_path"] = "bin/codex-code-mode-host".into();
        pins
    }
    /// A Codex npm package holding `body(name)` for each helper.
    fn package(dir: &Path, body: impl Fn(&str) -> Vec<u8>) -> std::path::PathBuf {
        let path = dir.join("codex.tgz");
        let gz = flate2::write::GzEncoder::new(
            std::fs::File::create(&path).unwrap(),
            flate2::Compression::fast(),
        );
        let mut tar = tar::Builder::new(gz);
        for (name, member) in [
            ("codex-code-mode-host", "bin/codex-code-mode-host"),
            ("codex-path/rg", "codex-path/rg"),
            ("codex-resources/bwrap", "codex-resources/bwrap"),
        ] {
            let data = body(name);
            let mut header = tar::Header::new_gnu();
            header.set_size(data.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            let at = format!("{PACKAGE_PREFIX}{member}");
            tar.append_data(&mut header, at, data.as_slice()).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        path
    }
    fn installed(dir: &Path) -> std::path::PathBuf {
        let bundle = dir.join("codex-bundle");
        for name in HELPERS {
            let file = bundle.join(name);
            std::fs::create_dir_all(file.parent().unwrap()).unwrap();
            std::fs::write(file, contents(name)).unwrap();
        }
        bundle
    }

    /// P12: a helper that differs from its pin is reinstalled once from the package, and
    /// the check passes.
    #[tokio::test]
    async fn a_tampered_helper_is_reinstalled_once() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = installed(dir.path());
        std::fs::write(bundle.join("codex-path/rg"), b"older rg").unwrap();
        let package = package(dir.path(), contents);
        let fetches = AtomicU32::new(0);
        let fetch = || async {
            fetches.fetch_add(1, Ordering::SeqCst);
            Ok(std::fs::File::open(&package)?)
        };
        ensure_with(&bundle, pins(), fetch).await.unwrap();
        assert_eq!(fetches.load(Ordering::SeqCst), 1);
        helpers(&bundle, &pins()).unwrap();
        // Nothing to do when it matches.
        ensure_with(&bundle, pins(), || async { panic!("no reinstall") })
            .await
            .unwrap();
    }

    /// P12: when the reinstall cannot fix it, the launch fails naming the file, the expected
    /// and the found value; the installed helpers stay as they were.
    #[tokio::test]
    async fn a_helper_the_reinstall_cannot_fix_fails_naming_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let bundle = installed(dir.path());
        std::fs::write(bundle.join("codex-resources/bwrap"), b"short").unwrap();
        let package = package(dir.path(), |name| match name {
            "codex-resources/bwrap" => b"other".to_vec(),
            name => contents(name),
        });
        let fetch = || async { Ok(std::fs::File::open(&package)?) };
        let e = ensure_with(&bundle, pins(), fetch).await.unwrap_err();
        let text = format!("{e:#}");
        let expected = contents("codex-resources/bwrap").len();
        assert!(
            text.contains(&format!(
                "Codex helper codex-resources/bwrap size mismatch: expected {expected} bytes, found 5"
            )),
            "{text}"
        );
        assert_eq!(
            std::fs::read(bundle.join("codex-path/rg")).unwrap(),
            contents("codex-path/rg")
        );
        assert_eq!(count_stages(dir.path()), 0, "no staging left behind");
    }

    fn count_stages(dir: &Path) -> usize {
        std::fs::read_dir(dir)
            .unwrap()
            .flatten()
            .filter(|e| {
                e.file_name()
                    .to_string_lossy()
                    .starts_with(".codex-helpers-")
            })
            .count()
    }
}
