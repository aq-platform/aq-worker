//! Runtime evidence for the independent workspace source features `lfs_v1` and
//! `submodule_v1`. Each registration probes the actual trusted installation again,
//! so no verdict survives an upgrade, downgrade or removed client. A missing Git LFS
//! client makes only `lfs_v1` ineligible. A missing read-only mount mapping makes
//! only `submodule_v1` ineligible. `leased_branch_v1` needs only node Git.
use super::*;
use crate::workspaces::{LFS_FEATURE, SUBMODULE_FEATURE};
use sha2::{Digest as _, Sha256};
use std::collections::BTreeSet;

pub const REPORT_SCHEMA_VERSION: u32 = 1;
/// An attempt may start on, and push only to, another task's leased branch
/// (a delivery repair grant: nonzero `lease`, `update_from_main`). Checked at hydration
/// (`grant_task` in aq-worker) and pushed under the lease like the task's own branch.
pub const LEASED_BRANCH_FEATURE: &str = "leased_branch_v1";
/// Fixed probe payload. The client's pointer must match an independent SHA-256.
const PROBE_BYTES: &[u8] = b"aq-worker lfs_v1 probe\n";

/// An executable the verdicts depend on, identified by its actual bytes.
#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RuntimeComponent {
    pub name: String,
    pub path: String,
    pub sha256: String,
    pub bytes: u64,
    pub version: String,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureEvidence {
    pub id: String,
    pub supported: bool,
    /// The feature-specific remedy; absent when supported.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<String>,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FeatureReport {
    pub schema_version: u32,
    /// SHA-256 over components and verdicts: a changed runtime changes it.
    pub runtime_fingerprint: String,
    pub components: Vec<RuntimeComponent>,
    pub features: Vec<FeatureEvidence>,
}

impl FeatureReport {
    pub fn supported(&self) -> BTreeSet<&str> {
        self.features
            .iter()
            .filter(|f| f.supported)
            .map(|f| f.id.as_str())
            .collect()
    }
    pub fn refusal(&self, id: &str) -> Option<&str> {
        self.features
            .iter()
            .find(|f| f.id == id)
            .and_then(|f| f.refusal.as_deref())
    }
}

/// What the probe may observe. The caller supplies the mount verdict from its
/// executor configuration; Git and Git LFS are executed here.
pub struct FeatureProbe<'a> {
    pub node: Option<&'a NodeGit>,
    /// Whether per-attempt read-only snapshots can be bound into the sandbox.
    pub read_only_mounts: std::result::Result<(), String>,
}

impl FeatureProbe<'_> {
    pub fn run(self) -> FeatureReport {
        let mut components = Vec::new();
        let git = match self.node {
            None => Err("node Git is not configured (native `node_git`)".to_owned()),
            Some(node) => node.git_component().map(|c| components.push(c)),
        };
        let leased = git.clone();
        let lfs = git.clone().and_then(|()| {
            let node = self.node.expect("checked");
            let component = node.lfs_component()?;
            node.lfs_pointer_probe()?;
            components.push(component);
            Ok(())
        });
        let submodule = git.and_then(|()| {
            self.read_only_mounts
                .clone()
                .map_err(|e| format!("read-only sibling mounts unavailable: {e}"))
        });
        let features = [
            (LFS_FEATURE, lfs),
            (SUBMODULE_FEATURE, submodule),
            (LEASED_BRANCH_FEATURE, leased),
        ]
        .into_iter()
        .map(|(id, verdict)| FeatureEvidence {
            id: id.into(),
            supported: verdict.is_ok(),
            refusal: verdict.err(),
        })
        .collect::<Vec<_>>();
        let mut hash = Sha256::new();
        hash.update(b"aq.worker.git-features.v1\0");
        hash.update(serde_json::to_vec(&(&components, &features)).expect("plain data"));
        FeatureReport {
            schema_version: REPORT_SCHEMA_VERSION,
            runtime_fingerprint: hex(&hash.finalize()),
            components,
            features,
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// Hash the actual executable bytes behind `path`, following links once resolved.
fn identify(
    name: &str,
    path: &Path,
    version: String,
) -> std::result::Result<RuntimeComponent, String> {
    use std::io::Read as _;
    let resolved = std::fs::canonicalize(path).map_err(|e| format!("{name} absent: {e}"))?;
    let mut file = std::fs::File::open(&resolved).map_err(|e| format!("{name} unreadable: {e}"))?;
    let mut hash = Sha256::new();
    let mut buffer = vec![0; 64 * 1024];
    let mut bytes = 0u64;
    loop {
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("{name} unreadable: {e}"))?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        hash.update(&buffer[..n]);
    }
    Ok(RuntimeComponent {
        name: name.into(),
        path: resolved.display().to_string(),
        sha256: hex(&hash.finalize()),
        bytes,
        version,
    })
}

impl NodeGit {
    fn git_component(&self) -> std::result::Result<RuntimeComponent, String> {
        let version = self
            .ok(Path::new("/"), &["--version"], None)
            .map_err(|e| format!("trusted Git unusable: {e:#}"))?;
        identify("git", &self.git, version)
    }

    /// The `git-lfs` Git itself selects from the trusted search path.
    fn lfs_component(&self) -> std::result::Result<RuntimeComponent, String> {
        let version = self.offline_lfs_version().map_err(|e| format!("{e:#}"))?;
        let path = self
            .trusted_path()
            .split(':')
            .map(|dir| Path::new(dir).join("git-lfs"))
            .find(|p| p.is_file())
            .ok_or_else(|| lfs::MISSING_CLIENT.to_owned())?;
        identify("git-lfs", &path, version)
    }

    /// The client must produce the exact pointer for known bytes, offline.
    fn lfs_pointer_probe(&self) -> std::result::Result<(), String> {
        let dir = tempfile::tempdir().map_err(|e| format!("LFS probe scratch: {e}"))?;
        let file = dir.path().join("probe.bin");
        std::fs::write(&file, PROBE_BYTES).map_err(|e| format!("LFS probe scratch: {e}"))?;
        let argument = format!("--file={}", file.display());
        let pointer = self
            .ok(dir.path(), &["lfs", "pointer", &argument], None)
            .map_err(|e| format!("{}: {e:#}", lfs::MISSING_CLIENT))?;
        let expected = format!(
            "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}",
            hex(&Sha256::digest(PROBE_BYTES)),
            PROBE_BYTES.len()
        );
        if pointer != expected {
            return Err(format!(
                "Git LFS client produced an unexpected pointer; reinstall the pinned Git LFS: {pointer:?}"
            ));
        }
        Ok(())
    }
}

#[cfg(test)]
#[path = "features/tests.rs"]
mod tests;
