use super::*;

#[path = "../../../tests/support/preparation_negotiation.rs"]
mod fixture;
use fixture::negotiation;

#[test]
fn exact_old_wire_stays_frozen_and_new_wire_selects_refresh_explicitly() {
    for refresh in [false, true] {
        let original = negotiation(refresh);
        let bytes = serde_json::to_vec(&original).unwrap();
        let parsed: ConfiguredPreparation = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(matches!(parsed, ConfiguredPreparation::Refresh(_)), refresh);
        assert_eq!(serde_json::to_value(&parsed).unwrap(), original);
        let nominal_bytes = if refresh {
            serde_json::to_vec(
                &serde_json::from_value::<aq_admission::preparation_refresh_v1::Negotiation>(
                    original.clone(),
                )
                .unwrap(),
            )
            .unwrap()
        } else {
            serde_json::to_vec(
                &serde_json::from_value::<aq_admission::preparation_v2::Negotiation>(
                    original.clone(),
                )
                .unwrap(),
            )
            .unwrap()
        };
        assert_eq!(serde_json::to_vec(&parsed).unwrap(), nominal_bytes);
        let (_dir, mut config) = super::tests::config();
        config.negotiation = parsed;
        config.validate().unwrap();
        assert_eq!(
            config.negotiation.profile() == profile::TerminalProfile::Refresh,
            refresh
        );
    }
}

/// A sandbox daemon on a Unix socket whose template image holds `present`: an environment
/// requirements probe exits 100 + the first requirement it does not find, else 0.
fn requirements_daemon(
    socket: std::path::PathBuf,
    present: std::sync::Arc<std::sync::Mutex<std::collections::BTreeSet<String>>>,
    probes: std::sync::Arc<std::sync::atomic::AtomicU32>,
) {
    use axum::{Json, Router, extract::Path, routing::post};
    use serde_json::{Value, json};
    let exits = std::sync::Arc::new(std::sync::Mutex::new(std::collections::HashMap::new()));
    let created = std::sync::Arc::clone(&exits);
    let app = Router::new()
        .route(
            "/v1.44/info",
            axum::routing::get(|| async {
                Json(json!({
                    "SecurityOptions": ["name=seccomp,profile=default", "name=rootless"],
                    "CgroupDriver": "systemd", "CgroupVersion": "2", "DockerRootDir": "/proc",
                    "DriverStatus": [["Backing Filesystem", "extfs"]],
                }))
            }),
        )
        .route(
            "/v1.44/containers/create",
            post(
                move |axum::extract::Query(query): axum::extract::Query<
                    std::collections::BTreeMap<String, String>,
                >,
                      Json(body): Json<Value>| async move {
                    probes.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    assert_eq!(body["HostConfig"]["NetworkMode"], "none");
                    // Attempts select no mount alias, so the admission probe mounts none.
                    assert_eq!(body["HostConfig"]["Mounts"], json!([]));
                    assert_eq!(body["Cmd"][1], "aq-environment-requirements");
                    let present = present.lock().unwrap().clone();
                    let specs = body["Cmd"].as_array().unwrap()[2..].to_vec();
                    let exit = specs
                        .iter()
                        .position(|spec| {
                            let (_, path) = spec.as_str().unwrap().split_once(':').unwrap();
                            !present.contains(path)
                        })
                        .map_or(0, |index| 101 + index as i64);
                    created.lock().unwrap().insert(query["name"].clone(), exit);
                    (
                        axum::http::StatusCode::CREATED,
                        Json(json!({"Id": "probe"})),
                    )
                },
            ),
        )
        .route(
            "/v1.44/containers/{name}/start",
            post(|| async { axum::http::StatusCode::NO_CONTENT }),
        )
        .route(
            "/v1.44/containers/{name}/wait",
            post(move |Path(name): Path<String>| async move {
                Json(json!({"StatusCode": exits.lock().unwrap()[&name]}))
            }),
        )
        .route(
            "/v1.44/containers/{name}",
            axum::routing::delete(|| async { axum::http::StatusCode::NO_CONTENT }),
        );
    let listener = tokio::net::UnixListener::bind(socket).unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
}

#[tokio::test]
async fn a_node_whose_environment_copy_lacks_a_requirement_defers_admission_until_it_is_fixed() {
    use std::sync::{Arc, Mutex, atomic::Ordering};
    use std::time::Duration;
    let (dir, mut config) = super::tests::config();
    let root = dir.path();
    let socket = root.join("sandbox.sock");
    let (present, probes) = (Arc::new(Mutex::new(Default::default())), Arc::default());
    requirements_daemon(socket.clone(), Arc::clone(&present), Arc::clone(&probes));
    let template = format!("sha256:{}", "5".repeat(64));
    let pin = serde_json::json!({"artifact": config.adapter, "path": root.join("pin")});
    let executor = |requirements: serde_json::Value| {
        serde_json::from_value(serde_json::json!({
            "kind": "claude-docker-local-result-local-v1",
            "composite_definition": root.join("definition"),
            "settings": {
                "environment": config.renderer,
                "host": {
                    "root": root, "helper": pin, "tmux": pin, "renderer": config.renderer,
                    "columns": 120, "rows": 40,
                    "docker_local": {
                        "socket": socket,
                        "templates": [{"image": format!("registry.example/aq@{template}"), "digest": template}],
                        "environment_requirements": requirements,
                    },
                    "template": template,
                    "claude_executable": "/opt/aq/bin/claude",
                    "max_workspace_bytes": 268435456
                }
            }
        }))
        .unwrap()
    };
    // A node that declares nothing for its environment probes nothing and admits.
    config.executor = Some(executor(serde_json::json!({"other-environment": [
        {"requirement": "toolchain", "path": "/opt/aq-rust"}
    ]})));
    assert_eq!(
        config.check_environment_requirements(Duration::ZERO).await,
        Ok(())
    );
    assert_eq!(probes.load(Ordering::SeqCst), 0);

    config.executor = Some(executor(serde_json::json!({config.renderer.id.as_str(): [
        {"requirement": "toolchain", "path": "/opt/aq-rust"},
        {"requirement": "container_runtime", "path": "/usr/bin/podman"},
    ]})));
    // Worker start: the copy lacks the toolchain, so the node defers admission (takes no
    // offer) with a code naming the requirement and its path.
    let refused = config.check_environment_requirements(Duration::ZERO).await;
    assert_eq!(
        refused.unwrap_err().code,
        "environment_toolchain_missing_opt_aq_rust"
    );
    present.lock().unwrap().insert("/opt/aq-rust".to_owned());
    // Until the next recheck the recorded refusal stands (one probe per recheck interval).
    let hour = Duration::from_secs(3600);
    let cached = config.check_environment_requirements(hour).await;
    assert_eq!(
        cached.unwrap_err().code,
        "environment_toolchain_missing_opt_aq_rust"
    );
    assert_eq!(probes.load(Ordering::SeqCst), 1);
    // The refresh rechecks without a restart: now the container runtime is the gap.
    let refused = config.check_environment_requirements(Duration::ZERO).await;
    assert_eq!(
        refused.unwrap_err().code,
        "environment_container_runtime_missing_usr_bin_podman"
    );
    // A complete copy admits.
    present.lock().unwrap().insert("/usr/bin/podman".to_owned());
    assert_eq!(
        config.check_environment_requirements(Duration::ZERO).await,
        Ok(())
    );
    assert_eq!(config.check_environment_requirements(hour).await, Ok(()));
    assert_eq!(probes.load(Ordering::SeqCst), 3);
}

/// `worker.capabilities.refresh` (the receiver's `capabilities_refresh_v1` order in the slot's
/// `current`): the next admission check reprobes at once instead of waiting for the recheck
/// interval, and a requirement still missing keeps its typed deferral.
#[tokio::test]
async fn a_capabilities_refresh_order_reprobes_environment_requirements_at_once() {
    use super::config::{CAPABILITIES_REFRESH, CAPABILITIES_REFRESHED};
    use std::sync::{Arc, Mutex, atomic::Ordering};
    use std::time::Duration;
    let (dir, mut config) = super::tests::config();
    let root = dir.path();
    std::fs::create_dir_all(&config.state_dir).unwrap();
    let socket = root.join("sandbox.sock");
    let (present, probes) = (Arc::new(Mutex::new(Default::default())), Arc::default());
    requirements_daemon(socket.clone(), Arc::clone(&present), Arc::clone(&probes));
    let template = format!("sha256:{}", "6".repeat(64));
    let pin = serde_json::json!({"artifact": config.adapter, "path": root.join("pin")});
    config.executor = Some(
        serde_json::from_value(serde_json::json!({
            "kind": "claude-docker-local-result-local-v1",
            "composite_definition": root.join("definition"),
            "settings": {
                "environment": config.renderer,
                "host": {
                    "root": root, "helper": pin, "tmux": pin, "renderer": config.renderer,
                    "columns": 120, "rows": 40,
                    "docker_local": {
                        "socket": socket,
                        "templates": [{"image": format!("registry.example/aq@{template}"), "digest": template}],
                        "environment_requirements": {config.renderer.id.as_str(): [
                            {"requirement": "toolchain", "path": "/opt/aq-rust"},
                            {"requirement": "container_runtime", "path": "/usr/bin/podman"},
                        ]},
                    },
                    "template": template,
                    "claude_executable": "/opt/aq/bin/claude",
                    "max_workspace_bytes": 268435456
                }
            }
        }))
        .unwrap(),
    );
    // Without an order the recheck interval applies (half the inventory TTL); with one, none.
    assert!(config.requirements_max_age(false) > Duration::ZERO);
    assert_eq!(config.requirements_max_age(true), Duration::ZERO);
    let code =
        |checked: Result<(), aq_machine_load::AdmissionDeferral>| checked.err().map(|d| d.code);
    let toolchain = Some("environment_toolchain_missing_opt_aq_rust".to_owned());
    // No order: an ordinary admission check probes once, then reuses that result.
    assert_eq!(config.capabilities_refresh_order(), None);
    assert_eq!(
        code(
            config
                .check_environment_requirements(config.requirements_max_age(false))
                .await
        ),
        toolchain
    );
    present.lock().unwrap().insert("/opt/aq-rust".to_owned());
    assert_eq!(
        code(
            config
                .check_environment_requirements(config.requirements_max_age(false))
                .await
        ),
        toolchain
    );
    assert_eq!(probes.load(Ordering::SeqCst), 1);

    // The host gets its toolchain; a refresh reprobes now. Podman is still missing, so the
    // typed deferral for that requirement stands and is what the slot acknowledges.
    let order = uuid::Uuid::new_v4().to_string();
    std::fs::write(config.state_dir.join(CAPABILITIES_REFRESH), &order).unwrap();
    assert_eq!(
        config.capabilities_refresh_order().as_deref(),
        Some(order.as_str())
    );
    let refreshed = config
        .check_environment_requirements(config.requirements_max_age(true))
        .await;
    let podman = "environment_container_runtime_missing_usr_bin_podman";
    assert_eq!(refreshed.as_ref().unwrap_err().code, podman);
    assert_eq!(probes.load(Ordering::SeqCst), 2);
    config.acknowledge_capabilities_refresh(&order, refreshed.as_ref().err());
    let acknowledged = std::fs::read_to_string(config.state_dir.join(CAPABILITIES_REFRESHED));
    assert_eq!(acknowledged.unwrap(), format!("{order}\n{podman}"));
    // An acknowledged order is not acted on again.
    assert_eq!(config.capabilities_refresh_order(), None);

    // Podman installed and a second refresh: the deferral clears without waiting for the TTL.
    present.lock().unwrap().insert("/usr/bin/podman".to_owned());
    assert_eq!(
        code(
            config
                .check_environment_requirements(config.requirements_max_age(false))
                .await
        ),
        Some(podman.to_owned())
    );
    let order = uuid::Uuid::new_v4().to_string();
    std::fs::write(config.state_dir.join(CAPABILITIES_REFRESH), &order).unwrap();
    assert!(config.capabilities_refresh_order().is_some());
    let refreshed = config
        .check_environment_requirements(config.requirements_max_age(true))
        .await;
    assert_eq!(refreshed, Ok(()));
    config.acknowledge_capabilities_refresh(&order, None);
    let acknowledged = std::fs::read_to_string(config.state_dir.join(CAPABILITIES_REFRESHED));
    assert_eq!(acknowledged.unwrap(), format!("{order}\n"));
    assert_eq!(probes.load(Ordering::SeqCst), 3);
    // A malformed order is ignored.
    std::fs::write(config.state_dir.join(CAPABILITIES_REFRESH), "not an id").unwrap();
    assert_eq!(config.capabilities_refresh_order(), None);
}
