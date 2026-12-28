//! What an environment needs from a node's local copy of it (its template image), and the
//! credential-free probe that proves the copy has it before the node takes the
//! environment's work.
//!
//! Requirements are operator-owned configuration, keyed by environment id. A probe starts
//! one throwaway container of the image (no network, no mounts, read-only root) that tests
//! each declared path. The paths reach the container as arguments, never as shell text.
use super::{Api, DockerMethod, DockerTransport};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::Duration;
use tokio::time::Instant;
use uuid::Uuid;

/// The most requirements one environment may declare (the probe's exit codes 101..=116).
pub const MAX_REQUIREMENTS: usize = 16;
/// The longest requirement path, in bytes.
pub const MAX_PATH_BYTES: usize = 255;
/// The longest code a requirement failure reports (worker-machine/v1 `sandbox_admission`).
pub const MAX_CODE_BYTES: usize = 64;
/// First probe exit code: requirement `n` (1-based) missing exits `MISSING_EXIT + n`.
const MISSING_EXIT: i64 = 100;
const SCRIPT: &str = r#"n=0
for spec do
    n=$((n + 1))
    path=${spec#*:}
    case $spec in
        container_runtime:*) [ -f "$path" ] && [ -x "$path" ] ;;
        *) [ -e "$path" ] ;;
    esac || exit $((100 + n))
done
"#;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RequirementKind {
    /// A toolchain or cache directory the environment's work builds with (`/opt/aq-rust`).
    Toolchain,
    /// A container runtime executable the environment's work runs (`/usr/bin/podman`).
    ContainerRuntime,
}
impl RequirementKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Toolchain => "toolchain",
            Self::ContainerRuntime => "container_runtime",
        }
    }
}
impl std::fmt::Display for RequirementKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// One path the local copy of an environment must have.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Requirement {
    pub requirement: RequirementKind,
    /// Absolute container path.
    pub path: String,
}
impl Requirement {
    pub fn validate(&self) -> Result<(), &'static str> {
        let path = self.path.as_str();
        let plain = path.starts_with('/')
            && path.len() <= MAX_PATH_BYTES
            && !path.bytes().any(|b| b.is_ascii_control())
            && path[1..]
                .split('/')
                .all(|part| !matches!(part, "" | "." | ".."));
        if plain {
            Ok(())
        } else {
            Err("environment requirement path must be a plain absolute path of at most 255 bytes")
        }
    }
}

/// Checks a list of requirements for one environment: 1..=16 valid entries.
pub fn validate(requirements: &[Requirement]) -> Result<(), &'static str> {
    if requirements.is_empty() || requirements.len() > MAX_REQUIREMENTS {
        return Err("an environment declares 1 to 16 requirements");
    }
    requirements.iter().try_for_each(Requirement::validate)
}

/// Why a node does not take an environment's work.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum RequirementError {
    /// The local copy lacks a declared requirement.
    #[error("environment {environment}: {requirement} {path} is missing from this node's copy")]
    Missing {
        environment: String,
        requirement: RequirementKind,
        path: String,
    },
    /// The environment's template image is not on the sandbox daemon.
    #[error("environment {environment}: its template image is not on the sandbox daemon")]
    ImageMissing { environment: String },
    /// The probe could not run, so the copy is not known to be complete.
    #[error("environment {environment}: its requirements could not be checked")]
    Probe { environment: String },
}
impl RequirementError {
    /// The bounded `[a-z0-9_]` code reported as the node's admission deferral. A missing
    /// requirement names its kind and its path (`environment_toolchain_missing_opt_aq_rust`).
    pub fn code(&self) -> String {
        match self {
            Self::Missing {
                requirement, path, ..
            } => {
                let mut code = format!("environment_{requirement}_missing");
                for part in path.split(|c: char| !c.is_ascii_alphanumeric()) {
                    if !part.is_empty() {
                        code.push('_');
                        code.push_str(&part.to_ascii_lowercase());
                    }
                }
                code.truncate(MAX_CODE_BYTES);
                code.trim_end_matches('_').to_owned()
            }
            Self::ImageMissing { .. } => "environment_requirements_template_missing".into(),
            Self::Probe { .. } => "environment_requirements_unverified".into(),
        }
    }
}

/// Probes `image` for every requirement of `environment`, in order; the first missing one is
/// the error.
pub async fn probe<T: DockerTransport>(
    api: &Api<T>,
    image: &str,
    environment: &str,
    requirements: &[Requirement],
) -> Result<(), RequirementError> {
    use DockerMethod::{Delete, Post};
    let unverified = || RequirementError::Probe {
        environment: environment.to_owned(),
    };
    validate(requirements).map_err(|_| unverified())?;
    let mut command = vec![SCRIPT.to_owned(), "aq-environment-requirements".into()];
    command.extend(
        requirements
            .iter()
            .map(|r| format!("{}:{}", r.requirement, r.path)),
    );
    let name = format!("aq-requirements-probe-{}", Uuid::new_v4());
    let body = json!({
        "Image": image,
        "Entrypoint": ["/bin/sh", "-c"],
        "Cmd": command,
        "Env": [],
        "Labels": {},
        "HostConfig": {
            "Mounts": [],
            "ReadonlyRootfs": true,
            "NetworkMode": "none",
            "CapDrop": ["ALL"],
            "SecurityOpt": ["no-new-privileges"],
            "Memory": 64 * 1024 * 1024,
            "PidsLimit": 16
        }
    });
    let path = format!("/containers/{name}");
    let created = api
        .send(
            Post,
            &format!("/containers/create?name={name}"),
            Some(&body),
        )
        .await;
    let result = match created {
        Ok(reply) if reply.status == 201 => probe_exit(api, &path).await,
        Ok(reply) if reply.status == 404 => {
            return Err(RequirementError::ImageMissing {
                environment: environment.to_owned(),
            });
        }
        _ => Err(None),
    };
    // The unique name belongs to this probe, including when create timed out.
    let removed = api
        .send(Delete, &format!("{path}?force=true&v=true"), None)
        .await;
    if !matches!(removed, Ok(reply) if matches!(reply.status, 204 | 404)) {
        tracing::error!(%name, "environment requirements probe cleanup failed");
        return Err(unverified());
    }
    match result {
        Ok(()) => Ok(()),
        Err(Some(index)) => {
            let missing = &requirements[index];
            Err(RequirementError::Missing {
                environment: environment.to_owned(),
                requirement: missing.requirement,
                path: missing.path.clone(),
            })
        }
        Err(None) => Err(unverified()),
    }
}

/// The container's exit: `Ok`, the index of the first missing requirement, or `None`
/// when the probe itself failed.
async fn probe_exit<T: DockerTransport>(api: &Api<T>, path: &str) -> Result<(), Option<usize>> {
    let started = api
        .send(DockerMethod::Post, &format!("{path}/start"), None)
        .await
        .map_err(|_| None)?;
    if started.status != 204 {
        return Err(None);
    }
    let waited = api
        .send(
            DockerMethod::Post,
            &format!("{path}/wait?condition=not-running"),
            None,
        )
        .await
        .map_err(|_| None)?;
    if waited.status != 200 {
        return Err(None);
    }
    let reply: Value = serde_json::from_slice(&waited.body).map_err(|_| None)?;
    match reply["StatusCode"].as_i64() {
        Some(0) => Ok(()),
        Some(code) if (1..=MAX_REQUIREMENTS as i64).contains(&(code - MISSING_EXIT)) => {
            Err(Some((code - MISSING_EXIT - 1) as usize))
        }
        _ => Err(None),
    }
}

/// The last probe result per local copy, so the admission check probes once per
/// `max_age` (and again at once when asked to), not on every poll.
#[derive(Default)]
pub struct RequirementChecks(Mutex<HashMap<String, Checked>>);
/// When a probe ran, and its result.
type Checked = (Instant, Result<(), RequirementError>);
impl RequirementChecks {
    /// The recorded result for `key` while it is younger than `max_age`; else `probe`'s,
    /// recorded unless the probe could not run (that is tried again at the next check).
    /// `Duration::ZERO` always probes.
    pub async fn check<F>(
        &self,
        key: &str,
        max_age: Duration,
        probe: impl FnOnce() -> F,
    ) -> Result<(), RequirementError>
    where
        F: std::future::Future<Output = Result<(), RequirementError>>,
    {
        let recorded = self.0.lock().unwrap().get(key).cloned();
        if let Some((at, result)) = recorded
            && at.elapsed() < max_age
        {
            return result;
        }
        let result = probe().await;
        let mut recorded = self.0.lock().unwrap();
        match &result {
            Err(RequirementError::Probe { .. }) => recorded.remove(key),
            _ => recorded.insert(key.to_owned(), (Instant::now(), result.clone())),
        };
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_engine::{DockerRequest, DockerResponse, TransportError};
    use std::{os::unix::fs::PermissionsExt, path::PathBuf, process::Command};

    /// Runs the actual probe program with every requirement path under a temp root that
    /// stands for the image, and answers through the Engine API.
    struct ProbeDaemon {
        image_root: PathBuf,
        exit: Mutex<Option<i32>>,
        removed: std::sync::Arc<std::sync::atomic::AtomicU32>,
    }

    impl DockerTransport for ProbeDaemon {
        async fn send(&self, request: DockerRequest) -> Result<DockerResponse, TransportError> {
            let reply = match request.method {
                DockerMethod::Post if request.path.contains("/create?") => {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    if body["Image"] == "absent" {
                        return Ok(DockerResponse {
                            status: 404,
                            body: Vec::new(),
                        });
                    }
                    assert_eq!(body["HostConfig"]["Mounts"], json!([]));
                    assert_eq!(body["HostConfig"]["NetworkMode"], "none");
                    assert_eq!(body["HostConfig"]["ReadonlyRootfs"], true);
                    assert_eq!(body["Env"], json!([]));
                    let cmd: Vec<String> = serde_json::from_value(body["Cmd"].clone()).unwrap();
                    assert_eq!(body["Entrypoint"], json!(["/bin/sh", "-c"]));
                    let root = self.image_root.to_str().unwrap();
                    let args = cmd[2..].iter().map(|spec| {
                        let (kind, path) = spec.split_once(':').unwrap();
                        format!("{kind}:{root}{path}")
                    });
                    let status = Command::new("/bin/sh")
                        .arg("-c")
                        .arg(&cmd[0])
                        .arg(&cmd[1])
                        .args(args)
                        .status()
                        .unwrap();
                    *self.exit.lock().unwrap() = status.code();
                    (201, Vec::new())
                }
                DockerMethod::Post if request.path.ends_with("/start") => (204, Vec::new()),
                DockerMethod::Post if request.path.ends_with("/wait?condition=not-running") => {
                    let exit = self.exit.lock().unwrap().expect("probe ran");
                    (200, json!({"StatusCode": exit}).to_string().into_bytes())
                }
                DockerMethod::Delete => {
                    (self.removed).fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    (204, Vec::new())
                }
                _ => panic!("unexpected request {request:?}"),
            };
            Ok(DockerResponse {
                status: reply.0,
                body: reply.1,
            })
        }
    }

    fn requirements() -> Vec<Requirement> {
        serde_json::from_value(json!([
            {"requirement": "toolchain", "path": "/opt/aq-rust"},
            {"requirement": "container_runtime", "path": "/usr/bin/podman"},
        ]))
        .unwrap()
    }

    fn api(
        root: &std::path::Path,
    ) -> (
        Api<ProbeDaemon>,
        std::sync::Arc<std::sync::atomic::AtomicU32>,
    ) {
        let removed = std::sync::Arc::default();
        let daemon = ProbeDaemon {
            image_root: root.to_owned(),
            exit: Mutex::new(None),
            removed: std::sync::Arc::clone(&removed),
        };
        (Api::new(daemon, "/v1.44", Duration::from_secs(5)), removed)
    }

    #[tokio::test]
    async fn the_probe_names_the_first_missing_requirement_and_passes_a_complete_copy() {
        let image = tempfile::tempdir().unwrap();
        let (api, removed) = api(image.path());
        let (env, reqs) = ("aq-ms1-docker-local-claude", requirements());
        let missing = |requirement, path: &str| RequirementError::Missing {
            environment: env.into(),
            requirement,
            path: path.into(),
        };
        // An empty copy: the toolchain is reported first.
        assert_eq!(
            probe(&api, "copy", env, &reqs).await,
            Err(missing(RequirementKind::Toolchain, "/opt/aq-rust"))
        );
        std::fs::create_dir_all(image.path().join("opt/aq-rust/bin")).unwrap();
        assert_eq!(
            probe(&api, "copy", env, &reqs).await,
            Err(missing(
                RequirementKind::ContainerRuntime,
                "/usr/bin/podman"
            ))
        );
        // A runtime must be an executable file, not a directory or a plain file.
        let podman = image.path().join("usr/bin/podman");
        std::fs::create_dir_all(podman.parent().unwrap()).unwrap();
        std::fs::write(&podman, "#!/bin/sh\n").unwrap();
        assert!(probe(&api, "copy", env, &reqs).await.is_err());
        std::fs::set_permissions(&podman, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(probe(&api, "copy", env, &reqs).await, Ok(()));
        // Every probe container is removed.
        assert_eq!(removed.load(std::sync::atomic::Ordering::SeqCst), 4);
        assert_eq!(
            probe(&api, "absent", env, &reqs).await,
            Err(RequirementError::ImageMissing {
                environment: env.into()
            })
        );
    }

    #[test]
    fn failure_codes_are_bounded_and_name_the_requirement_and_path() {
        let missing = |requirement, path: &str| RequirementError::Missing {
            environment: "e".into(),
            requirement,
            path: path.into(),
        };
        assert_eq!(
            missing(RequirementKind::Toolchain, "/opt/aq-rust").code(),
            "environment_toolchain_missing_opt_aq_rust"
        );
        assert_eq!(
            missing(RequirementKind::ContainerRuntime, "/usr/bin/podman").code(),
            "environment_container_runtime_missing_usr_bin_podman"
        );
        let long = missing(
            RequirementKind::Toolchain,
            &format!("/{}", "Ab-".repeat(80)),
        );
        for code in [
            long.code(),
            RequirementError::Probe {
                environment: "e".into(),
            }
            .code(),
        ] {
            assert!(
                code.len() <= MAX_CODE_BYTES && !code.ends_with('_'),
                "{code}"
            );
            assert!(
                code.bytes()
                    .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'_'),
                "{code}"
            );
        }
        let error = missing(RequirementKind::Toolchain, "/opt/aq-rust").to_string();
        assert!(error.contains("toolchain /opt/aq-rust"), "{error}");
    }

    #[test]
    fn requirement_lists_are_bounded_and_paths_plain() {
        assert!(validate(&requirements()).is_ok());
        assert!(validate(&[]).is_err());
        let path = |path: &str| Requirement {
            requirement: RequirementKind::Toolchain,
            path: path.into(),
        };
        assert!(validate(&vec![path("/opt/a"); MAX_REQUIREMENTS + 1]).is_err());
        for bad in ["opt/a", "/opt/../a", "/opt//a", "/opt/a\n", "/"] {
            assert!(path(bad).validate().is_err(), "{bad:?}");
        }
        assert!(
            path(&format!("/{}", "a".repeat(MAX_PATH_BYTES)))
                .validate()
                .is_err()
        );
    }

    #[tokio::test(start_paused = true)]
    async fn a_recorded_result_is_reused_until_it_ages_and_a_forced_check_probes_again() {
        let checks = RequirementChecks::default();
        let probes = std::sync::atomic::AtomicU32::new(0);
        let missing = || RequirementError::Missing {
            environment: "e".into(),
            requirement: RequirementKind::Toolchain,
            path: "/opt/aq-rust".into(),
        };
        let fixed = std::sync::atomic::AtomicBool::new(false);
        let check = |max_age| {
            checks.check("copy", max_age, || async {
                probes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                match fixed.load(std::sync::atomic::Ordering::SeqCst) {
                    true => Ok(()),
                    false => Err(missing()),
                }
            })
        };
        let minute = Duration::from_secs(60);
        assert_eq!(check(minute).await, Err(missing()));
        // The host is fixed; within the interval the recorded refusal stands.
        fixed.store(true, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(check(minute).await, Err(missing()));
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 1);
        // Once it has aged the next check probes again and the copy is complete.
        tokio::time::advance(minute).await;
        assert_eq!(check(minute).await, Ok(()));
        // A forced check always probes.
        fixed.store(false, std::sync::atomic::Ordering::SeqCst);
        assert_eq!(check(Duration::ZERO).await, Err(missing()));
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 3);
        // A probe that could not run is not recorded: the next check probes again.
        let unverified = || RequirementError::Probe {
            environment: "e".into(),
        };
        assert_eq!(
            checks
                .check("copy", Duration::ZERO, || async { Err(unverified()) })
                .await,
            Err(unverified())
        );
        assert_eq!(check(minute).await, Err(missing()));
        assert_eq!(probes.load(std::sync::atomic::Ordering::SeqCst), 4);
    }
}
