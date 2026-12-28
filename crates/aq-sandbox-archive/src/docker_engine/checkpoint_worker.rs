//! Projection and readiness probe for the worker CLI used by sandbox harnesses.
use super::{Api, DockerMethod, DockerTransport, bind};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::path::PathBuf;
use uuid::Uuid;

const BIN: &str = "/opt/aq/bin/aq-worker";
const CHECK: &str = r#"
check_worker() {
    local worker digest
    worker=$(PATH=/opt/aq/bin:/usr/bin:/bin command -v aq-worker)
    [ "$worker" = /opt/aq/bin/aq-worker ] && [ -f "$worker" ] || return 81
    digest=$(/usr/bin/sha256sum -- "$worker") || return 83
    [ "${digest%% *}" = "$expected" ] || return 83
    "$worker" harness-checkpoint --help >/dev/null 2>&1 || return 82
}
check_worker || {
    rc=$?
    case "$rc" in
        81) reason=sandbox_checkpoint_worker_missing ;;
        82) reason=sandbox_checkpoint_worker_command_unavailable ;;
        83) reason=sandbox_checkpoint_worker_revision_mismatch ;;
    esac
    echo "aq-worker sandbox checkpoint self-check failed: $reason" >&2
    exit "$rc"
}
"#;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct CheckpointWorker {
    pub source: PathBuf,
    pub digest: String,
}

#[derive(Debug, thiserror::Error)]
pub enum CheckpointWorkerError {
    #[error("sandbox_checkpoint_worker_missing")]
    Missing,
    #[error("sandbox_checkpoint_worker_command_unavailable")]
    CommandUnavailable,
    #[error("sandbox_checkpoint_worker_revision_mismatch")]
    RevisionMismatch,
    #[error("sandbox_checkpoint_worker_template_missing")]
    ImageMissing,
    #[error("sandbox_checkpoint_worker_probe_failed")]
    Probe,
}

impl CheckpointWorker {
    pub fn mount(&self) -> Value {
        bind(&self.source, BIN, true)
    }

    /// Runs before the harness reads its private launch inputs. Check again in
    /// the attempt's own container in case the installation changed since admission.
    pub fn guard(&self, runner: &str) -> Result<String, CheckpointWorkerError> {
        if !self.source.is_absolute() || !self.source.symlink_metadata().is_ok_and(|m| m.is_file())
        {
            return Err(CheckpointWorkerError::Missing);
        }
        if self.digest.len() != 64 || !self.digest.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(CheckpointWorkerError::Probe);
        }
        Ok(format!("expected={}\n{CHECK}\n{runner}", self.digest))
    }

    /// A credential-free container using the offered image and the same bind and
    /// check as the attempt. Only the worker CLI is exposed to the template.
    pub async fn probe<T: DockerTransport>(
        &self,
        api: &Api<T>,
        image: &str,
    ) -> Result<(), CheckpointWorkerError> {
        use CheckpointWorkerError as E;
        use DockerMethod::{Delete, Post};

        let command = self.guard("")?;
        let name = format!("aq-checkpoint-probe-{}", Uuid::new_v4());
        let body = json!({
            "Image": image,
            "Entrypoint": ["/bin/bash", "-c"],
            "Cmd": [command],
            "HostConfig": {
                "Mounts": [self.mount()],
                "ReadonlyRootfs": true,
                "NetworkMode": "none",
                "CapDrop": ["ALL"],
                "SecurityOpt": ["no-new-privileges"],
                "Memory": 128 * 1024 * 1024,
                "PidsLimit": 32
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
            Ok(reply) if reply.status == 201 => Self::probe_exit(api, &path).await,
            Ok(reply) if reply.status == 404 => return Err(E::ImageMissing),
            Ok(_) => return Err(E::Probe),
            Err(_) => Err(E::Probe),
        };
        // The unique name belongs to this probe, including when create timed out.
        let removed = api
            .send(Delete, &format!("{path}?force=true&v=true"), None)
            .await;
        if !matches!(removed, Ok(reply) if matches!(reply.status, 204 | 404)) {
            tracing::error!(%name, "sandbox checkpoint worker probe cleanup failed");
            result?;
            return Err(E::Probe);
        }
        result
    }

    async fn probe_exit<T: DockerTransport>(
        api: &Api<T>,
        path: &str,
    ) -> Result<(), CheckpointWorkerError> {
        use CheckpointWorkerError as E;
        use DockerMethod::Post;

        let started = api
            .send(Post, &format!("{path}/start"), None)
            .await
            .map_err(|_| E::Probe)?;
        if started.status != 204 {
            return Err(E::Probe);
        }
        let waited = api
            .send(Post, &format!("{path}/wait?condition=not-running"), None)
            .await
            .map_err(|_| E::Probe)?;
        if waited.status != 200 {
            return Err(E::Probe);
        }
        match serde_json::from_slice::<Value>(&waited.body).map_err(|_| E::Probe)?["StatusCode"]
            .as_i64()
        {
            Some(0) => Ok(()),
            Some(81) => Err(E::Missing),
            Some(82) => Err(E::CommandUnavailable),
            Some(83) => Err(E::RevisionMismatch),
            _ => Err(E::Probe),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::docker_engine::{DockerRequest, DockerResponse, TransportError};
    use std::{
        os::unix::fs::PermissionsExt, path::Path, process::Command, sync::Mutex, time::Duration,
    };

    /// Run the actual probe shell program with its container bin directory
    /// represented by a temp directory. Return the result through the Engine API.
    struct ProbeDaemon {
        visible_bin: PathBuf,
        mount: Value,
        exit: Mutex<Option<i32>>,
    }

    impl DockerTransport for ProbeDaemon {
        async fn send(&self, request: DockerRequest) -> Result<DockerResponse, TransportError> {
            let reply = match request.method {
                DockerMethod::Post if request.path.contains("/create?") => {
                    let body: Value = serde_json::from_slice(&request.body).unwrap();
                    assert_eq!(body["HostConfig"]["Mounts"], json!([self.mount]));
                    assert_eq!(body["HostConfig"]["NetworkMode"], "none");
                    assert!(body.get("Env").is_none());
                    let command = body["Cmd"][0]
                        .as_str()
                        .unwrap()
                        .replace("/opt/aq/bin", self.visible_bin.to_str().unwrap());
                    let status = Command::new("/bin/bash")
                        .arg("-c")
                        .arg(command)
                        .output()
                        .unwrap();
                    *self.exit.lock().unwrap() = status.status.code();
                    (201, Vec::new())
                }
                DockerMethod::Post if request.path.ends_with("/start") => (204, Vec::new()),
                DockerMethod::Post if request.path.ends_with("/wait?condition=not-running") => {
                    let exit = self.exit.lock().unwrap().expect("probe ran");
                    (200, json!({"StatusCode": exit}).to_string().into_bytes())
                }
                DockerMethod::Delete => {
                    self.exit.lock().unwrap().take().expect("probe removed");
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

    #[tokio::test]
    async fn checkpoint_worker_probe_classifies_sandbox_failures() {
        let root = tempfile::tempdir().unwrap();
        let installed = root.path().join("installed");
        let visible_bin = root.path().join("bin");
        std::fs::create_dir(&visible_bin).unwrap();
        let candidate = visible_bin.join("aq-worker");
        let write = |path: &Path, script| {
            std::fs::write(path, script).unwrap();
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let matching = "#!/bin/sh\ntest \"$*\" = 'harness-checkpoint --help'\n";
        let unsupported = "#!/bin/sh\nexit 2\n";
        write(&installed, matching);
        let mut worker = CheckpointWorker {
            digest: crate::hash_file(&installed, 1024).unwrap().0,
            source: installed,
        };
        let api = Api::new(
            ProbeDaemon {
                visible_bin: visible_bin.clone(),
                mount: worker.mount(),
                exit: Mutex::new(None),
            },
            "/v1.44",
            Duration::from_secs(5),
        );
        let image = "qualified-template";
        assert!(matches!(
            worker.probe(&api, image).await,
            Err(CheckpointWorkerError::Missing)
        ));

        write(&candidate, unsupported);
        assert!(matches!(
            worker.probe(&api, image).await,
            Err(CheckpointWorkerError::RevisionMismatch)
        ));

        write(&worker.source, unsupported);
        worker.digest = crate::hash_file(&worker.source, 1024).unwrap().0;
        assert!(matches!(
            worker.probe(&api, image).await,
            Err(CheckpointWorkerError::CommandUnavailable)
        ));

        write(&worker.source, matching);
        write(&candidate, matching);
        worker.digest = crate::hash_file(&worker.source, 1024).unwrap().0;
        worker.probe(&api, image).await.unwrap();
    }
}
