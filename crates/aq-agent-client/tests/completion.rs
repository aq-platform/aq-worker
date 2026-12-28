//! File/CLI vectors only. Fake presence/acks below create no real worker or B1 authority.
use aq_agent_client::completion::ResultClient;
use aq_agent_result_local::{
    self as wire, Acknowledgment, Binding, Conclusion, Phase, Presence, Submission, SubmissionInput,
};
use aq_session_protocol::{ArtifactRef, Digest, ProfiledOffer, Text};
use std::{
    fs::{File, OpenOptions},
    os::unix::fs::{OpenOptionsExt, PermissionsExt, symlink},
    path::PathBuf,
    process::Command,
};
use uuid::Uuid;
struct Fixture {
    dir: tempfile::TempDir,
    binding: Binding,
    owner: Option<File>,
}
impl Fixture {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::create_dir(dir.path().join(wire::SUBMISSIONS_DIRECTORY)).unwrap();
        std::fs::set_permissions(
            dir.path().join(wire::SUBMISSIONS_DIRECTORY),
            std::fs::Permissions::from_mode(0o700),
        )
        .unwrap();
        let offer: ProfiledOffer =
            serde_json::from_slice(include_bytes!("fixtures/profiled-offer.json")).unwrap();
        let binding = Binding {
            schema_version: 1,
            launch: offer.binding,
            execution_record_digest: Digest::of(b"fixture only, not actual execution"),
            expected_outcome: ArtifactRef {
                id: Text::new("aq.expected-outcome").unwrap(),
                version: Text::new("1").unwrap(),
                digest: Digest::of(b"fixture outcome"),
            },
            operation_id: Uuid::new_v4(),
            report_id: Uuid::new_v4(),
            nonce: Uuid::new_v4(),
        };
        let owner = OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(dir.path().join(wire::OWNER_LOCK_FILE))
            .unwrap();
        fs2::FileExt::try_lock_exclusive(&owner).unwrap();
        let this = Self {
            dir,
            binding,
            owner: Some(owner),
        };
        this.write(wire::BINDING_FILE, &wire::encode(&this.binding).unwrap());
        let stamp = aq_agent_client::journal::Stamp::now().unwrap();
        this.presence(Presence {
            schema_version: 1,
            binding_digest: this.binding.digest().unwrap(),
            kernel_boot_id: stamp.boot_id,
            original_execution_deadline_boot_ns: (stamp.boottime_ms + 10_000) * 1_000_000,
            original_hard_deadline_boot_ns: (stamp.boottime_ms + 20_000) * 1_000_000,
        });
        this
    }
    fn write(&self, name: &str, bytes: &[u8]) {
        std::fs::write(self.dir.path().join(name), bytes).unwrap();
        std::fs::set_permissions(
            self.dir.path().join(name),
            std::fs::Permissions::from_mode(0o600),
        )
        .unwrap();
    }
    fn release_owner(&mut self) {
        let owner = self.owner.take().unwrap();
        // A concurrent CLI test can briefly inherit the open description before exec.
        fs2::FileExt::unlock(&owner).unwrap();
    }
    fn presence(&self, presence: Presence) {
        self.write(wire::PRESENCE_FILE, &wire::encode(&presence).unwrap());
    }
    fn client(&self) -> ResultClient {
        ResultClient::open(self.dir.path()).unwrap()
    }
    fn path(&self) -> PathBuf {
        self.dir
            .path()
            .join(wire::SUBMISSIONS_DIRECTORY)
            .join(wire::SUBMISSION_FILE)
    }
    fn input(&self) -> SubmissionInput {
        SubmissionInput {
            schema_version: 1,
            conclusion: Conclusion::new(
                "Changed scoped file; cargo test -p example exit0; limits none",
            )
            .unwrap(),
        }
    }
    fn submission(&self) -> Submission {
        wire::decode(&std::fs::read(self.path()).unwrap()).unwrap()
    }
    fn ack(&self, phase: Phase) -> Acknowledgment {
        let s = self.submission();
        Acknowledgment {
            schema_version: 1,
            operation_id: s.binding.operation_id,
            report_id: s.binding.report_id,
            binding_digest: s.binding.digest().unwrap(),
            submission_digest: s.digest().unwrap(),
            phase,
        }
    }
    fn publish_ack(&self, ack: &Acknowledgment) {
        self.write(wire::ACK_FILE, &wire::encode(ack).unwrap());
    }
}
#[test]
fn one_original_outbox_reopens_and_conflicting_conclusion_never_replaces_it() {
    let f = Fixture::new();
    assert_eq!(f.client().submit(f.input()).unwrap().exit_code, 10);
    let bytes = std::fs::read(f.path()).unwrap();
    let repeat = f.client().submit(f.input()).unwrap();
    assert_eq!(repeat.exit_code, 10);
    assert_eq!(bytes, std::fs::read(f.path()).unwrap());
    let changed = SubmissionInput {
        schema_version: 1,
        conclusion: Conclusion::new("different claim").unwrap(),
    };
    assert_eq!(f.client().submit(changed).unwrap().exit_code, 11);
    assert_eq!(bytes, std::fs::read(f.path()).unwrap());
    assert!(
        !repeat
            .value
            .to_string()
            .contains(&f.binding.nonce.to_string())
    );
}
#[test]
fn missing_owner_original_execution_expiry_and_changed_boot_refuse_new_publication() {
    let mut f = Fixture::new();
    f.release_owner();
    assert_eq!(f.client().submit(f.input()).unwrap().exit_code, 13);
    assert!(!f.path().exists());
    let f = Fixture::new();
    let stamp = aq_agent_client::journal::Stamp::now().unwrap();
    f.presence(Presence {
        schema_version: 1,
        binding_digest: f.binding.digest().unwrap(),
        kernel_boot_id: stamp.boot_id,
        original_execution_deadline_boot_ns: 1,
        original_hard_deadline_boot_ns: (stamp.boottime_ms + 20_000) * 1_000_000,
    });
    assert_eq!(f.client().submit(f.input()).unwrap().exit_code, 13);
    assert!(!f.path().exists());
    assert_eq!(
        f.client().status().unwrap().value["phase"]["kind"],
        "needs_reconciliation",
        "expired unclaimed scope must not advertise ready_for_claim"
    );
    let f = Fixture::new();
    let stamp = aq_agent_client::journal::Stamp::now().unwrap();
    f.presence(Presence {
        schema_version: 1,
        binding_digest: f.binding.digest().unwrap(),
        kernel_boot_id: Uuid::new_v4(),
        original_execution_deadline_boot_ns: (stamp.boottime_ms + 10_000) * 1_000_000,
        original_hard_deadline_boot_ns: (stamp.boottime_ms + 20_000) * 1_000_000,
    });
    assert_eq!(f.client().submit(f.input()).unwrap().exit_code, 13);
    assert!(!f.path().exists());
}
/// A claim made while no worker owns the intake (the seconds of a worker restart) waits and is
/// published once an owner is back. The wait ends at the original execution deadline, with
/// nothing published.
#[test]
fn a_claim_waits_for_an_absent_owner_until_it_returns_or_the_execution_deadline_passes() {
    let mut f = Fixture::new();
    f.release_owner();
    let next_worker = File::open(f.dir.path().join(wire::OWNER_LOCK_FILE)).unwrap();
    let mut waits = 0;
    let taken = f
        .client()
        .submit_when_owned(f.input(), || {
            waits += 1;
            fs2::FileExt::try_lock_exclusive(&next_worker).unwrap();
        })
        .unwrap();
    assert_eq!((waits, taken.exit_code), (1, 10), "{}", taken.value);
    assert!(f.path().exists());

    let mut f = Fixture::new();
    f.release_owner();
    let stamp = aq_agent_client::journal::Stamp::now().unwrap();
    let mut waits = 0;
    let expired = f
        .client()
        .submit_when_owned(f.input(), || {
            waits += 1;
            f.presence(Presence {
                schema_version: 1,
                binding_digest: f.binding.digest().unwrap(),
                kernel_boot_id: stamp.boot_id,
                original_execution_deadline_boot_ns: 1,
                original_hard_deadline_boot_ns: (stamp.boottime_ms + 20_000) * 1_000_000,
            });
        })
        .unwrap();
    assert_eq!((waits, expired.exit_code), (1, 13), "{}", expired.value);
    assert_eq!(expired.value["phase"]["code"], "owner_unavailable");
    assert!(!f.path().exists());
}
#[test]
fn acknowledgment_pins_foreign_bytes_and_owner_loss_cannot_become_live_acceptance() {
    let mut f = Fixture::new();
    f.client().submit(f.input()).unwrap();
    let ack = f.ack(Phase::Accepted);
    f.publish_ack(&ack);
    assert_eq!(
        f.client().status().unwrap().value["phase"]["kind"],
        "accepted"
    );
    let stamp = aq_agent_client::journal::Stamp::now().unwrap();
    f.presence(Presence {
        schema_version: 1,
        binding_digest: f.binding.digest().unwrap(),
        kernel_boot_id: stamp.boot_id,
        original_execution_deadline_boot_ns: 1,
        original_hard_deadline_boot_ns: (stamp.boottime_ms + 20_000) * 1_000_000,
    });
    f.publish_ack(&f.ack(Phase::Finalizing));
    let finalizing = f.client().status().unwrap();
    assert_eq!(finalizing.exit_code, 10);
    assert_eq!(finalizing.value["phase"]["kind"], "finalizing");
    assert_eq!(finalizing.value["owner_present"], true);
    let mut foreign = ack.clone();
    foreign.submission_digest = Digest::of(b"another conclusion");
    f.publish_ack(&foreign);
    assert!(f.client().status().is_err());
    f.publish_ack(&ack);
    f.release_owner();
    let recovered = f.client().status().unwrap();
    assert_eq!(recovered.exit_code, 13);
    assert_eq!(recovered.value["phase"]["kind"], "needs_reconciliation");
    let recorded = f.ack(Phase::Recorded {
        receipt: ArtifactRef {
            id: Text::new(format!("aq.result-record/{}", f.binding.report_id)).unwrap(),
            version: Text::new("1").unwrap(),
            digest: Digest::of(b"fixture reference, not actual B1 proof"),
        },
    });
    f.publish_ack(&recorded);
    assert_eq!(
        f.client().status().unwrap().exit_code,
        0,
        "recorded is historical data only"
    );
    assert!(
        !f.client().status().unwrap().value["owner_present"]
            .as_bool()
            .unwrap()
    );
}
#[test]
fn new_publication_waits_for_exact_worker_ack_without_replacing_original() {
    let f = Fixture::new();
    let claim_path = f.path();
    let root = f.dir.path().to_owned();
    let worker = std::thread::spawn(move || {
        while !claim_path.exists() {
            std::thread::yield_now();
        }
        let bytes = std::fs::read(&claim_path).unwrap();
        let s: Submission = wire::decode(&bytes).unwrap();
        let ack = Acknowledgment {
            schema_version: 1,
            operation_id: s.binding.operation_id,
            report_id: s.binding.report_id,
            binding_digest: s.binding.digest().unwrap(),
            submission_digest: s.digest().unwrap(),
            phase: Phase::Accepted,
        };
        let pending = root.join("ack.pending");
        std::fs::write(&pending, wire::encode(&ack).unwrap()).unwrap();
        std::fs::set_permissions(&pending, std::fs::Permissions::from_mode(0o400)).unwrap();
        std::fs::rename(pending, root.join(wire::ACK_FILE)).unwrap();
        bytes
    });
    let result = f.client().submit(f.input()).unwrap();
    assert_eq!(result.exit_code, 10);
    assert_eq!(result.value["phase"]["kind"], "accepted");
    assert_eq!(std::fs::read(f.path()).unwrap(), worker.join().unwrap());
}
#[test]
fn control_fault_after_publication_preserves_original_possible_effect() {
    let f = Fixture::new();
    let claim_path = f.path();
    let root = f.dir.path().to_owned();
    let fault = std::thread::spawn(move || {
        while !claim_path.exists() {
            std::thread::yield_now();
        }
        let original = std::fs::read(&claim_path).unwrap();
        std::fs::write(root.join(wire::PRESENCE_FILE), b"{").unwrap();
        original
    });
    let result = f.client().submit(f.input()).unwrap();
    let original = fault.join().unwrap();
    let submission: Submission = wire::decode(&original).unwrap();
    assert_eq!(result.exit_code, 13);
    assert_eq!(result.value["code"], "local_submission_unknown");
    assert_eq!(result.value["effect"], "possible");
    assert_eq!(
        result.value["operation_id"],
        f.binding.operation_id.to_string()
    );
    assert_eq!(result.value["report_id"], f.binding.report_id.to_string());
    assert_eq!(
        result.value["submission_digest"],
        serde_json::to_value(submission.digest().unwrap()).unwrap()
    );
    assert_eq!(std::fs::read(f.path()).unwrap(), original);
}
#[test]
fn new_publication_wait_cannot_outlive_original_execution_deadline() {
    let f = Fixture::new();
    let stamp = aq_agent_client::journal::Stamp::now().unwrap();
    // Far past the execution deadline: only a wait bounded by that deadline returns first.
    let hard_deadline_ms = stamp.boottime_ms + 600_000;
    f.presence(Presence {
        schema_version: 1,
        binding_digest: f.binding.digest().unwrap(),
        kernel_boot_id: stamp.boot_id,
        original_execution_deadline_boot_ns: (stamp.boottime_ms + 500) * 1_000_000,
        original_hard_deadline_boot_ns: hard_deadline_ms * 1_000_000,
    });
    let result = f.client().submit(f.input()).unwrap();
    let returned = aq_agent_client::journal::Stamp::now().unwrap().boottime_ms;
    assert!(
        returned < hard_deadline_ms,
        "the wait outlived the execution deadline"
    );
    assert_eq!(result.exit_code, 10);
    assert_eq!(result.value["phase"]["kind"], "pending_local");
    assert!(f.path().exists());
    assert_eq!(f.client().submit(f.input()).unwrap().exit_code, 10);
}
#[test]
fn lost_original_with_existing_ack_refuses_replacement_even_with_presence() {
    let f = Fixture::new();
    f.client().submit(f.input()).unwrap();
    f.publish_ack(&f.ack(Phase::Accepted));
    std::fs::remove_file(f.path()).unwrap();
    let result = f.client().submit(f.input()).unwrap();
    assert_eq!(result.exit_code, 13);
    assert!(!f.path().exists());
}
#[test]
fn changed_binding_directory_or_symlink_refuses_before_any_publish() {
    let f = Fixture::new();
    let client = f.client();
    let mut changed = f.binding.clone();
    changed.nonce = Uuid::new_v4();
    f.write(wire::BINDING_FILE, &wire::encode(&changed).unwrap());
    assert!(client.submit(f.input()).is_err());
    assert!(!f.path().exists());
    let f = Fixture::new();
    let copied = f.dir.path().join("copied.json");
    std::fs::copy(f.dir.path().join(wire::BINDING_FILE), &copied).unwrap();
    std::fs::remove_file(f.dir.path().join(wire::BINDING_FILE)).unwrap();
    symlink(&copied, f.dir.path().join(wire::BINDING_FILE)).unwrap();
    assert!(ResultClient::open(f.dir.path()).is_err());
}
#[test]
fn cli_env_channel_needs_no_graph_config_and_missing_channel_never_falls_back() {
    let f = Fixture::new();
    let input = f
        .dir
        .path()
        .join(wire::SUBMISSIONS_DIRECTORY)
        .join("request.json");
    std::fs::write(&input, wire::encode(&f.input()).unwrap()).unwrap();
    let binary = env!("CARGO_BIN_EXE_aq-agent");
    let submitted = Command::new(binary)
        .env(wire::RESULT_DIR_ENV, f.dir.path())
        .args(["result", "submit", "--request-file"])
        .arg(&input)
        .output()
        .unwrap();
    assert_eq!(
        submitted.status.code(),
        Some(10),
        "{}",
        String::from_utf8_lossy(&submitted.stderr)
    );
    let value: serde_json::Value = serde_json::from_slice(&submitted.stdout).unwrap();
    assert_eq!(value["operation_id"], f.binding.operation_id.to_string());
    assert!(!value.to_string().contains(&f.binding.nonce.to_string()));
    assert!(!f.dir.path().join("config.json").exists());
    let status = Command::new(binary)
        .env(wire::RESULT_DIR_ENV, f.dir.path())
        .args(["result", "status"])
        .output()
        .unwrap();
    assert_eq!(status.status.code(), Some(10));
    let absent = Command::new(binary)
        .env_remove(wire::RESULT_DIR_ENV)
        .args(["result", "status"])
        .output()
        .unwrap();
    assert_eq!(absent.status.code(), Some(15));
}
#[test]
fn input_file_is_bounded_regular_and_privilege_fields_are_rejected() {
    let f = Fixture::new();
    let input = f
        .dir
        .path()
        .join(wire::SUBMISSIONS_DIRECTORY)
        .join("request.json");
    std::fs::write(
        &input,
        b"{\"schema_version\":1,\"conclusion\":\"a\",\"stop\":true}",
    )
    .unwrap();
    assert!(aq_agent_client::completion::read_input(&input).is_err());
    let alias = input.with_extension("link");
    symlink(&input, &alias).unwrap();
    assert!(aq_agent_client::completion::read_input(&alias).is_err());
    std::fs::write(&input, vec![b' '; wire::MAX_INPUT_BYTES + 1]).unwrap();
    assert!(aq_agent_client::completion::read_input(&input).is_err());
}
/// Spec 0006 §9 step 4: `aq result submit|status` (aq-server `aqv2`) replaces
/// `aq-agent result`, and the bundle's `aq-agent` wrapper execs `aq`. The
/// golden file is aq-server's `crates/aqv2/tests/golden/result.json`, copied
/// verbatim: aq-agent must print the same documents with the same exit
/// statuses for every step, so either client behaves the same on one outbox.
#[test]
fn aq_agent_result_matches_the_aq_result_submit_golden() {
    let golden: serde_json::Value =
        serde_json::from_slice(include_bytes!("fixtures/result-golden.json")).unwrap();
    let text = |k: &str| golden[k].as_str().unwrap().as_bytes().to_vec();
    let binding: Binding = wire::decode(&text("binding")).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let private = std::fs::Permissions::from_mode(0o700);
    std::fs::set_permissions(dir.path(), private.clone()).unwrap();
    let submissions = dir.path().join(wire::SUBMISSIONS_DIRECTORY);
    std::fs::create_dir(&submissions).unwrap();
    std::fs::set_permissions(&submissions, private).unwrap();
    let write = |name: &str, bytes: &[u8]| {
        let path = dir.path().join(name);
        std::fs::write(&path, bytes).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    };
    let owner = OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(dir.path().join(wire::OWNER_LOCK_FILE))
        .unwrap();
    fs2::FileExt::try_lock_exclusive(&owner).unwrap();
    write(wire::BINDING_FILE, &text("binding"));
    let stamp = aq_agent_client::journal::Stamp::now().unwrap();
    let presence = Presence {
        schema_version: 1,
        binding_digest: binding.digest().unwrap(),
        kernel_boot_id: stamp.boot_id,
        original_execution_deadline_boot_ns: (stamp.boottime_ms + 60_000) * 1_000_000,
        original_hard_deadline_boot_ns: (stamp.boottime_ms + 120_000) * 1_000_000,
    };
    write(wire::PRESENCE_FILE, &wire::encode(&presence).unwrap());
    write("submissions/request.json", &text("request"));
    write("submissions/other.json", &text("other"));
    let mut checked = 0;
    for step in golden["steps"].as_array().unwrap() {
        if step["aq_only"] == true {
            continue;
        }
        for (file, bytes) in step["write"].as_object().unwrap() {
            write(file, bytes.as_str().unwrap().as_bytes());
        }
        check_cli_step(step, dir.path(), &submissions);
        if step["name"] == "submit" {
            let published = submissions.join(wire::SUBMISSION_FILE);
            assert_eq!(std::fs::read(published).unwrap(), text("submission"));
        }
        checked += 1;
    }
    assert_eq!(checked, 7);
    drop(owner);
}

fn check_cli_step(step: &serde_json::Value, root: &std::path::Path, submissions: &std::path::Path) {
    let mut c = Command::new(env!("CARGO_BIN_EXE_aq-agent"));
    c.env_remove(wire::RESULT_DIR_ENV);
    if step["name"] != "no_channel" {
        c.env(wire::RESULT_DIR_ENV, root);
    }
    for arg in step["args"].as_array().unwrap() {
        c.arg(match arg.as_str().unwrap() {
            "$REQUEST" => submissions.join("request.json"),
            "$OTHER" => submissions.join("other.json"),
            a => PathBuf::from(a),
        });
    }
    let out = c.output().unwrap();
    let name = &step["name"];
    assert_eq!(
        out.status.code(),
        step["exit"].as_i64().map(|c| c as i32),
        "{name}"
    );
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        step["stdout"],
        "{name}"
    );
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        step["stderr"],
        "{name}"
    );
}
