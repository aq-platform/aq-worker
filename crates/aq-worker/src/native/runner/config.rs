//! Operator-installed configuration, never received from a task.
use super::*;
use crate::backend::TemplateDigest;
use crate::native::adapter::{AdapterManifest, ExpectedAdapter, InstalledAdapter};
use aq_admission::{scoped_presence, transport::Feature};
use aq_machine_load::AdmissionDeferral;
use aq_node_service::template_allowlist::{Loader, TemplateAllowlistConfig};
use aq_session_protocol::{ArtifactRef, Capability, Digest, Validate};
use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::{
    fs::{Metadata, OpenOptions},
    io::Read,
    os::unix::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
};

/// Exact configuration selection. This value is not runtime eligibility.
#[derive(Clone, Debug)]
pub enum ConfiguredPreparation {
    Frozen(aq_admission::preparation_v2::Negotiation),
    Refresh(aq_admission::preparation_refresh_v1::Negotiation),
}
impl From<aq_admission::preparation_v2::Negotiation> for ConfiguredPreparation {
    fn from(value: aq_admission::preparation_v2::Negotiation) -> Self {
        Self::Frozen(value)
    }
}
impl From<aq_admission::preparation_refresh_v1::Negotiation> for ConfiguredPreparation {
    fn from(value: aq_admission::preparation_refresh_v1::Negotiation) -> Self {
        Self::Refresh(value)
    }
}
impl<'de> Deserialize<'de> for ConfiguredPreparation {
    fn deserialize<D: serde::Deserializer<'de>>(
        deserializer: D,
    ) -> std::result::Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Envelope {
            contract: ArtifactRef,
            features: Vec<String>,
        }
        let wire = Envelope::deserialize(deserializer)?;
        let old =
            aq_admission::preparation_v2::contract_artifact().map_err(serde::de::Error::custom)?;
        let old_long = aq_admission::preparation_v2::long_contract_artifact()
            .map_err(serde::de::Error::custom)?;
        let refresh = aq_admission::preparation_refresh_v1::contract_artifact()
            .map_err(serde::de::Error::custom)?;
        let refresh_long = aq_admission::preparation_refresh_v1::long_contract_artifact()
            .map_err(serde::de::Error::custom)?;
        let features = serde_json::to_value(wire.features).map_err(serde::de::Error::custom)?;
        let selected = if wire.contract == old || wire.contract == old_long {
            Self::Frozen(aq_admission::preparation_v2::Negotiation {
                contract: wire.contract,
                features: serde_json::from_value(features).map_err(serde::de::Error::custom)?,
            })
        } else if wire.contract == refresh || wire.contract == refresh_long {
            Self::Refresh(aq_admission::preparation_refresh_v1::Negotiation {
                contract: wire.contract,
                features: serde_json::from_value(features).map_err(serde::de::Error::custom)?,
            })
        } else {
            return Err(serde::de::Error::custom(
                "unsupported exact native preparation contract",
            ));
        };
        selected.validate().map_err(serde::de::Error::custom)?;
        Ok(selected)
    }
}
impl serde::Serialize for ConfiguredPreparation {
    fn serialize<S: serde::Serializer>(
        &self,
        serializer: S,
    ) -> std::result::Result<S::Ok, S::Error> {
        match self {
            Self::Frozen(n) => serde::Serialize::serialize(n, serializer),
            Self::Refresh(n) => serde::Serialize::serialize(n, serializer),
        }
    }
}
impl ConfiguredPreparation {
    pub fn validate(&self) -> Result<()> {
        match self {
            Self::Frozen(n) => n.validate()?,
            Self::Refresh(n) => n.validate()?,
        };
        Ok(())
    }
    pub(super) fn profile(&self) -> super::profile::TerminalProfile {
        match self {
            Self::Frozen(_) => super::profile::TerminalProfile::Frozen,
            Self::Refresh(_) => super::profile::TerminalProfile::Refresh,
        }
    }
    fn maximum_preparation_ms(&self) -> u64 {
        match self {
            Self::Frozen(_) => aq_admission::preparation_v2::MAX_PREPARATION_MS,
            Self::Refresh(_) => aq_admission::preparation_refresh_v1::MAX_PREPARATION_MS,
        }
    }
}

#[derive(Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NativeConfig {
    pub schema_version: u32,
    pub state_dir: PathBuf,
    pub git_socket: PathBuf,
    pub git_root: PathBuf,
    pub capacity: Limits,
    pub runtime: RuntimeIdentity,
    pub adapter: ArtifactRef,
    pub renderer: ArtifactRef,
    pub adapter_manifest: PathBuf,
    pub adapter_manifest_digest: Digest,
    pub capabilities: Vec<Capability>,
    pub features: Vec<Feature>,
    pub negotiation: ConfiguredPreparation,
    pub source_profile: ArtifactRef,
    pub maximum_preparation_ms: u64,
    pub inventory_definition: PathBuf,
    pub inventory_reference: ArtifactRef,
    pub inventory_adapter: ArtifactRef,
    pub inventory_evidence: ArtifactRef,
    pub harness_qualifications: Vec<ArtifactRef>,
    #[serde(default)]
    pub template_allowlist: Option<TemplateAllowlistConfig>,
    #[serde(default)]
    pub template_harness_qualifications: BTreeMap<String, ArtifactRef>,
    pub inventory_ttl_ms: u64,
    /// Maximum consecutive stale-input refusals before declining (default 3).
    #[serde(default = "default_admission_race_limit")]
    pub admission_race_limit: u32,
    #[serde(default)]
    pub executor: Option<super::codex::ExecutorConfig>,
    /// Spec 0016 §5.3: the node's per-project repositories and its git.
    #[serde(default)]
    pub node_git: Option<aq_node_git::Config>,
}
fn default_admission_race_limit() -> u32 {
    3
}
fn file_version(file: &Metadata) -> (u64, i64, i64, i64, i64) {
    (
        file.len(),
        file.mtime(),
        file.mtime_nsec(),
        file.ctime(),
        file.ctime_nsec(),
    )
}
fn validate_private_metadata(path: &Path, before: &Metadata, maximum: usize) -> Result<()> {
    let why = match (before.mode() & 0o7777, before.len()) {
        _ if !before.is_file() => "not a regular file".into(),
        _ if before.uid() != unsafe { libc::geteuid() } => "not owned by you".into(),
        (mode, _) if mode != 0o600 => format!("mode {mode:04o}, 0600 is required"),
        (_, len) if !(1..=maximum as u64).contains(&len) => format!("size {len}, max {maximum}"),
        _ => String::new(),
    };
    ensure!(why.is_empty(), "native config {}: {why}", path.display());
    Ok(())
}
pub(super) fn private_file(path: &Path, maximum: usize) -> Result<Vec<u8>> {
    crate::native::require_canonical_path(path, "native configuration", None)?;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(path)?;
    let before = file.metadata()?;
    validate_private_metadata(path, &before, maximum)?;
    let mut bytes = Vec::new();
    (&file).take(maximum as u64 + 1).read_to_end(&mut bytes)?;
    let after = file.metadata()?;
    let named = std::fs::symlink_metadata(path)?;
    ensure!(
        bytes.len() <= maximum
            && before.len() == bytes.len() as u64
            && file_version(&before) == file_version(&after)
            && named.is_file()
            && (named.dev(), named.ino()) == (before.dev(), before.ino()),
        "native configuration changed"
    );
    Ok(bytes)
}
/// In a slot's `current`: the operation id of a `worker.capabilities.refresh` the receiver
/// (`capabilities_refresh_v1`) passed on. The slot's next poll reprobes and reports afresh.
pub const CAPABILITIES_REFRESH: &str = "capabilities-refresh";
/// Beside [`CAPABILITIES_REFRESH`], once the slot acted on that order: `<order>\n<code>`, the
/// admission deferral code after the reprobe (empty when the node admits).
pub const CAPABILITIES_REFRESHED: &str = "capabilities-refreshed";

impl NativeConfig {
    /// The Codex helper directory a launch of `manifest` copies into its sandbox.
    pub(super) fn codex_helpers(
        &self,
        manifest: &aq_session_protocol::LaunchManifest,
    ) -> Option<&std::path::Path> {
        let codex = self.docker_settings()?.codex.as_ref()?;
        (manifest.harness.harness.as_str() == "codex")
            .then_some(codex.runtime_bundle.as_deref())
            .flatten()
    }
    fn docker_settings(&self) -> Option<&ClaudeDockerSettings> {
        match &self.executor {
            Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) => Some(settings),
            _ => None,
        }
    }
    /// Read-only sibling snapshots are bound from the slot's Git root into the sandbox.
    fn read_only_mounts(&self) -> std::result::Result<(), String> {
        let settings = self
            .docker_settings()
            .ok_or("the native executor is not docker-local")?;
        let paths = settings.host.docker_local.project_bind_paths().ok_or(
            "no worker-to-daemon path mapping (workspace_bind_paths or AQ_WORKER_DAEMON_STATE_ROOT)",
        )?;
        paths
            .on_daemon(&self.git_root)
            .map(drop)
            .map_err(|e| format!("{e:#}"))
    }
    /// Probe `lfs_v1`, `submodule_v1` and `leased_branch_v1` from the actual trusted runtime, now.
    pub fn git_feature_report(&self) -> aq_node_git::features::FeatureReport {
        let node = self.node_git.as_ref().map(|c| {
            aq_node_git::NodeGit::new(
                c.git.clone(),
                c.repositories.clone(),
                (c.author_name.clone(), c.author_email.clone()),
                c.limits(),
            )
        });
        aq_node_git::features::FeatureProbe {
            node: node.as_ref(),
            read_only_mounts: self.read_only_mounts(),
        }
        .run()
    }
    /// The capabilities one registration advertises: the configured ones without
    /// any source-feature claim, plus exactly the features proven by a fresh probe.
    pub fn registered_capabilities(&self) -> Result<Vec<Capability>> {
        let report = self.git_feature_report();
        crate::native::git_features::record(&report);
        crate::native::git_features::advertised(&self.capabilities, &report)
    }
    pub(super) async fn check_checkpoint_worker(
        &self,
        manifest: &aq_session_protocol::LaunchManifest,
    ) -> Result<()> {
        use crate::backend::docker_local::DockerLocalBackend as Docker;
        use crate::native::launch::claude_docker::own_driver;
        let Some(settings) = self.docker_settings() else {
            return Ok(());
        };
        let host = &settings.host;
        if manifest.harness.environment.id.as_str() == crate::play::ENVIRONMENT {
            let offered = host
                .docker_local
                .clone()
                .offered_template(&manifest.harness.environment, &host.template)?;
            let policy = crate::play::grant(
                &host.root,
                manifest,
                offered.as_str(),
                host.agent_channel.is_required(),
            )?
            .context("missing live game policy")?;
            crate::play::probe(&policy).await?;
        }
        if !host.agent_channel.is_required()
            || !(aq_handoff_note::harness::runs_claude_recipe(manifest.harness.harness.as_str())
                || manifest.harness.harness.as_str() == "codex")
        {
            return Ok(());
        }
        let mut docker = host.docker_local.clone();
        let template = docker.offered_template(&manifest.harness.environment, &host.template)?;
        let worker = own_driver()?.0.checkpoint_worker();
        Docker::connect_unix(docker)
            .await?
            .check_checkpoint_worker(&worker, &template)
            .await
    }

    /// Why the node cannot admit a sandbox now, if it cannot. A disk shortfall first
    /// reclaims idle build outputs on the affected filesystem and checks again.
    pub(super) async fn check_backend_admission(&self) -> Result<(), AdmissionDeferral> {
        self.check_backend_admission_refreshing(false).await
    }

    /// As [`Self::check_backend_admission`]; `refresh` (a `worker.capabilities.refresh` order)
    /// probes the environment requirements afresh instead of reusing a recent result.
    pub(super) async fn check_backend_admission_refreshing(
        &self,
        refresh: bool,
    ) -> Result<(), AdmissionDeferral> {
        // A node that cannot complete requests to the server cannot launch what it is offered.
        aq_node_service::transport_health::deferral().map_or(Ok(()), Err)?;
        use aq_sandbox_archive::docker_engine::admit_reclaiming;
        let Some(settings) = self.docker_settings() else {
            return Ok(());
        };
        let journal = fs2::available_space(self.state_dir.join("journal"));
        let minimum = crate::config::MINIMUM_FREE_JOURNAL_BYTES;
        AdmissionDeferral::check_free(journal, minimum, "native_journal")?;
        let (docker, cache) = (&settings.host.docker_local, &settings.host.build_cache);
        let reclaim = || docker.daemon.reclaim_build_cache(cache.clone());
        admit_reclaiming(|| docker.check_admission(), reclaim).await?;
        (self.check_environment_requirements(self.requirements_max_age(refresh))).await
    }

    /// How old a requirement probe's result may be: none on a `worker.capabilities.refresh`
    /// order, else [`Self::requirements_recheck`].
    pub(super) fn requirements_max_age(&self, refresh: bool) -> std::time::Duration {
        match refresh {
            true => std::time::Duration::ZERO,
            false => self.requirements_recheck(),
        }
    }

    /// The `worker.capabilities.refresh` order (its operation id) the receiver left in this
    /// slot's `current` ([`CAPABILITIES_REFRESH`]) that the slot has not yet acted on.
    pub(super) fn capabilities_refresh_order(&self) -> Option<String> {
        let order = std::fs::read_to_string(self.state_dir.join(CAPABILITIES_REFRESH)).ok()?;
        let order = order.trim();
        Uuid::parse_str(order).ok()?;
        let done = std::fs::read_to_string(self.state_dir.join(CAPABILITIES_REFRESHED))
            .unwrap_or_default();
        (done.split('\n').next() != Some(order)).then(|| order.to_owned())
    }

    /// Records that this slot acted on `order`: `<order>\n<deferral code, or empty>`, which
    /// the receiver reports as the refresh's outcome.
    pub(super) fn acknowledge_capabilities_refresh(
        &self,
        order: &str,
        deferral: Option<&AdmissionDeferral>,
    ) {
        let text = format!("{order}\n{}", deferral.map_or("", |d| d.code.as_str()));
        let (path, staged) = (
            self.state_dir.join(CAPABILITIES_REFRESHED),
            self.state_dir.join(".capabilities-refreshed.tmp"),
        );
        if let Err(error) =
            std::fs::write(&staged, text).and_then(|()| std::fs::rename(&staged, &path))
        {
            tracing::warn!(%error, "could not record the capabilities refresh");
        }
    }

    /// How long a requirement probe's result stands: half the inventory TTL, the idle
    /// interval at which the node renews the capabilities it reports, and at least one
    /// idle poll.
    fn requirements_recheck(&self) -> std::time::Duration {
        std::time::Duration::from_millis(self.inventory_ttl_ms / 2)
            .max(aq_node_service::polling::IDLE_POLL_INTERVAL)
    }

    /// Whether this node's copy of its environments (the launch template's image) has what
    /// each one requires; a result younger than `max_age` stands. Missing: the node defers
    /// admission with a code naming the requirement and path, so it takes none of their
    /// offers and the machine report shows why.
    pub(super) async fn check_environment_requirements(
        &self,
        max_age: std::time::Duration,
    ) -> Result<(), AdmissionDeferral> {
        use crate::backend::docker_local::{DockerLocalBackend as Docker, RequirementError};
        use aq_sandbox_archive::docker_engine::environment_requirements::RequirementChecks;
        static CHECKS: std::sync::LazyLock<RequirementChecks> =
            std::sync::LazyLock::new(RequirementChecks::default);
        let Some(settings) = self.docker_settings() else {
            return Ok(());
        };
        let (docker, template) = (&settings.host.docker_local, &settings.host.template);
        let mut environments: Vec<&str> = std::iter::once(&settings.environment)
            .chain(settings.codex.as_ref().map(|c| &c.environment))
            .chain(settings.opencode.as_ref().map(|o| &o.environment))
            .chain(settings.antigravity.as_ref().map(|a| &a.environment))
            .map(|environment| environment.id.as_str())
            .filter(|id| docker.environment_requirements.contains_key(*id))
            .collect();
        environments.sort_unstable();
        environments.dedup();
        for environment in environments {
            let requirements = &docker.environment_requirements[environment];
            let key =
                serde_json::json!([docker.socket, template.as_str(), environment, requirements])
                    .to_string();
            let checked = CHECKS
                .check(&key, max_age, || async {
                    let unverified = || RequirementError::Probe {
                        environment: environment.to_owned(),
                    };
                    let mut backend = Docker::connect_unix(docker.clone())
                        .await
                        .map_err(|_| unverified())?;
                    let probed =
                        (backend.check_environment_requirements(environment, template)).await;
                    // Logged when probed, not on each poll that reuses the result.
                    if let Err(error) = &probed {
                        tracing::warn!(environment, code = %error.code(), "{error}");
                    }
                    probed
                })
                .await;
            if let Err(error) = checked {
                return Err(AdmissionDeferral::new(error.code(), None));
            }
        }
        Ok(())
    }

    /// The digest of the template image this node launches, as its sandbox daemon resolves it:
    /// `None` without a docker-local template, or while that image is not present there.
    pub(super) async fn resolved_launch_template(&self) -> Option<crate::backend::TemplateDigest> {
        use crate::backend::docker_local::DockerLocalBackend as Docker;
        let settings = self.docker_settings()?;
        let (docker, template) = (&settings.host.docker_local, &settings.host.template);
        let backend = Docker::connect_unix(docker.clone());
        let resolved = async { backend.await?.resolve_template(template).await }.await;
        if !matches!(resolved, Ok(Some(_))) {
            let template = template.as_str();
            tracing::warn!(
                template,
                ?resolved,
                "launch template image not resolved: none reported"
            );
        }
        resolved.ok().flatten()
    }

    /// Workspace transfers stream without an aggregate byte ceiling. Report
    /// whether a task PostgreSQL can run. That needs a
    /// `project_environments` build and a qualified sandbox daemon whose user namespace maps the
    /// runner and database accounts; a single-UID daemon cannot, whatever images it holds.
    pub(super) async fn sandbox_capacity(&self) -> crate::native::http::SandboxCapacity {
        use crate::backend::docker_local::{DockerLocalBackend as Docker, UnixSocketTransport};
        let Some(settings) = self.docker_settings() else {
            return Default::default();
        };
        let docker = &settings.host.docker_local;
        let postgres = cfg!(feature = "project_environments")
            && Docker::connect_unix(docker.clone()).await.is_ok()
            && aq_sandbox_archive::docker_engine::maps_task_postgres_accounts(
                &UnixSocketTransport::new(docker.socket.clone()),
                std::time::Duration::from_millis(docker.api_timeout_ms),
            )
            .await;
        if !postgres {
            tracing::info!("task PostgreSQL not reported: the sandbox daemon cannot run it");
        }
        crate::native::http::SandboxCapacity {
            // Keep the existing capacity wire contract: None means no executor.
            // Streaming has no aggregate copy ceiling; report the representable maximum.
            copy_bound_bytes: Some(u64::MAX),
            postgres,
        }
    }

    /// The slot's aq-git and, when `node_git` is configured, the node's git with its remote.
    pub fn git_client(&self, worker: &crate::config::WorkerConfig) -> Result<GitClient> {
        let mut git = GitClient::new(&self.git_socket, &self.git_root)?;
        git.node = self.git_node(worker);
        Ok(git)
    }
    /// Node Git remains available after the slot's aq-git service has stopped.
    pub fn git_node(&self, worker: &crate::config::WorkerConfig) -> Option<Arc<aq_node_git::Node>> {
        let node = self.node_git.as_ref()?;
        let cf = worker
            .cf_client_id
            .as_deref()
            .zip(worker.cf_client_secret.as_deref());
        let remote = aq_node_git::Remote::new(&worker.server_url, &worker.credential, cf);
        Some(node.node(remote).into())
    }
    pub fn load(path: &Path) -> Result<Self> {
        Self::load_for_node(Loader::new(path))
    }
    pub fn load_for_node(loader: Loader<'_>) -> Result<Self> {
        let bytes = private_file(loader.config_path, 65536)?;
        let config: Self =
            serde_json::from_slice(&bytes).context("invalid native configuration")?;
        config.validate()?;
        config.validate_template_harnesses(loader)?;
        Ok(config)
    }
    fn validate_template_harnesses(&self, loader: Loader<'_>) -> Result<()> {
        let Some(allowlist) = &self.template_allowlist else {
            ensure!(
                self.template_harness_qualifications.is_empty(),
                "template harness qualifications require an allowlist"
            );
            return Ok(());
        };
        let settings = self
            .docker_settings()
            .context("a native template allowlist requires the docker-local executor")?;
        let host = &settings.host;
        let ad = loader.launch_template(
            allowlist,
            host.template.as_str(),
            host.docker_local
                .templates
                .iter()
                .map(|t| t.digest.as_str()),
        )?;
        allowlist.validate_qualifications(
            &ad,
            &[
                ("opencode", settings.opencode.is_some()),
                ("antigravity", settings.antigravity.is_some()),
            ],
            settings.opencode.as_ref().and_then(|o| o.endpoints()),
            &self.harness_qualifications,
            &self.template_harness_qualifications,
        )
    }

    /// Keep model transport and CLI identity separate. Existing provider-record
    /// nodes hold the bundle qualification in the base list.
    pub fn inventory_profile(
        &self,
        resolved: Option<&TemplateDigest>,
    ) -> (
        Vec<ArtifactRef>,
        Option<aq_opencode_mapper::ollama::Endpoints>,
    ) {
        let settings = self.docker_settings();
        let endpoint = settings
            .and_then(|s| s.opencode.as_ref())
            .filter(|_| self.template_allowlist.as_ref().is_none_or(|a| a.opencode))
            .and_then(|o| o.endpoints());
        aq_node_service::ollama_inventory::profile(
            &self.harness_qualifications,
            &self.template_harness_qualifications,
            settings.is_some_and(|s| resolved == Some(&s.host.template)),
            endpoint,
        )
    }
    pub fn validate(&self) -> Result<()> {
        ensure!(
            self.schema_version == 1
                && self.admission_race_limit > 0
                && (1..=aq_protocol::MAX_NODE_SLOTS).contains(&self.capacity.slots)
                && self.capacity.memory_bytes > 0
                && self.capacity.cpu_millis > 0
                && self.capacity.disk_bytes > 0,
            "native capacity/version"
        );
        self.validate_storage()?;
        self.validate_preparation()?;
        self.validate_references()
    }
    fn validate_storage(&self) -> Result<()> {
        crate::native::require_canonical_path(&self.state_dir, "native state directory", None)?;
        ensure!(
            self.git_root.starts_with(&self.state_dir)
                && self.git_root != self.state_dir
                && self.git_socket.is_absolute(),
            "native storage scope"
        );
        let m = std::fs::symlink_metadata(&self.state_dir)?;
        ensure!(
            m.is_dir() && m.uid() == unsafe { libc::geteuid() } && m.mode() & 0o7777 == 0o700,
            "native private state owner"
        );
        Ok(())
    }
    fn validate_preparation(&self) -> Result<()> {
        self.negotiation.validate()?;
        ensure!(
            (1..=self.negotiation.maximum_preparation_ms()).contains(&self.maximum_preparation_ms),
            "native preparation maximum"
        );
        ensure!(
            self.capabilities.len() <= 64
                && self.features.len() <= 4
                && !self.harness_qualifications.is_empty()
                && self.harness_qualifications.len() <= 32,
            "native advertised bounds"
        );
        ensure!(
            self.features.iter().copied().collect::<BTreeSet<_>>().len() == self.features.len(),
            "duplicate native features"
        );
        ensure!(
            self.harness_qualifications
                .iter()
                .map(|r| r.digest.as_str())
                .collect::<BTreeSet<_>>()
                .len()
                == self.harness_qualifications.len(),
            "duplicate native harness qualifications"
        );
        Ok(())
    }
    fn validate_references(&self) -> Result<()> {
        aq_session_protocol::require_capabilities(&[], &self.capabilities)?;
        for c in &self.capabilities {
            c.validate()?;
        }
        for r in [
            &self.runtime.runtime,
            &self.runtime.qualification,
            &self.adapter,
            &self.renderer,
            &self.source_profile,
            &self.inventory_reference,
            &self.inventory_adapter,
            &self.inventory_evidence,
        ]
        .into_iter()
        .chain(self.harness_qualifications.iter())
        {
            r.id.validate()?;
            r.version.validate()?;
        }
        Ok(())
    }
    pub fn installed_adapter(&self) -> Result<InstalledAdapter> {
        self.validate()?;
        let manifest = AdapterManifest::decode(&private_file(&self.adapter_manifest, 16384)?)?;
        InstalledAdapter::open(
            manifest,
            ExpectedAdapter {
                manifest_digest: &self.adapter_manifest_digest,
                adapter: &self.adapter,
                runtime: &self.runtime.runtime,
                qualification: &self.runtime.qualification,
                renderer: &self.renderer,
            },
        )
    }
    pub(super) fn presence_profile(&self) -> Result<QualifiedPresenceProfile> {
        let bytes = private_file(&self.inventory_definition, 8192)?;
        let definition: scoped_presence::Qualification = serde_json::from_slice(&bytes)?;
        ensure!(
            definition.runtime == self.runtime.runtime
                && definition.runtime_qualification == self.runtime.qualification
                && (1000..=definition.maximum_ttl_ms).contains(&self.inventory_ttl_ms),
            "native inventory runtime/TTL"
        );
        QualifiedPresenceProfile::from_definition(
            self.inventory_reference.clone(),
            &bytes,
            &self.inventory_adapter,
            &self.inventory_evidence,
        )
    }
}
