//! Public launch APIs with a real marker executable; no host or provider starts.
use super::*;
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
    let (h, _git, execution) = ready_profile(HOST_OBSERVATION_WINDOW_MS, codex, true).await;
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
    let history = current_host(&h);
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
