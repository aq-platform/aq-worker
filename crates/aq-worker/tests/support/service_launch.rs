//! Frozen PostgreSQL plan regression tests through public launch APIs.
use anyhow::Result;
use aq_admission::{
    startup::NativeOffer,
    transport::{Accept, WorkerIdentity},
};
use aq_session_protocol::{ArtifactRef, Capability, Digest, Text, Validate};
use aq_worker::native::journal::{
    Attempt, Journal, Limits, RuntimeIdentity, State, canonical_digest,
};
use aq_worker::native::launch::{
    InstalledFilePin, SyntheticHostConfig, SyntheticHostProfile, SyntheticMode,
};
use aq_worker::native::preparation::{DurablePhaseExecution, PhaseExecutionCommit};
use std::{collections::BTreeMap, fs, os::unix::fs::PermissionsExt, path::Path};
use uuid::Uuid;
#[derive(serde::Deserialize)]
struct Snapshot {
    state: State,
}
fn canonical_bytes(value: &impl serde::Serialize) -> Result<Vec<u8>> {
    let mut value = serde_json::to_value(value)?;
    value.sort_all_objects();
    Ok(serde_json::to_vec(&value)?)
}
fn same(a: &impl serde::Serialize, b: &impl serde::Serialize) -> Result<bool> {
    Ok(canonical_bytes(a)? == canonical_bytes(b)?)
}
fn boot_ns() -> Result<u64> {
    let mut t = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    anyhow::ensure!(
        unsafe { libc::clock_gettime(libc::CLOCK_BOOTTIME, &mut t) } == 0,
        "clock"
    );
    Ok(t.tv_sec as u64 * 1_000_000_000 + t.tv_nsec as u64)
}
#[path = "physical_fixture.rs"]
mod physical_fixture;
physical_fixture::physical_fixture! {aq_admission::preparation_v2,aq_phase_terminal_protocol,preparation_v2,phase_acceptance,phase_preparation,propose_preparation,begin_phase_accept,accept_preparation,record_phase_preparation}
const HOST_OBSERVATION_WINDOW_MS: u64 = 15_000;
fn fixture() -> serde_json::Value {
    serde_json::from_slice(include_bytes!(
        "../../../../vendor/aq-admission-0.1.7/artifacts/control.fixture.json"
    ))
    .unwrap()
}
fn offer() -> NativeOffer {
    serde_json::from_value(fixture()["native_offer"].clone()).unwrap()
}
fn identity() -> WorkerIdentity {
    serde_json::from_value(fixture()["requests"]["accept"]["identity"].clone()).unwrap()
}
fn capabilities() -> Vec<Capability> {
    serde_json::from_value(
        fixture()["requests"]["accept"]["acceptance"]["advertised_capabilities"].clone(),
    )
    .unwrap()
}
fn qualification() -> RuntimeIdentity {
    let reference = |id: &str, bytes: &[u8]| ArtifactRef {
        id: Text::new(id).unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(bytes),
    };
    RuntimeIdentity {
        runtime: reference("synthetic.runtime", b"synthetic runtime"),
        qualification: reference("synthetic.qualification", b"synthetic qualification"),
    }
}
fn limits() -> Limits {
    Limits {
        slots: 2,
        memory_bytes: u64::MAX,
        cpu_millis: u64::MAX,
        disk_bytes: 4096,
    }
}
fn create(root: &Path) -> Journal {
    Journal::create_identity(root, identity(), limits()).unwrap()
}
fn published_phase_fixture() -> serde_json::Value {
    serde_json::from_slice(include_bytes!(
        "../../../../vendor/aq-admission-0.1.9/artifacts/preparation-v2.fixture.json"
    ))
    .unwrap()
}
fn refresh_registry_fact(
    f: &mut aq_admission::preparation_v2::OwnerFact,
    c: &aq_admission::preparation_v2::ChoicePins,
    _: &aq_admission::preparation_v2::AcceptedReceipt,
) {
    if let aq_admission::preparation_v2::FactValue::Registry {
        registry,
        credential_profile,
        credential_revision,
    } = &mut f.body.value
    {
        *registry = c.registry.clone();
        *credential_profile = c.credential_profile.clone();
        *credential_revision = c.credential_revision;
    }
}
async fn phase_physical(
    h: &Inputs,
    git: GitClient,
) -> (
    Arc<crate::native::http::preparation_v2::AcceptedPreparation>,
    Vec<crate::native::VerifiedArtifact>,
    crate::native::preparation::HydratedWorkspace,
) {
    let accepted = h.phase.as_ref().unwrap().clone();
    let spec = h
        .pipeline()
        .artifact_phase(h.id, accepted.clone(), h.reference.clone())
        .await
        .unwrap();
    let workspace = h
        .pipeline()
        .hydrate_source_phase(h.id, accepted.clone(), spec, git)
        .await
        .unwrap();
    let all = h
        .pipeline()
        .artifacts_phase(h.id, accepted.clone())
        .await
        .unwrap();
    for lease in &accepted.delivery().receipt.lease.materials {
        h.pipeline()
            .material_phase(h.id, accepted.clone(), lease.lease_id)
            .await
            .unwrap();
    }
    (accepted, all, workspace)
}
async fn phase_join(h: &Inputs, git: GitClient) -> crate::native::preparation::PreparedPhaseInputs {
    let (accepted, all, workspace) = phase_physical(h, git).await;
    let joined = h
        .pipeline()
        .prepare_inputs_phase(h.id, accepted.clone(), all, workspace)
        .await
        .unwrap();
    let state = h.pipeline().snapshot().await.unwrap();
    let a = &state.attempts[&h.id];
    joined
        .request()
        .validate_for(
            &accepted.delivery().receipt,
            &a.phase_acceptance.as_ref().unwrap().request,
            &a.phase_acceptance.as_ref().unwrap().proposal,
        )
        .unwrap();
    assert!(a.preparation.is_none() && a.prepared.is_none() && a.initial_grant.is_none());
    assert!(a.phase_prepared.is_some());
    joined
}
async fn ready_profile(window: u64, codex: bool) -> (Inputs, GitPeer, DurablePhaseExecution) {
    let export = synthetic();
    let manifest = export.manifest.clone();
    let h = {
        // Only the synthetic one-second proposal uses the fixture clock. Drop it
        // before preparing the execution grant or starting the physical host.
        let _clock = crate::native::http::test_clock::TestClock::new();
        Inputs::new_phase_service(export, codex).await
    };
    let git = GitPeer::new(h.root.clone(), manifest);
    h.grant_window_ms.store(window, Ordering::SeqCst);
    let mut local = git.client.clone();
    let service_task = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let router = Router::new().route(
            "/v1/git/grants/{attempt}/workspaces",
            get(|| async { Json(json!({"workspaces":[], "services":[{"service":"postgres"}]})) }),
        );
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        local.node = Some(Arc::new(
            aq_node_git::test_support::config(h._dir.path()).node(aq_node_git::Remote::new(
                &origin,
                "synthetic-node",
                None,
            )),
        ));
        task
    };
    let inputs = phase_join(&h, local).await;
    service_task.abort();
    let snapshot = h.pipeline().snapshot().await.unwrap();
    let a = &snapshot.attempts[&h.id];
    let intent = a.phase_acceptance.as_ref().unwrap();
    let observed = h
        .client
        .prepare_execution(
            h.proposed.as_ref().unwrap(),
            &intent.request,
            h.phase.as_ref().unwrap(),
            inputs.request(),
            None,
        )
        .await
        .unwrap();
    let PhaseExecutionCommit::Usable(owner) = h
        .pipeline()
        .record_phase_execution(inputs, observed)
        .await
        .unwrap()
    else {
        panic!("synthetic execution owner expired before native host admission")
    };
    (h, git, owner)
}
// Public launch APIs with a real marker executable; no host or provider starts.

use crate::native::{
    adapter::{
        AdapterManifest, ExpectedAdapter, FilePin, HandoffKind,
        codex::CodexExecProfile,
        native_exec::{NativeExecInstallation, NativeExecKind, NativeExecManifest},
    },
    launch::{
        NativeCodexHostProfile,
        services::{Backend, ServiceRefusal},
    },
};
use aq_node_git::workspaces::Service;
use aq_session_host::observed::NativeExecPool;

async fn refuses_before_harness(codex: bool) {
    let (h, _git, execution) = ready_profile(HOST_OBSERVATION_WINDOW_MS, codex).await;
    let state = h.pipeline().snapshot().await.unwrap();
    let a = &state.attempts[&h.id];
    let workspace: crate::source::Workspace = serde_json::from_value(
        a.source.as_ref().unwrap().operations["create"]
            .result
            .clone()
            .unwrap(),
    )
    .unwrap();
    assert!(a.reservation.workspace_required);
    assert_eq!(
        aq_node_git::workspaces::load(&workspace.path)
            .unwrap()
            .services,
        vec![Service::Postgres]
    );

    // The executable ignores CLI arguments, and leaves a marker if ever invoked.
    // A direct positive control proves the marker works in this workspace.
    let program = h._dir.path().join("marker-harness");
    let mut cc = std::process::Command::new("/usr/bin/cc")
        .args(["-static", "-x", "c", "-o"])
        .arg(&program)
        .arg("-")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    cc.stdin.take().unwrap().write_all(
        b"#include <stdio.h>\nint main(void) { FILE *f = fopen(\"harness-ran\", \"w\"); if (!f) return 1; return fclose(f); }\n"
    ).unwrap();
    assert!(cc.wait().unwrap().success());
    let marker = workspace.path.join("harness-ran");
    assert!(
        std::process::Command::new(&program)
            .current_dir(&workspace.path)
            .status()
            .unwrap()
            .success()
    );
    assert!(marker.exists());
    fs::remove_file(&marker).unwrap();
    let file = InstalledFilePin {
        path: program,
        artifact: ArtifactRef {
            id: aq_session_protocol::Text::new("aq.synthetic-native-harness").unwrap(),
            version: aq_session_protocol::Text::new("1").unwrap(),
            digest: Digest::of(&fs::read(h._dir.path().join("marker-harness")).unwrap()),
        },
    };
    let root = h._dir.path().join("service-host");
    fs::create_dir(&root).unwrap();
    fs::set_permissions(&root, fs::Permissions::from_mode(0o700)).unwrap();
    let m = &a.reservation.offer.offered.offer.manifest;
    let renderer = a.reservation.offer.startup.renderer_qualification.clone();
    let backend = if codex {
        Backend::NativeHost
    } else {
        Backend::Synthetic
    };
    let result = if codex {
        let manifest = NativeExecManifest {
            schema_version: 1,
            profile: NativeExecKind::Codex0166ExecStdinV1,
            executable_bytes: fs::metadata(&file.path).unwrap().len(),
            installation: AdapterManifest {
                schema_version: 1,
                adapter: m.harness.adapter.clone(),
                runtime: a.reservation.runtime.runtime.clone(),
                qualification: a.reservation.runtime.qualification.clone(),
                renderer: renderer.clone(),
                handoff: HandoffKind::OpaquePrivateFileV1,
                executable: FilePin {
                    path: file.path.clone(),
                    artifact: file.artifact.clone(),
                },
                helper: FilePin {
                    path: file.path.clone(),
                    artifact: file.artifact.clone(),
                },
                tmux: FilePin {
                    path: file.path.clone(),
                    artifact: file.artifact.clone(),
                },
            },
        };
        let installation = NativeExecInstallation::open(
            manifest.clone(),
            ExpectedAdapter {
                manifest_digest: &manifest.digest().unwrap(),
                adapter: &m.harness.adapter,
                runtime: &a.reservation.runtime.runtime,
                qualification: &a.reservation.runtime.qualification,
                renderer: &renderer,
            },
            &NativeExecPool::new(4 * 1024 * 1024, 1).unwrap(),
        )
        .unwrap();
        let profile = NativeCodexHostProfile::new(
            root.clone(),
            installation,
            CodexExecProfile {
                harness: m.harness.clone(),
                permissions_digest: None,
                renderer,
                confinement: None,
            },
            80,
            24,
        )
        .unwrap();
        h.pipeline()
            .launch_phase_native(&execution, Arc::new(profile))
            .await
    } else {
        let profile = SyntheticHostProfile::new(SyntheticHostConfig {
            root: root.clone(),
            helper: file.clone(),
            tmux: file.clone(),
            program: file,
            harness: m.harness.clone(),
            capabilities: capabilities(),
            renderer,
            columns: 80,
            rows: 24,
            mode: SyntheticMode::ExitImmediately,
        })
        .unwrap();
        h.pipeline()
            .launch_phase_synthetic(&execution, profile)
            .await
    };
    let error = match result {
        Err(error) => error,
        Ok(_) => panic!("service launch was admitted"),
    };
    assert_eq!(
        error.downcast_ref::<ServiceRefusal>(),
        Some(&ServiceRefusal::RequiredServiceUnavailable {
            service: Service::Postgres,
            backend
        })
    );
    assert!(
        !marker.exists(),
        "harness executed despite required postgres"
    );
    assert_eq!(
        fs::read_dir(&root).unwrap().count(),
        0,
        "host configuration started"
    );
    let history = h.pipeline().phase_host_history(h.id).unwrap().unwrap();
    assert!(history.host_intent.is_none() && history.running.is_none());
    let evidence = serde_json::to_value(history.intent.provisioning.unwrap()).unwrap();
    assert_eq!(
        evidence["workspace_required"],
        a.reservation.workspace_required
    );
    assert_eq!(evidence["services"], json!([{"service":"postgres"}]));
    assert_eq!(evidence["postgres"]["outcome"], "refused");
    assert_eq!(
        evidence["postgres"]["refusal"]["reason"],
        "required_service_unavailable"
    );
}

#[tokio::test]
async fn native_launch_refuses_required_postgres_before_marker_harness() {
    refuses_before_harness(true).await;
}
#[tokio::test]
async fn synthetic_launch_refuses_required_postgres_before_marker_harness() {
    refuses_before_harness(false).await;
}

#[cfg(feature = "project_environments")]
#[path = "service_launch/parking_dispatch.rs"]
mod parking_dispatch;
