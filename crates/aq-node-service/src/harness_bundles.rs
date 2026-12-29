//! Spec 0022 §3 (feature `provider_records`): the node's harness bundles.
//!
//! The control reply names the harnesses the node should hold (name, version, bundle digest).
//! The node downloads only from its compiled catalog's pinned vendor URL and requires an
//! exact archive digest match. If version labels differ, it warns and reports the local
//! catalog version. It verifies the archive and executable SHA-256 and installs atomically
//! under the state directory (the Rust port of `packaging/worker/install-harness.py`). A bundle
//! the set no longer needs is removed once no attempt holds it.
//!
//! Layout under the root (`<state_root>/harnesses`):
//! - `<name>-<version>/bin/<executable>`: the launcher, with the verified binary beside it
//!   as `<executable>.payload`; a launch binds `bin` read-only ([`BundleMount`]);
//! - `<name>-<version>/bundle.json`: what was verified; written before the rename that installs;
//! - `.holds/<name>-<version>/<attempt>`: mutable attempt holds outside sealed bundles;
//! - `.staging/`: downloads and extractions in progress, never read as installed;
//! - `.lock`: serializes holds against removal.
use anyhow::{Context, Result, bail, ensure};
use aq_harness_catalog::{Catalog, Harness};
use aq_protocol::{DesiredHarnessSet, HarnessBundleStatus, HarnessBundleWaiting};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::{
    collections::{HashMap, HashSet},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, OpenOptionsExt, PermissionsExt},
    path::{Component, Path, PathBuf},
    sync::{Arc, Mutex},
    time::Duration,
};
use uuid::Uuid;

const MANIFEST: &str = "bundle.json";
const HOLDS: &str = ".holds";
const STAGING: &str = ".staging";
const LOCK: &str = ".lock";
/// The longest fetch-failure reason a report carries.
const REASON_BOUND: usize = 512;

/// What an installed bundle was verified as. Compared, never trusted for paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Manifest {
    name: String,
    version: String,
    archive_sha256: String,
    binary_sha256: String,
    executable: String,
}
impl Manifest {
    fn of(harness: &Harness) -> Self {
        Self {
            name: harness.name.clone(),
            version: harness.cli_version.clone(),
            archive_sha256: harness.bundle.archive_sha256.clone(),
            binary_sha256: harness.bundle.binary_sha256.clone(),
            executable: executable_name(&harness.name).to_owned(),
        }
    }
}

/// The executable's file name in the bundle's `bin`, as the image installs it.
pub fn executable_name(harness: &str) -> &str {
    match harness {
        "antigravity" => "agy",
        other => other,
    }
}

/// Where a sandbox sees a bundle's `bin`: the image's own harness path.
pub const SANDBOX_ROOT: &str = "/opt/aq/harnesses";
/// The in-sandbox refusals of a bundle check: the executable is absent, or its bytes differ
/// from the catalog's.
pub const BUNDLE_MISSING: i32 = 84;
pub const BUNDLE_DIGEST_MISMATCH: i32 = 85;
const CHECK: &str = r#"
bundle_payload="$bundle_executable.payload"
digest=
check_harness_bundle() {
    [ -f "$bundle_payload" ] && [ ! -L "$bundle_payload" ] || return 84
    digest=$(/usr/bin/sha256sum -- "$bundle_payload") || return 85
    [ "${digest%% *}" = "$bundle_sha256" ] || return 85
}
check_harness_bundle || {
    rc=$?
    case "$rc" in
        84) reason=sandbox_harness_bundle_missing ;;
        *) reason=sandbox_harness_bundle_digest_mismatch ;;
    esac
    actual=${digest%% *}
    echo "aq-runner: harness bundle $bundle_executable refused before any credential was read: $reason; expected $bundle_sha256 actual ${actual:-unavailable}; restore using packaging/worker/restore-harness.py" >&2
    if [[ "$actual" =~ ^[0-9a-f]{64}$ ]]; then
        (umask 077; mkdir -p -- "${bundle_stop%/*}" &&
            printf '{"type":"aq-harness-bundle-digest-mismatch","expected":"%s","actual":"%s"}\n' \
                "$bundle_sha256" "$actual" > "$bundle_stop.tmp" &&
            mv -- "$bundle_stop.tmp" "$bundle_stop")
    fi
    exit "$rc"
}
"#;

/// One attempt's installed bundle, bound read-only into its sandbox at the image's path (a
/// code-owned mount, like the checkpoint worker). The digest is the compiled catalog's, never
/// read from the bundle: the sandbox checks the executable against it before the runner reads
/// any credential.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct BundleMount {
    pub name: String,
    pub version: String,
    /// The bundle's `bin` on the node.
    pub source: PathBuf,
    pub executable: String,
    pub binary_sha256: String,
}
impl BundleMount {
    pub fn target(&self) -> String {
        format!("{SANDBOX_ROOT}/{}", self.name)
    }
    /// The CLI inside the sandbox; the launch runs this path, never one on the image's PATH.
    pub fn executable_path(&self) -> String {
        format!("{}/{}", self.target(), self.executable)
    }
    /// Codex helper staging verifies and copies the binary itself. Those runners
    /// disable startup updates in their own Codex configuration.
    pub fn launch_path(&self, codex_helpers: bool) -> String {
        let mut path = self.executable_path();
        if self.name == "codex" && codex_helpers {
            path.push_str(".payload");
        }
        path
    }
    pub fn mount(&self) -> serde_json::Value {
        serde_json::json!({
            "Type": "bind", "Source": self.source, "Target": self.target(), "ReadOnly": true,
        })
    }
    /// `runner` behind the in-sandbox check of the mounted executable.
    pub fn guard(&self, runner: &str) -> Result<String> {
        let guarded = self.guard_at(SANDBOX_ROOT, runner)?;
        let path = self.source.join(format!("{}.payload", self.executable));
        let file_context = || format!("read harness bundle {} at {}", self.name, path.display());
        ensure!(
            std::fs::symlink_metadata(&path)
                .with_context(file_context)?
                .is_file(),
            "{}: expected a regular file",
            file_context()
        );
        let mut file = std::fs::File::open(&path).with_context(file_context)?;
        let mut hasher = Sha256::new();
        std::io::copy(&mut file, &mut hasher).with_context(file_context)?;
        let actual = hex(hasher);
        ensure!(
            actual == self.binary_sha256,
            "harness bundle {} digest mismatch: expected {}, actual {}; restore using packaging/worker/restore-harness.py",
            self.name,
            self.binary_sha256,
            actual
        );
        verify_read_only(&self.source)?;
        Ok(guarded)
    }
    fn guard_at(&self, root: &str, runner: &str) -> Result<String> {
        ensure!(
            safe_component(&self.name)
                && safe_component(&self.executable)
                && self.source.is_absolute()
                && self.binary_sha256.len() == 64
                && (self.binary_sha256.bytes())
                    .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
            "harness bundle mount of {} is malformed",
            self.name
        );
        let executable = format!("{root}/{}/{}", self.name, self.executable);
        let stop = aq_handoff_note::harness::STOP_MARKER;
        Ok(format!(
            "bundle_executable='{executable}'\nbundle_sha256={}\nbundle_stop='{stop}'\n{CHECK}\n{runner}",
            self.binary_sha256
        ))
    }
}

pub struct HarnessBundles {
    root: PathBuf,
    catalog: Catalog,
    http: reqwest::Client,
    /// One reconcile at a time per root in this process (several nodes may share a root).
    reconcile: Arc<tokio::sync::Mutex<()>>,
    /// `None` until the first reconcile.
    report: Mutex<Option<Vec<HarnessBundleStatus>>>,
    fetching: Mutex<Option<HarnessBundleStatus>>,
    templates: crate::template_allowlist::NodeAdvertisements,
}

/// The reconcile guard of `root`, shared by every `HarnessBundles` of this process on it.
fn reconcile_guard(root: &Path) -> Arc<tokio::sync::Mutex<()>> {
    static GUARDS: Mutex<Option<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> = Mutex::new(None);
    let mut guards = GUARDS.lock().unwrap();
    (guards.get_or_insert_with(HashMap::new))
        .entry(root.to_path_buf())
        .or_default()
        .clone()
}

impl std::fmt::Debug for HarnessBundles {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("HarnessBundles")
            .field("root", &self.root)
            .finish_non_exhaustive()
    }
}

impl HarnessBundles {
    /// Bundles under `root`, installed only as `catalog` lists them (the compiled catalog in
    /// production).
    pub fn new(root: PathBuf, catalog: Catalog) -> Result<Self> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(30))
            .build()
            .context("build bundle HTTP client")?;
        let bundles = Self {
            reconcile: reconcile_guard(&root),
            root,
            catalog,
            http,
            report: Mutex::default(),
            fetching: Mutex::default(),
            templates: Default::default(),
        };
        if let Err(error) = bundles.check_permissions_on_startup()
            && error.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(root = %bundles.root.display(), "could not list harness bundles: {error}");
        }
        bundles.refresh_template_allowlist();
        Ok(bundles)
    }
    pub fn root(&self) -> &Path {
        &self.root
    }
    /// Run before the service starts its slots. Only legacy records with a known
    /// attempt ID are eligible. A failed inventory leaves every record in place.
    pub async fn prune_stale_legacy_holds(
        &self,
        protected: impl Future<Output = Result<HashSet<Uuid>>>,
    ) -> Result<()> {
        let bundles = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).context("list harness bundles"),
        };
        let mut legacy = Vec::new();
        for bundle in bundles {
            let bundle = bundle?;
            if bundle.file_name().as_encoded_bytes().starts_with(b".")
                || !bundle.file_type()?.is_dir()
            {
                continue;
            }
            let dir = bundle.path().join("holds");
            match std::fs::symlink_metadata(&dir) {
                Ok(metadata) if metadata.is_dir() => {}
                Ok(_) => continue,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
                Err(e) => return Err(e).with_context(|| format!("check {}", dir.display())),
            }
            let mut holds = Vec::new();
            for hold in std::fs::read_dir(&dir)? {
                let hold = hold?;
                if let Some(attempt) = hold.file_name().to_str().and_then(|n| n.parse().ok())
                    && hold.file_type()?.is_file()
                {
                    holds.push((attempt, hold.file_name()));
                }
            }
            if !holds.is_empty() {
                legacy.push((dir, holds));
            }
        }
        if legacy.is_empty() {
            return Ok(());
        }
        let protected = protected.await?;
        let _lock = self.lock()?;
        for (dir, mut holds) in legacy {
            holds.retain(|(attempt, _)| !protected.contains(attempt));
            if holds.is_empty() {
                continue;
            }
            remove_legacy_holds(&dir, holds)
                .with_context(|| format!("prune legacy harness holds in {}", dir.display()))?;
        }
        Ok(())
    }

    fn check_permissions_on_startup(&self) -> std::io::Result<()> {
        for entry in std::fs::read_dir(&self.root)? {
            let entry = entry?;
            if !entry.file_name().to_string_lossy().starts_with('.')
                && let Err(error) = verify_read_only(&entry.path())
            {
                tracing::warn!(bundle = %entry.path().display(), "{error:#}");
            }
        }
        Ok(())
    }
    /// Advertise a real download on the next control poll without claiming an
    /// installed digest or runnable models. Keep unrelated inventory intact.
    pub fn report(&self) -> Vec<HarnessBundleStatus> {
        let mut report = self.settled_report();
        if let Some(active) = self.fetching.lock().unwrap().clone() {
            report.retain(|item| item.name != active.name);
            report.push(active);
        }
        report
    }

    /// Before the first reconcile, report only verified local bundles.
    fn settled_report(&self) -> Vec<HarnessBundleStatus> {
        if let Some(report) = self.report.lock().unwrap().clone() {
            return report;
        }
        (self.catalog.harnesses.iter())
            .filter(|h| self.installed(h))
            .map(|h| HarnessBundleStatus {
                runnable_models: h.runnable_models(&h.cli_version),
                unsupported_models: Some(h.unsupported_models(&h.cli_version)),
                name: h.name.clone(),
                version: h.cli_version.clone(),
                installed: true,
                waiting: None,
                // `installed` checked the manifest equals this entry, digest included.
                bundle_digest: Some(h.bundle.archive_sha256.clone()),
            })
            .collect()
    }

    pub(crate) fn refresh_template_allowlist(&self) {
        self.templates.refresh(|| self.report());
    }

    pub fn template_allowlist<'a>(
        &'a self,
        config_path: &'a Path,
    ) -> crate::template_allowlist::Loader<'a> {
        crate::template_allowlist::Loader::new(config_path).with_node(&self.templates)
    }

    /// Reconciles unless a reconcile is running (a later poll brings the set again).
    pub async fn apply_if_idle(
        &self,
        desired: &DesiredHarnessSet,
    ) -> Option<Vec<HarnessBundleStatus>> {
        let _running = self.reconcile.clone().try_lock_owned().ok()?;
        Some(self.reconcile_locked(desired).await)
    }
    /// Installs each missing desired bundle, then removes the bundles no desired harness needs
    /// and no attempt holds. A bundle already installed is not fetched again.
    pub async fn apply(&self, desired: &DesiredHarnessSet) -> Vec<HarnessBundleStatus> {
        let _running = self.reconcile.lock().await;
        self.reconcile_locked(desired).await
    }

    async fn reconcile_locked(&self, desired: &DesiredHarnessSet) -> Vec<HarnessBundleStatus> {
        if let Err(e) = self.prepare() {
            tracing::warn!("harness bundles: {e:#}");
        }
        let mut statuses = Vec::with_capacity(desired.harnesses.len());
        for want in &desired.harnesses {
            // An installed bundle's manifest equals the catalog entry's (`installed`, or the
            // install that just wrote it), so its verified archive digest is the entry's.
            let waiting = match self.catalog_entry(&want.name, &want.version, &want.bundle_digest) {
                Err(mismatch) => Err(mismatch),
                Ok(harness) if self.installed(harness) => Ok(harness),
                Ok(harness) => match self.install(harness, desired).await {
                    Ok(()) => {
                        tracing::info!(
                            "harness bundle {} {} installed",
                            want.name,
                            harness.cli_version
                        );
                        Ok(harness)
                    }
                    Err(e) => Err(HarnessBundleWaiting::HarnessBundleFetchFailed {
                        cli: want.name.clone(),
                        version: want.version.clone(),
                        reason: bounded(&format!("{e:#}")),
                    }),
                },
            };
            let (bundle_digest, waiting, version) = match waiting {
                Ok(harness) => (
                    Some(harness.bundle.archive_sha256.clone()),
                    None,
                    &harness.cli_version,
                ),
                Err(waiting) => (None, Some(waiting), &want.version),
            };
            if let Some(waiting) = &waiting {
                tracing::warn!("harness bundle waiting: {waiting}");
            }
            statuses.push(HarnessBundleStatus {
                runnable_models: self
                    .catalog
                    .harness(&want.name)
                    .filter(|_| waiting.is_none())
                    .and_then(|h| h.runnable_models(version)),
                unsupported_models: self
                    .catalog
                    .harness(&want.name)
                    .filter(|_| waiting.is_none())
                    .map(|h| h.unsupported_models(version)),
                name: want.name.clone(),
                version: version.clone(),
                installed: waiting.is_none(),
                waiting,
                bundle_digest,
            });
        }
        if let Err(e) = self.remove_unneeded(&statuses) {
            tracing::warn!("harness bundle removal: {e:#}");
        }
        *self.report.lock().unwrap() = Some(statuses.clone());
        self.refresh_template_allowlist();
        statuses
    }

    /// Verify archive identity. Only the local catalog names the installed version.
    fn catalog_entry(
        &self,
        name: &str,
        version: &str,
        digest: &str,
    ) -> Result<&Harness, HarnessBundleWaiting> {
        let harness = self.catalog.harness(name);
        match harness {
            Some(h)
                if h.bundle.archive_sha256 == digest
                    && safe_component(&h.name)
                    && safe_component(&h.cli_version) =>
            {
                if h.cli_version != version {
                    tracing::warn!(cli = name, requested = ?version, local = %h.cli_version,
                        "Harness version labels differ for the same verified archive");
                }
                Ok(h)
            }
            _ => Err(HarnessBundleWaiting::HarnessBundleCatalogMismatch {
                cli: name.to_owned(),
                server_version: version.to_owned(),
                catalog_version: harness.map(|h| h.cli_version.clone()),
            }),
        }
    }

    fn bundle_dir(&self, name: &str, version: &str) -> PathBuf {
        self.root.join(format!("{name}-{version}"))
    }
    fn installed(&self, harness: &Harness) -> bool {
        let dir = self.bundle_dir(&harness.name, &harness.cli_version);
        read_manifest(&dir).is_some_and(|m| m == Manifest::of(harness))
            && dir
                .join("bin")
                .join(executable_name(&harness.name))
                .is_file()
            && dir
                .join("bin")
                .join(format!("{}.payload", executable_name(&harness.name)))
                .is_file()
    }
    /// The executable directory of an installed bundle (the launch mount source).
    pub fn bin_dir(&self, name: &str, version: &str) -> Option<PathBuf> {
        let harness = self
            .catalog
            .harness(name)
            .filter(|h| h.cli_version == version)?;
        self.installed(harness)
            .then(|| self.bundle_dir(name, version).join("bin"))
    }

    /// Creates the root and clears what an interrupted reconcile left in staging (only a
    /// reconcile, which holds this root's guard, writes there).
    fn prepare(&self) -> Result<()> {
        private_dir(&self.root)?;
        let staging = self.root.join(STAGING);
        if staging.exists() {
            unseal(&staging)?;
            std::fs::remove_dir_all(&staging)
                .with_context(|| format!("clear {}", staging.display()))?;
        }
        private_dir(&staging)
    }

    /// Downloads into staging, verifies, and renames the finished bundle into place. On any
    /// failure the staging directory goes and nothing is installed.
    async fn install(&self, harness: &Harness, limits: &DesiredHarnessSet) -> Result<()> {
        let stage = self.root.join(STAGING).join(Uuid::new_v4().to_string());
        private_dir(&stage)?;
        let result = self.install_staged(harness, limits, &stage).await;
        if let Err(e) = unseal(&stage)
            .and_then(|()| std::fs::remove_dir_all(&stage).context("delete staging directory"))
        {
            tracing::warn!("remove {}: {e}", stage.display());
        }
        result
    }
    async fn install_staged(
        &self,
        harness: &Harness,
        limits: &DesiredHarnessSet,
        stage: &Path,
    ) -> Result<()> {
        let archive = stage.join("archive");
        {
            // Reconciliation is serialized. Cancellation must also clear the
            // in-flight status, even when download never returns.
            struct Fetch<'a>(&'a Mutex<Option<HarnessBundleStatus>>);
            impl Drop for Fetch<'_> {
                fn drop(&mut self) {
                    *self.0.lock().unwrap() = None;
                }
            }
            let _fetch = Fetch(&self.fetching);
            *self.fetching.lock().unwrap() = Some(HarnessBundleStatus {
                name: harness.name.clone(),
                version: harness.cli_version.clone(),
                installed: false,
                waiting: None,
                runnable_models: None,
                unsupported_models: None,
                bundle_digest: None,
            });
            self.download(harness, limits, &archive).await?;
        }
        let bundle = stage.join("bundle");
        let manifest = Manifest::of(harness);
        let (member, max) = (harness.bundle.member.clone(), limits.max_bundle_bytes);
        let (from, to, verified) = (archive.clone(), bundle.clone(), manifest.clone());
        tokio::task::spawn_blocking(move || extract(&from, &to, &member, &verified, max))
            .await
            .context("bundle extraction task")??;
        std::fs::remove_file(&archive).context("remove downloaded archive")?;
        write_synced(
            &bundle.join(MANIFEST),
            &serde_json::to_vec_pretty(&manifest)?,
            0o644,
        )?;
        seal(&bundle.join("bin"))?;
        seal(&bundle.join(MANIFEST))?;
        let target = self.bundle_dir(&harness.name, &harness.cli_version);
        let _lock = self.lock()?;
        if target.exists() {
            // A bundle left from an earlier install that no longer verifies: replace it only
            // when no attempt holds it.
            ensure!(
                holders(&target)?.is_empty(),
                "{} is held and does not match the catalog",
                target.display()
            );
            self.retire(&target)?;
        }
        std::fs::rename(&bundle, &target)
            .with_context(|| format!("install {}", target.display()))?;
        seal(&target)?;
        sync_dir(&self.root)
    }

    async fn download(
        &self,
        harness: &Harness,
        limits: &DesiredHarnessSet,
        path: &Path,
    ) -> Result<()> {
        use tokio::io::AsyncWriteExt;
        let max = limits.max_bundle_bytes;
        let mut response = self
            .http
            .get(&harness.bundle.url)
            .timeout(Duration::from_millis(limits.fetch_timeout_ms))
            .send()
            .await
            .map_err(|e| anyhow::anyhow!("download {}: {}", harness.bundle.url, e.without_url()))?;
        let status = response.status();
        ensure!(
            status.is_success(),
            "download {}: vendor answered {status}",
            harness.bundle.url
        );
        if let Some(length) = response.content_length() {
            ensure!(
                length <= max,
                "archive of {length} bytes exceeds the {max}-byte bundle limit"
            );
        }
        let mut file = tokio::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
            .await
            .context("create archive file")?;
        let (mut hasher, mut total) = (Sha256::new(), 0u64);
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|e| anyhow::anyhow!("download {}: {}", harness.bundle.url, e.without_url()))?
        {
            total += chunk.len() as u64;
            ensure!(total <= max, "archive exceeds the {max}-byte bundle limit");
            hasher.update(&chunk);
            file.write_all(&chunk).await.context("write archive")?;
        }
        file.sync_all().await.context("sync archive")?;
        ensure!(
            hex(hasher) == harness.bundle.archive_sha256,
            "harness archive checksum mismatch"
        );
        Ok(())
    }

    /// Removes each bundle no desired harness needs, unless an attempt holds it. A desired
    /// harness that is waiting keeps the bundles of its name (the node keeps what it has).
    fn remove_unneeded(&self, statuses: &[HarnessBundleStatus]) -> Result<()> {
        let entries = match std::fs::read_dir(&self.root) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e).context("list harness bundles"),
        };
        for entry in entries {
            let dir = entry?.path();
            let file_name = dir.file_name().and_then(|n| n.to_str()).unwrap_or_default();
            if file_name.starts_with('.') || !dir.is_dir() {
                continue;
            }
            let needed = read_manifest(&dir).is_some_and(|m| {
                statuses.iter().any(|s| {
                    s.name == m.name
                        && (s.version == m.version || !s.installed)
                        && file_name == format!("{}-{}", m.name, m.version)
                })
            });
            if needed {
                continue;
            }
            let _lock = self.lock()?;
            let held = holders(&dir)?;
            if held.is_empty() {
                self.retire(&dir)?;
                tracing::info!("removed harness bundle {file_name}");
            } else {
                tracing::info!(
                    "harness bundle {file_name} is no longer needed; kept while {} attempt(s) hold it",
                    held.len()
                );
            }
        }
        Ok(())
    }
    /// Renames `dir` out of the installed names (atomic for a hold), then deletes it.
    fn retire(&self, dir: &Path) -> Result<()> {
        let gone = self
            .root
            .join(STAGING)
            .join(format!("removed-{}", Uuid::new_v4()));
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
        std::fs::rename(dir, &gone).with_context(|| format!("retire {}", dir.display()))?;
        unseal(&gone)?;
        std::fs::remove_dir_all(&gone).with_context(|| format!("delete {}", gone.display()))
    }

    /// The mount of `name` at `version` for `attempt`, held until [`release`](Self::release).
    /// `None` when the bundle is not installed: the launch runs the image's CLI (today's
    /// behaviour). A bundle is installed by one rename, so a half-installed one is never used.
    pub fn launch(&self, attempt: Uuid, name: &str, version: &str) -> Option<BundleMount> {
        let harness = self.catalog.harness(name)?;
        let held = self.hold(attempt, name, version);
        match held {
            Ok(source) => Some(BundleMount {
                name: name.to_owned(),
                version: version.to_owned(),
                source,
                executable: executable_name(name).to_owned(),
                binary_sha256: harness.bundle.binary_sha256.clone(),
            }),
            Err(e) => {
                tracing::info!(%attempt, "{name} {version} runs from the image: {e:#}");
                None
            }
        }
    }
    /// Records that `attempt` uses the installed bundle; it is not removed until released.
    /// Returns the executable directory.
    pub fn hold(&self, attempt: Uuid, name: &str, version: &str) -> Result<PathBuf> {
        let _lock = self.lock()?;
        let bin = self
            .bin_dir(name, version)
            .with_context(|| format!("harness bundle {name} {version} is not installed"))?;
        let dir = self.bundle_dir(name, version);
        private_dir(&holds_dir(&dir))?;
        write_synced(&holds_dir(&dir).join(attempt.to_string()), b"", 0o600)?;
        Ok(bin)
    }
    /// Releases every bundle `attempt` holds.
    pub fn release(&self, attempt: Uuid) -> Result<()> {
        if !self.root.exists() {
            return Ok(());
        }
        let _lock = self.lock()?;
        for entry in std::fs::read_dir(&self.root).context("list harness bundles")? {
            let dir = entry?.path();
            if dir
                .file_name()
                .is_some_and(|n| n.as_encoded_bytes().starts_with(b"."))
            {
                continue;
            }
            for hold in [
                holds_dir(&dir).join(attempt.to_string()),
                dir.join("holds").join(attempt.to_string()),
            ] {
                match std::fs::remove_file(&hold) {
                    Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                        return Err(e).with_context(|| format!("release {}", hold.display()));
                    }
                    _ => {}
                }
            }
        }
        Ok(())
    }
    fn lock(&self) -> Result<std::fs::File> {
        use fs2::FileExt;
        private_dir(&self.root)?;
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .mode(0o600)
            .open(self.root.join(LOCK))
            .context("open harness bundle lock")?;
        file.lock_exclusive().context("lock harness bundles")?;
        Ok(file)
    }
}

/// Releases what `attempt` holds of `bundles`, if any; a failure is logged (the bundle then
/// stays until a later release).
pub fn release(bundles: Option<&HarnessBundles>, attempt: Uuid) {
    if let Some(Err(e)) = bundles.map(|b| b.release(attempt)) {
        tracing::warn!(%attempt, "harness bundle release: {e:#}");
    }
}

/// The node's bundles as its launches see them; none until the service sets them. Runtime
/// state, not configuration: any two are equal, so a configuration compares as before.
#[derive(Clone, Debug, Default)]
pub struct NodeBundles(pub Option<Arc<HarnessBundles>>);
impl PartialEq for NodeBundles {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}
impl Eq for NodeBundles {}
impl NodeBundles {
    /// The machine's bundles under `<state_root>/harnesses`, installed only as the compiled
    /// catalog lists them; none (the image's CLIs) when they cannot be opened.
    pub fn open(state_root: &Path) -> Self {
        let root = state_root.join("harnesses");
        match HarnessBundles::new(root, aq_harness_catalog::catalog().clone()) {
            Ok(bundles) => Self(Some(Arc::new(bundles))),
            Err(e) => {
                tracing::warn!("harness bundles unavailable: {e:#}");
                Self(None)
            }
        }
    }
    /// [`HarnessBundles::launch`]; `None` (the image's CLI) without bundles.
    pub fn launch(&self, attempt: Uuid, name: &str, version: &str) -> Option<BundleMount> {
        self.0.as_ref()?.launch(attempt, name, version)
    }
    pub fn release(&self, attempt: Uuid) {
        release(self.0.as_deref(), attempt)
    }
}

/// Extracts `member` of the gzip tar `archive` to `bundle/bin/<executable>` and verifies its
/// digest; at most `max` bytes. Writes nothing outside `bundle`.
fn extract(
    archive: &Path,
    bundle: &Path,
    member: &str,
    manifest: &Manifest,
    max: u64,
) -> Result<()> {
    let file = std::fs::File::open(archive).context("open archive")?;
    let mut tar = tar::Archive::new(flate2::read::GzDecoder::new(std::io::BufReader::new(file)));
    let wanted = normal(Path::new(member));
    for entry in tar.entries().context("read harness archive")? {
        let mut entry = entry.context("read harness archive")?;
        if normal(&entry.path().context("harness archive path")?) != wanted {
            continue;
        }
        ensure!(
            entry.header().entry_type().is_file(),
            "harness archive member must be a regular file"
        );
        let bin = bundle.join("bin");
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o755)
            .create(&bin)?;
        let path = bin.join(format!("{}.payload", manifest.executable));
        let mut output = std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o700)
            .open(&path)
            .context("create harness executable")?;
        let (mut hasher, mut total, mut buffer) = (Sha256::new(), 0u64, vec![0u8; 1 << 16]);
        loop {
            let n = entry
                .read(&mut buffer)
                .context("extract harness executable")?;
            if n == 0 {
                break;
            }
            total += n as u64;
            ensure!(
                total <= max,
                "executable exceeds the {max}-byte bundle limit"
            );
            hasher.update(&buffer[..n]);
            output.write_all(&buffer[..n])?;
        }
        output.sync_all()?;
        ensure!(
            hex(hasher) == manifest.binary_sha256,
            "harness executable checksum mismatch"
        );
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o555))?;
        write_synced(
            &bin.join(&manifest.executable),
            launcher(&manifest.name)?.as_bytes(),
            0o555,
        )?;
        return Ok(());
    }
    bail!("harness archive has no member {member}")
}

fn normal(path: &Path) -> Vec<Component<'_>> {
    path.components()
        .filter(|c| !matches!(c, Component::CurDir))
        .collect()
}
fn read_manifest(dir: &Path) -> Option<Manifest> {
    serde_json::from_slice(&std::fs::read(dir.join(MANIFEST)).ok()?).ok()
}
fn holders(dir: &Path) -> Result<Vec<String>> {
    let mut held = Vec::new();
    // Respect holds left by releases which stored bookkeeping inside the bundle.
    for path in [holds_dir(dir), dir.join("holds")] {
        match std::fs::read_dir(&path) {
            Ok(entries) => {
                for entry in entries {
                    held.push(entry?.file_name().to_string_lossy().into_owned());
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e).with_context(|| format!("list holds of {}", dir.display())),
        }
    }
    Ok(held)
}
fn remove_legacy_holds(dir: &Path, holds: Vec<(Uuid, std::ffi::OsString)>) -> std::io::Result<()> {
    let permissions = match std::fs::symlink_metadata(dir) {
        Ok(metadata) if metadata.is_dir() => metadata.permissions(),
        Ok(_) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    let mode = permissions.mode();
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(mode | 0o200))?;
    let removed = holds.into_iter().try_for_each(|(attempt, name)| {
        let hold = dir.join(name);
        match std::fs::remove_file(&hold) {
            Ok(()) => tracing::info!(%attempt, hold = %hold.display(), "removed stale legacy harness hold"),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e),
        }
        Ok(())
    });
    let restored = std::fs::set_permissions(dir, permissions);
    removed.and(restored)
}
fn private_dir(path: &Path) -> Result<()> {
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(path)
        .with_context(|| format!("create {}", path.display()))
}
fn write_synced(path: &Path, bytes: &[u8], mode: u32) -> Result<()> {
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(mode)
        .open(path)
        .with_context(|| format!("write {}", path.display()))?;
    file.write_all(bytes)?;
    file.sync_all()?;
    Ok(())
}
fn sync_dir(dir: &Path) -> Result<()> {
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .with_context(|| format!("sync {}", dir.display()))
}
fn safe_component(value: &str) -> bool {
    !value.is_empty()
        && !value.starts_with('.')
        && value
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"._-".contains(&b))
}
fn hex(hasher: Sha256) -> String {
    format!("{:x}", hasher.finalize())
}
fn bounded(reason: &str) -> String {
    reason
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(REASON_BOUND)
        .collect()
}

// Holds are mutable worker bookkeeping, outside the sealed bundle.
fn holds_dir(dir: &Path) -> PathBuf {
    dir.parent()
        .unwrap()
        .join(HOLDS)
        .join(dir.file_name().unwrap())
}
fn launcher(name: &str) -> Result<String> {
    let setting = match name {
        "antigravity" => "export AGY_CLI_DISABLE_AUTO_UPDATE=true\n",
        "claude" => "export DISABLE_AUTOUPDATER=1\n",
        "opencode" => "export OPENCODE_DISABLE_AUTOUPDATE=1\n",
        "codex" => "",
        _ => bail!("no update suppression policy for harness {name}"),
    };
    let flags = if name == "codex" {
        " -c check_for_update_on_startup=false"
    } else {
        ""
    };
    Ok(format!(
        "#!/bin/sh\n{setting}launcher=$(/usr/bin/readlink -f -- \"$0\") || exit 1\nexec \"$launcher.payload\"{flags} \"$@\"\n"
    ))
}
fn seal(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        !metadata.file_type().is_symlink(),
        "bundle symlink: {}",
        path.display()
    );
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            seal(&entry?.path())?;
        }
    }
    std::fs::set_permissions(
        path,
        std::fs::Permissions::from_mode(metadata.permissions().mode() & !0o222),
    )?;
    Ok(())
}
fn verify_read_only(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    ensure!(
        !metadata.file_type().is_symlink() && metadata.permissions().mode() & 0o222 == 0,
        "harness bundle permission violation: {} is writable or a symlink",
        path.display()
    );
    if metadata.is_dir() {
        for entry in std::fs::read_dir(path)? {
            verify_read_only(&entry?.path())?;
        }
    }
    Ok(())
}
fn unseal(path: &Path) -> Result<()> {
    let metadata = std::fs::symlink_metadata(path)?;
    if metadata.is_dir() {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))?;
        for entry in std::fs::read_dir(path)? {
            unseal(&entry?.path())?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
