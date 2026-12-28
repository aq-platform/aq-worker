use super::*;
use crate::source::{Checkpoint, GitService, Workspace};
use aq_node_git::{managed::ManagedGit, test_support::git_executable};
use aq_sandbox_archive::{
    tar::{read_tree, tree_archive},
    workspace::{collect_tree, sync_tree},
};
use aq_worker_protocol::{ObjectId, SourceBinding};
use serde_json::{Value, json};
use std::{fs, process::Command};
use tempfile::TempDir;

#[test]
#[ignore = "requires pinned AQ_GIT_TEST_BINARY and AQ_GIT_TEST_SHA256"]
fn managed_recording_survives_export_replay_and_publication() {
    let fixture = Fixture::new();
    let sandbox = fixture.dir.path().join("sandbox");
    std::fs::create_dir(&sandbox).unwrap();
    let initial = collect_tree(&fixture.workspace.path, LIMIT).unwrap();
    copy_snapshot(&sandbox, &initial);
    std::fs::write(
        sandbox.join("test.sh"),
        "actual=$(sh add.sh 2 3)\nif [ \"$actual\" != 5 ]; then\n  printf 'expected 5, got %s\\n' \"$actual\" >&2\n  exit 1\nfi\n",
    )
    .unwrap();
    test_at(&sandbox, false);

    let managed = ManagedGit::new(Path::new(git_executable()));
    let red_tree = collect_tree(&sandbox, LIMIT).unwrap();
    let snapshot = |message: &str| {
        managed
            .snapshot(
                &fixture.workspace.path,
                &fixture.binding.base.hex,
                message,
                None,
                |scratch| {
                    copy_snapshot(scratch, &red_tree);
                    Ok(())
                },
            )
            .unwrap()
    };
    let record = |message: &str| {
        managed
            .retain(
                &fixture.workspace.path,
                &fixture.binding.base.hex,
                snapshot(message),
            )
            .unwrap()
    };
    let stale = snapshot("In-flight snapshot");
    let red = record("Add failing addition test");
    assert!(
        managed
            .retain(&fixture.workspace.path, &fixture.binding.base.hex, stale)
            .is_err()
    );
    assert_eq!(red, record("Retry unchanged snapshot"));
    assert!(!fixture.workspace.path.join("test.sh").exists());
    assert_eq!(fixture.head(), fixture.binding.base);

    // A transient unsupported attribute cannot enter the retained chain.
    let result = managed.snapshot(
        &fixture.workspace.path,
        &fixture.binding.base.hex,
        "Refused attributes",
        None,
        |scratch| {
            copy_snapshot(scratch, &red_tree);
            std::fs::write(scratch.join(".gitattributes"), "* text\n")?;
            Ok(())
        },
    );
    assert!(result.is_err());

    // Normal stopped copy-back replaces the files. The allocated Git owner
    // keeps its original generation while adopting the recorded parent.
    std::fs::write(sandbox.join("add.sh"), "echo $(($1 + $2))\n").unwrap();
    test_at(&sandbox, true);
    copy_snapshot(
        &fixture.workspace.path,
        &collect_tree(&sandbox, LIMIT).unwrap(),
    );
    let mut history = super::super::tests::history();
    history.scope.source = fixture.binding.clone();
    history.scope.workspace = fixture.workspace.clone();
    history.scope.git_author = None;
    let checkpoint_head = || {
        fixture
            .worker
            .client
            .stopped_checkpoint_head(&fixture.binding, &fixture.workspace, &fixture.allocation)
            .unwrap()
    };
    let head = checkpoint_head();
    assert_eq!(head.hex, red);
    assert_eq!(
        checkpoint_head(),
        head,
        "adoption survives an interruption before intent"
    );
    freeze_operation(&mut history, "checkpoint", Some(head), Some(4096)).unwrap();
    let request = &history.source.operations["checkpoint"].request;
    assert_eq!(
        request["params"]["expected_generation"],
        fixture.workspace.generation
    );
    let checkpoint = fixture.worker.client.exchange(request).unwrap();
    assert_eq!(fixture.worker.client.exchange(request).unwrap(), checkpoint);
    let checkpoint: Checkpoint = serde_json::from_value(checkpoint).unwrap();
    assert_eq!(
        checkpoint.workspace_generation,
        fixture.workspace.generation + 1
    );
    fixture
        .worker
        .client
        .verify_result_checkpoint(&fixture.binding, &checkpoint)
        .unwrap();
    let green = checkpoint.source.clone();
    history.source.checkpoint = Some(checkpoint);
    freeze_operation(&mut history, "export", None, None).unwrap();

    let Fixture {
        dir,
        worker,
        central,
        binding,
        binary,
        pin,
        remote,
        ..
    } = fixture;
    let worker_root = worker.client.root().to_owned();
    let request = &history.source.operations["export"].request;
    let first = worker.client.exchange(request).unwrap();
    let original = verify_export(&worker_root, &first, &history).unwrap();
    // Lose the result of an applied export and reopen the service with the
    // original on-disk state before replaying the exact frozen operation.
    drop(worker);
    let worker = start(&binary, &pin, &worker_root);
    let replayed = worker.client.exchange(request).unwrap();
    let export = verify_export(&worker_root, &replayed, &history).unwrap();
    assert_eq!(replayed, first);
    assert_eq!(export.artifact, original.artifact);
    assert_eq!(export.manifest_digest, original.manifest_digest);
    assert_eq!(export.manifest.source, green);
    assert_eq!(export.manifest.prerequisites, vec![binding.base.clone()]);
    let artifact = export.artifact;
    stage(&worker, &central, artifact);
    let import_id = Uuid::new_v4();
    let import = GitAction::Import {
        artifact_handle: artifact,
    }
    .request(&binding, import_id);
    let imported = central.client.exchange(&import).unwrap();
    assert_eq!(central.client.exchange(&import).unwrap(), imported);
    assert_eq!(imported["source"], json!(green));
    let candidate = request_git(
        &central,
        &binding,
        "candidate.create",
        json!({
            "base": binding.base, "sources": [{"oid": green, "retention_handle": imported["retention_handle"]}],
            "commit": {"name":"Fixture","email":"fixture@invalid","message":"Publish fixture"}
        }),
        1,
    );
    assert_eq!(candidate["candidate"], json!(green));
    let published = request_git(
        &central,
        &binding,
        "publish",
        json!({
            "candidate_id": candidate["candidate_id"], "target":"refs/heads/main",
            "expected_old":binding.base
        }),
        1,
    );
    assert_eq!(published["outcome"], "applied", "{published}");

    let fetched = dir.path().join("fetched");
    fs::create_dir(&fetched).unwrap();
    git(&fetched, &["init", "-q"]);
    git(
        &fetched,
        &["fetch", "-q", remote.to_str().unwrap(), "refs/heads/main"],
    );
    assert_eq!(git(&fetched, &["rev-parse", "FETCH_HEAD"]), green.hex);
    assert_eq!(git(&fetched, &["rev-parse", "FETCH_HEAD^"]), red);
    assert_eq!(
        git(&fetched, &["rev-parse", "FETCH_HEAD^^"]),
        binding.base.hex
    );
    git(&fetched, &["checkout", "-qd", &red]);
    assert_eq!(
        git(&fetched, &["show", "-s", "--format=%s", "HEAD"]),
        "Add failing addition test"
    );
    test_at(&fetched, false);
    git(&fetched, &["checkout", "-qd", &green.hex]);
    test_at(&fetched, true);
    eprintln!(
        "base {} red {red} green {} export {artifact} import {import_id} publication {published}",
        binding.base.hex, green.hex
    );
}

const LIMIT: u64 = 1024 * 1024;

fn copy_snapshot(target: &Path, entries: &[aq_sandbox_archive::tar::TreeEntry]) {
    let archive = tree_archive("work", entries).unwrap();
    sync_tree(target, &read_tree(&archive, LIMIT).unwrap()).unwrap();
}

fn test_at(path: &Path, success: bool) {
    let output = Command::new("sh")
        .arg("test.sh")
        .current_dir(path)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(if success { 0 } else { 1 }));
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert_eq!(stderr, if success { "" } else { "expected 5, got -1\n" });
    eprintln!("sh test.sh -> {} {}", output.status, stderr.trim());
}

fn git(path: &Path, args: &[&str]) -> String {
    aq_node_git::test_support::git(path, args)
}

struct Fixture {
    dir: TempDir,
    worker: GitService,
    central: GitService,
    binding: SourceBinding,
    binary: PathBuf,
    pin: String,
    remote: PathBuf,
    allocation: Value,
    workspace: Workspace,
}

impl Fixture {
    fn new() -> Self {
        let binary = PathBuf::from(std::env::var_os("AQ_GIT_TEST_BINARY").unwrap());
        let pin = std::env::var("AQ_GIT_TEST_SHA256").unwrap();
        let dir = tempfile::tempdir().unwrap();
        let seed = dir.path().join("seed");
        fs::create_dir(&seed).unwrap();
        git(&seed, &["init", "-qb", "main"]);
        fs::write(seed.join("add.sh"), "echo $(($1 - $2))\n").unwrap();
        git(&seed, &["add", "add.sh"]);
        git(
            &seed,
            &[
                "-c",
                "user.name=Fixture",
                "-c",
                "user.email=fixture@invalid",
                "commit",
                "-qm",
                "Fixture base",
            ],
        );
        let base = ObjectId {
            algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
            hex: git(&seed, &["rev-parse", "HEAD"]),
        };
        let remote = dir.path().join("remote.git");
        git(
            &seed,
            &["clone", "-q", "--bare", ".", remote.to_str().unwrap()],
        );
        let binding = SourceBinding {
            repository_id: Uuid::new_v4(),
            binding_generation: 1,
            logical_identity: "fixture".into(),
            base,
        };
        let central = start(&binary, &pin, &dir.path().join("central"));
        request_git(
            &central,
            &binding,
            "repo.register",
            json!({"binding": {
                "identity":"fixture", "mode":"central","remote_url":remote,"allow_file_transport":true,
                "allowed_refs":["refs/heads/main"], "allowed_targets":["refs/heads/main"]
            }}),
            0,
        );
        request_git(&central, &binding, "repo.sync", json!({}), 1);
        let create = GitAction::Create.request(&binding, Uuid::new_v4());
        let w = central.client.exchange(&create).unwrap();
        let c = request_git(
            &central,
            &binding,
            "workspace.checkpoint",
            json!({
                "workspace_id":w["workspace_id"], "expected_generation":w["generation"],
                "expected_head":binding.base, "quiescent":true
            }),
            1,
        );
        let artifact = central
            .client
            .exchange(
                &GitAction::Export {
                    source: binding.base.clone(),
                    retention_handle: serde_json::from_value(c["retention_handle"].clone())
                        .unwrap(),
                }
                .request(&binding, Uuid::new_v4()),
            )
            .unwrap();
        let artifact = serde_json::from_value(artifact["artifact_handle"].clone()).unwrap();
        let worker = start(&binary, &pin, &dir.path().join("worker"));
        worker
            .client
            .exchange(&GitAction::Register.request(&binding, Uuid::new_v4()))
            .unwrap();
        stage(&central, &worker, artifact);
        worker
            .client
            .exchange(
                &GitAction::Import {
                    artifact_handle: artifact,
                }
                .request(&binding, Uuid::new_v4()),
            )
            .unwrap();
        let allocation = worker
            .client
            .exchange(&GitAction::Create.request(&binding, Uuid::new_v4()))
            .unwrap();
        let workspace = serde_json::from_value(allocation.clone()).unwrap();
        Self {
            dir,
            worker,
            central,
            binding,
            binary,
            pin,
            remote,
            allocation,
            workspace,
        }
    }

    fn head(&self) -> ObjectId {
        self.worker
            .client
            .checkpoint_head(&self.binding, &self.workspace, &self.allocation)
            .unwrap()
    }
}

fn start(binary: &Path, pin: &str, root: &Path) -> GitService {
    GitService::start_with_git(binary, pin, root, Path::new(git_executable())).unwrap()
}

fn stage(from: &GitService, to: &GitService, id: Uuid) {
    let source = from.client.root().join("artifacts").join(id.to_string());
    let incoming = to
        .client
        .root()
        .join("artifacts/incoming")
        .join(id.to_string());
    fs::create_dir_all(&incoming).unwrap();
    for file in ["manifest.json", "objects.bundle"] {
        fs::copy(source.join(file), incoming.join(file)).unwrap();
    }
}

fn request_git(
    service: &GitService,
    binding: &SourceBinding,
    operation: &str,
    params: Value,
    generation: u64,
) -> Value {
    let operation_id = Uuid::new_v4();
    service
        .client
        .exchange(&json!({
            "protocol_version":1, "request_id":operation_id,
            "operation":operation, "operation_id":operation_id,
            "repository_id":binding.repository_id, "expected_binding_generation":generation,
            "params":params
        }))
        .unwrap()
}
