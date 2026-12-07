use super::*;
use crate::service::recover_checkout::source::ManagedSource;
use aq_node_git::test_support::git_executable;
use aq_node_service::{AqGit, AqGitConfig, ManagedCheckout};
use aq_worker::source::GitClient;
use aq_worker_protocol::{
    ObjectId, SourceBinding,
    retained_git::{Checkpoint, GitAction, PendingGitOperation, Workspace},
};

#[derive(Clone)]
pub(super) struct Fixture {
    pub(super) config: AqGitConfig,
    binding: SourceBinding,
    workspace: Workspace,
    create: PendingGitOperation,
    inspection: Value,
    artifact: Uuid,
    manifest_digest: Digest,
    checkpoint: Option<Checkpoint>,
}

impl Fixture {
    fn identity(&self, launch: &LaunchBinding) -> Identity {
        let mut original = identity();
        original.request.binding = launch.clone();
        original.request.retention = Retention::SourceExport {
            artifact_id: self.artifact,
            manifest_digest: self.manifest_digest.clone(),
            checkpoint: self.binding.base.hex.clone(),
        };
        original
    }

    fn verify(&self, git: &GitClient, head: &ObjectId) -> Result<ManagedCheckout> {
        ManagedSource::recorded(
            git.root(),
            &self.workspace,
            &self.binding,
            &self.create,
            &self.inspection,
        )?
        .verify(git, self.checkpoint.as_ref(), &head.hex)
    }

    pub(super) async fn recover(
        &self,
        ctx: &SlotContext,
        launch: &LaunchBinding,
    ) -> Result<RecoverOutcome> {
        let held = lock(&ctx.state_dir);
        assert_eq!(detach::pending(&ctx.state_dir)?.as_ref(), Some(launch));
        let git = GitClient::new(&ctx.git_socket, &ctx.state_dir.join("git"))?;
        let managed = self.verify(&git, &self.binding.base)?;
        let worker = WorkerConfig::load(&ctx.enrollment)?;
        Operation::open(&ctx.state_dir, &held, self.identity(launch))?
            .acknowledge(&link(&worker.server_url))
            .await?;
        Ok(RecoverOutcome::TerminalRetained {
            attempt: launch.attempt_id,
            generation: launch.assignment_generation,
            managed: Some(managed),
        })
    }
}

fn request(
    git: &GitClient,
    repository: Uuid,
    generation: u64,
    operation: &str,
    params: Value,
) -> Value {
    let id = Uuid::new_v4();
    git.exchange(&json!({
        "protocol_version": 1, "request_id": id, "operation_id": id, "operation": operation,
        "repository_id": repository, "expected_binding_generation": generation, "params": params
    }))
    .unwrap()
}

async fn hydrated(
    config: AqGitConfig,
    layout: &Layout,
    current: &Path,
    central: &Central,
) -> (Fixture, AqGit, GitClient) {
    let socket = layout.git_socket(1);
    let helper = AqGit::start(&config, current, &socket).await.unwrap();
    let worker_git = GitClient::new(&socket, &current.join("git")).unwrap();
    let original = tempfile::tempdir().unwrap();
    let original_socket = original.path().join("git.sock");
    let exporter = AqGit::start(&config, original.path(), &original_socket)
        .await
        .unwrap();
    let central_git = GitClient::new(&original_socket, &original.path().join("git")).unwrap();
    let seed = central.dir.path().join("seed");
    let base = ObjectId {
        algorithm: aq_worker_protocol::ObjectAlgorithm::Sha1,
        hex: git(&seed, &["rev-parse", "HEAD"]),
    };
    let repository = Uuid::new_v4();
    let identity = "terminal-retention-fixture";
    request(
        &central_git,
        repository,
        0,
        "repo.register",
        json!({"binding":{
            "identity":identity, "mode":"central", "binding_generation":1,
            "remote_url":seed, "allow_file_transport":true, "allowed_refs":["refs/heads/main"]
        }}),
    );
    request(&central_git, repository, 1, "repo.sync", json!({}));
    let source = request(
        &central_git,
        repository,
        1,
        "workspace.create",
        json!({"base": base}),
    );
    let checkpoint = request(
        &central_git,
        repository,
        1,
        "workspace.checkpoint",
        json!({
            "workspace_id": source["workspace_id"], "expected_generation": source["generation"],
            "expected_head": base, "quiescent":true
        }),
    );
    let exported = request(
        &central_git,
        repository,
        1,
        "artifact.export",
        json!({
            "source":base, "base":base, "retention_handle":checkpoint["retention_handle"]
        }),
    );
    let artifact: Uuid = serde_json::from_value(exported["artifact_handle"].clone()).unwrap();
    let stage = current
        .join("git/artifacts/incoming")
        .join(artifact.to_string());
    let source = central_git
        .root()
        .join("artifacts")
        .join(artifact.to_string());
    let manifest = fs::read(source.join("manifest.json")).unwrap();
    write_private(&stage.join("manifest.json"), &manifest).unwrap();
    write_private(
        &stage.join("objects.bundle"),
        &fs::read(source.join("objects.bundle")).unwrap(),
    )
    .unwrap();
    exporter.stop().await.unwrap();
    let binding = SourceBinding {
        repository_id: repository,
        binding_generation: 1,
        logical_identity: identity.into(),
        base,
    };
    worker_git
        .exchange(&GitAction::Register.request(&binding, Uuid::new_v4()))
        .unwrap();
    worker_git
        .exchange(
            &GitAction::Import {
                artifact_handle: artifact,
            }
            .request(&binding, Uuid::new_v4()),
        )
        .unwrap();
    let operation_id = Uuid::new_v4();
    let request = GitAction::Create.request(&binding, operation_id);
    let allocation = worker_git.exchange(&request).unwrap();
    let workspace: Workspace = serde_json::from_value(allocation.clone()).unwrap();
    let inspection = worker_git
        .query(
            &binding,
            "workspace.inspect",
            json!({"workspace_id": workspace.workspace_id}),
        )
        .unwrap();
    let create = PendingGitOperation {
        operation_id,
        request,
        result: Some(allocation),
    };
    let fixture = Fixture {
        config,
        binding,
        workspace,
        create,
        inspection,
        artifact,
        manifest_digest: Digest::of(&manifest),
        checkpoint: None,
    };
    (fixture, helper, worker_git)
}

fn reject_mismatches(fixture: &Fixture, git: &GitClient) {
    let head = &fixture.binding.base;
    fixture.verify(git, head).unwrap();
    let mut wrong = fixture.clone();
    wrong.workspace.workspace_id = Uuid::new_v4();
    assert!(wrong.verify(git, head).is_err());
    let mut wrong = fixture.clone();
    wrong.workspace.generation += 1;
    assert!(wrong.verify(git, head).is_err());
    let mut wrong = fixture.clone();
    wrong.binding.repository_id = Uuid::new_v4();
    assert!(wrong.verify(git, head).is_err());
    let mut wrong = fixture.clone();
    wrong.binding.binding_generation += 1;
    assert!(wrong.verify(git, head).is_err());
    let mut wrong = fixture.clone();
    wrong.binding.logical_identity.push_str("-wrong");
    assert!(wrong.verify(git, head).is_err());
    let mut wrong = fixture.clone();
    wrong.inspection["workspace"]["config_digest"] = json!("changed");
    assert!(wrong.verify(git, head).is_err());
    let mut wrong_head = head.clone();
    wrong_head.hex = "f".repeat(40);
    assert!(fixture.verify(git, &wrong_head).is_err());

    let file = fixture.workspace.path.join("a.txt");
    let original = fs::read(&file).unwrap();
    fs::write(&file, b"dirty stopped source").unwrap();
    assert!(
        format!("{:#}", fixture.verify(git, head).unwrap_err()).contains("uncommitted changes")
    );
    fs::write(&file, original).unwrap();
    let extra = fixture.workspace.path.join("untracked");
    fs::write(&extra, b"untracked").unwrap();
    assert!(fixture.verify(git, head).is_err());
    fs::remove_file(extra).unwrap();

    let escaped = tempfile::tempdir().unwrap();
    let moved = escaped.path().join("checkout");
    fs::rename(&fixture.workspace.path, &moved).unwrap();
    std::os::unix::fs::symlink(&moved, &fixture.workspace.path).unwrap();
    assert!(fixture.verify(git, head).is_err());
    fs::remove_file(&fixture.workspace.path).unwrap();
    fs::rename(moved, &fixture.workspace.path).unwrap();
    fixture.verify(git, head).unwrap();
}

#[test]
#[ignore = "requires a real aq-git binary in AQ_GIT_TEST_BINARY"]
fn terminal_retention_managed_workspace_service_reuses_slot_after_ack_and_detach() {
    let binary = std::env::var_os("AQ_GIT_TEST_BINARY").expect("explicit AQ Git test binary");
    let config = AqGitConfig {
        binary: binary.into(),
        git_executable: git_executable().into(),
    };
    let original = identity();
    let launch = original.request.binding.clone();
    let ledger = Arc::new(Ledger::default());
    let next = Uuid::new_v4();
    let central = polling_peer(
        ledger.clone(),
        Arc::new(Mutex::new(PeerState {
            task: original.task_id,
            next,
            generation: 2,
        })),
    );
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
    let layout = Layout {
        node: Some(1),
        config_dir: dir.path().join("cfg"),
        state_root: dir.path().join("state"),
        runtime_root: dir.path().join("run"),
    };
    EnrollmentFile {
        server_url: central.url.clone(),
        node_id: original.request.node_id().unwrap(),
        credential: node_credential(),
        cf_client_id: None,
        cf_client_secret: None,
    }
    .save(&layout.slot_enrollment(1))
    .unwrap();
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let current = layout.fresh_current(1).unwrap();
            let (mut fixture, helper, git_client) =
                hydrated(config, &layout, &current, &central).await;
            let attempt = launch.attempt_id;
            let relative = fixture.workspace.path.strip_prefix(&current).unwrap();
            reject_mismatches(&fixture, &git_client);
            let stopped_checkpoint = request(
                &git_client,
                fixture.binding.repository_id,
                fixture.binding.binding_generation,
                "workspace.checkpoint",
                json!({
                    "workspace_id": fixture.workspace.workspace_id,
                    "expected_generation": fixture.workspace.generation,
                    "expected_head": fixture.binding.base,
                    "quiescent": true
                }),
            );
            assert!(fixture.verify(&git_client, &fixture.binding.base).is_err());
            fixture.checkpoint = Some(serde_json::from_value(stopped_checkpoint).unwrap());
            fixture.verify(&git_client, &fixture.binding.base).unwrap();
            assert!(
                AqGit::start(&fixture.config, &current, &layout.git_socket(1))
                    .await
                    .is_err()
            );
            let held = lock(&current);
            assert!(fs2::FileExt::try_lock_exclusive(&File::open(&current).unwrap()).is_err());
            let audit = Path::new("journal/stopped");
            write_private(&current.join(audit), attempt.as_bytes()).unwrap();
            write_private(&current.join("result/outbox"), b"original result audit").unwrap();
            let why = format!("sandbox_absent: attempt {attempt}");
            write_private(&layout.slot_held(1), why.as_bytes()).unwrap();
            helper.stop().await.unwrap();
            Operation::open(&current, &held, fixture.identity(&launch))
                .unwrap()
                .acknowledge(&link(&central.url))
                .await
                .unwrap();
            assert_eq!(terminal_retention_hold(&current).unwrap(), Some(why));
            assert!(detach::pending(&current).unwrap().is_none());
            detach::request_owner(&current, &held, &launch).unwrap();
            drop(held);

            let target = layout.terminal_custody(1, attempt, launch.assignment_generation);
            assert!(
                run(
                    &layout,
                    &central,
                    launch.clone(),
                    original.task_id,
                    Cut::HelperStop,
                    Some(fixture.clone())
                )
                .await
                .is_none()
            );
            assert!(current.exists() && !target.exists());
            let accepted = run(
                &layout,
                &central,
                launch.clone(),
                original.task_id,
                Cut::None,
                Some(fixture.clone()),
            )
            .await
            .unwrap();
            assert_eq!(accepted.attempt_id, next);
            assert_eq!(accepted.assignment_generation, 2);
            let checkout = layout
                .retained_checkout(1, attempt, launch.assignment_generation)
                .unwrap();
            assert_eq!(checkout, target.join(relative));
            assert_eq!(
                git(&checkout, &["rev-parse", "HEAD"]),
                fixture.binding.base.hex
            );
            assert_eq!(git(&checkout, &["show", "HEAD:a.txt"]), "one");
            assert!(git(&checkout, &["status", "--porcelain"]).is_empty());
            assert_eq!(fs::read(target.join(audit)).unwrap(), attempt.as_bytes());
            assert_eq!(
                fs::read(target.join("result/outbox")).unwrap(),
                b"original result audit"
            );
            assert_eq!(ledger.0.lock().unwrap()[&attempt].len(), 1);
        });
}
