use super::*;
use aq_node_service::harness_bundles::NodeBundles;
use aq_sandbox_archive::docker_engine::{
    Api, UnixSocketTransport, encode,
    sandbox_labels::{LABEL_ATTEMPT, LABEL_MANAGED_BY, MANAGED_BY},
    validate_socket,
};
use aq_worker::{
    backend::docker_local::{API_VERSION, DockerLocalConfig},
    native::journal::Limits,
};
use std::{collections::HashSet, time::Duration};

pub(super) async fn prune(config: &ServiceConfig, nodes: &[NodeView]) {
    let Some(bundles) = NodeBundles::open(&config.state_root).0 else {
        return;
    };
    if let Err(error) = bundles
        .prune_stale_legacy_holds(protected_attempts(config, nodes))
        .await
    {
        tracing::warn!("startup legacy harness hold cleanup: {error:#}");
    }
}

async fn protected_attempts(config: &ServiceConfig, nodes: &[NodeView]) -> Result<HashSet<Uuid>> {
    // Template advertisement validation needs the bundles this startup is recovering.
    let bytes = aq_handoff_note::read_private(&config.native_template, 65536)
        .context("read native template for sandbox inventory")?;
    let native: NativeConfig = serde_json::from_slice(&bytes).context("invalid native template")?;
    let Some(ExecutorConfig::ClaudeDockerLocalResultLocal { settings, .. }) = native.executor
    else {
        bail!("no sandbox daemon configured for legacy harness hold cleanup");
    };
    let mut limits = native.capacity;
    limits.slots = 1; // The service records each slot in its own journal.
    let mut protected = HashSet::new();
    for (_, view, _) in nodes {
        let node = EnrollmentFile::load(&view.slot_enrollment(1))?.node_id;
        protected.extend(current_attempts(view, node, &limits)?);
    }
    protected.extend(live_sandbox_attempts(&settings.host.docker_local).await?);
    Ok(protected)
}

fn current_attempts(view: &Layout, node: Uuid, limits: &Limits) -> Result<HashSet<Uuid>> {
    let mut attempts = HashSet::new();
    // Include slots above the current allocation. Check each path so an unreadable
    // slot directory cannot be mistaken for an empty one.
    for slot in 1..=aq_protocol::MAX_NODE_SLOTS {
        let journal = view.current(slot).join("journal");
        match std::fs::symlink_metadata(&journal) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            result => result.with_context(|| format!("check {}", journal.display()))?,
        };
        let state = Journal::inspect(&journal, node, limits.clone())
            .with_context(|| format!("read current slot journal {}", journal.display()))?;
        attempts.extend(state.attempts.into_keys());
    }
    Ok(attempts)
}

async fn live_sandbox_attempts(docker: &DockerLocalConfig) -> Result<HashSet<Uuid>> {
    validate_socket(&docker.socket).map_err(anyhow::Error::msg)?;
    let api = Api::new(
        UnixSocketTransport::new(docker.socket.clone()),
        API_VERSION,
        Duration::from_millis(docker.api_timeout_ms),
    );
    // Include every AQ sandbox on the daemon, including manual sessions and older boots.
    let filter = encode(
        &serde_json::json!({
            "label": [format!("{LABEL_MANAGED_BY}={MANAGED_BY}")]
        })
        .to_string(),
    );
    let containers = api
        .get_json(&format!("/containers/json?all=true&filters={filter}"))
        .await
        .map_err(|e| anyhow::anyhow!("list sandbox daemon containers: {e:?}"))?;
    let mut attempts = HashSet::new();
    for container in containers.as_array().context("expected a sandbox list")? {
        let state = container["State"]
            .as_str()
            .context("missing sandbox state")?;
        if !matches!(state, "exited" | "dead") {
            let attempt = container["Labels"][LABEL_ATTEMPT]
                .as_str()
                .context("missing sandbox attempt label")?;
            attempts.insert(Uuid::parse_str(attempt).context("invalid sandbox attempt label")?);
        }
    }
    Ok(attempts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use aq_admission::{startup::NativeOffer, transport::WorkerIdentity};
    use aq_node_service::native_transport::boot_ns;
    use aq_worker::native::journal::RuntimeIdentity;
    use serde_json::{Value, json};

    #[test]
    fn current_journals_protect_attempts_even_above_the_slot_allocation() {
        let dir = tempfile::tempdir().unwrap();
        let view = Layout {
            node: Some(2),
            config_dir: dir.path().join("config"),
            state_root: dir.path().join("state"),
            runtime_root: dir.path().join("run"),
        };
        let fixture: Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../vendor/aq-admission-0.1.7/artifacts/control.fixture.json"
        )))
        .unwrap();
        let identity: WorkerIdentity =
            serde_json::from_value(fixture["requests"]["accept"]["identity"].clone()).unwrap();
        let offer: NativeOffer = serde_json::from_value(fixture["native_offer"].clone()).unwrap();
        let adapter = offer.offered.offer.manifest.harness.adapter.clone();
        let runtime = RuntimeIdentity {
            runtime: adapter.clone(),
            qualification: adapter,
        };
        let limits = Limits {
            slots: 1,
            memory_bytes: u64::MAX,
            cpu_millis: u64::MAX,
            disk_bytes: 4096,
        };
        let node = identity.node_id;
        let slot = 7;
        let current = view.current(slot);
        std::fs::create_dir_all(&current).unwrap();
        let mut journal =
            Journal::create_identity(&current.join("journal"), identity, limits.clone()).unwrap();
        let attempt = journal
            .reserve(offer, runtime, boot_ns().unwrap() + 400_000_000, 1024)
            .unwrap();
        drop(journal);

        assert_eq!(
            current_attempts(&view, node, &limits).unwrap(),
            HashSet::from([attempt])
        );
        view.archive_current(slot, false).unwrap();
        assert!(current_attempts(&view, node, &limits).unwrap().is_empty());
    }

    #[tokio::test]
    async fn sandbox_inventory_protects_live_and_created_sandboxes() {
        use axum::{Json, Router, extract::Query, routing::get};

        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("sandbox.sock");
        let listener = tokio::net::UnixListener::bind(&socket).unwrap();
        let [running, paused, created, exited] = [1, 2, 3, 4].map(Uuid::from_u128);
        let app = Router::new().route(
            "/v1.44/containers/json",
            get(
                move |Query(query): Query<BTreeMap<String, String>>| async move {
                    assert_eq!(query["all"], "true");
                    assert_eq!(
                        serde_json::from_str::<Value>(&query["filters"]).unwrap(),
                        json!({"label": ["aq.managed-by=aq-worker"]})
                    );
                    Json(
                        [
                            (running, "running"),
                            (paused, "paused"),
                            (created, "created"),
                            (exited, "exited"),
                        ]
                        .map(|(attempt, state)| {
                            json!({
                                "State": state, "Labels": {"aq.attempt": attempt}
                            })
                        }),
                    )
                },
            ),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        assert_eq!(
            live_sandbox_attempts(&DockerLocalConfig::new(socket))
                .await
                .unwrap(),
            HashSet::from([running, paused, created])
        );
        server.abort();
    }
}
