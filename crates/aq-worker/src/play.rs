//! The driver owns the broker. Only the private pipe can request validation.
use anyhow::{Context, Result, ensure};
use aq_handoff_note::read_private;
use aq_node_service::enrollment_file::write_private;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{path::Path, process::Stdio, time::Duration};
use tokio::{
    io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
    process::{Child, Command},
    time::timeout,
};

pub const ENVIRONMENT: &str = "aq-workstation-godot-live-v1";
const BROKER: &str = include_str!("../play/broker.py");
const PROBE: &[u8] = include_bytes!("../play/probe.gd");
pub const NOTE:&[u8]=b"\nLive game testing is enabled for this trusted Windows project. Use /opt/aq/bin/aq-worker play try (sync edits, restart, run the fixed scenario). Open returned media paths with view_image (Codex) or Read (Claude), inspect events and state, edit and repeat before completion. Use play input '{\"action\":\"ui_accept\",\"ticks\":2}', play events, play logs, play state, play shot, play clip, play perf, play verify, play stop. Clip returns the contact sheet first. No desktop input.\n";

pub fn grant(
    root: &Path,
    m: &aq_session_protocol::LaunchManifest,
    template: &str,
    channel: bool,
) -> Result<Option<Value>> {
    if m.harness.environment.id.as_str() != ENVIRONMENT {
        return Ok(None);
    }
    let mut policy: Value =
        serde_json::from_slice(&read_private(&root.join("workstation.json"), 65536)?)?;
    let session = json!(m.bindings.session);
    let harness = m.harness.harness.as_str();
    let expected = json!({
        "harness":harness,
        "cli":m.harness.cli_version,
        "adapter":m.harness.adapter,
        "model":m.model.model
    });
    ensure!(
        channel
            && matches!(harness, "claude" | "codex")
            && session["kind"] == "remote"
            && policy["node"] == session["node_id"]
            && policy["boot"] == session["boot_id"]
            && policy["project"] == json!(m.bindings.project_id)
            && policy["template"] == template
            && policy["environment"] == json!(m.harness.environment)
            && policy["profiles"]
                .as_array()
                .is_some_and(|ps| ps.contains(&expected)),
        "unqualified game environment or project"
    );
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)?
        .as_millis() as u64;
    let until = policy["qualified_until_ms"].as_u64().unwrap_or(0);
    ensure!(
        until > now
            && until - now <= 86_400_000
            && policy["vision"] == true
            && policy["desktop_safe"] == true
            && policy["job_cleanup"] == true
            && policy["protocol"] == 1,
        "game qualification stale or incomplete"
    );
    let steps = policy["steps"].as_array().context("workstation steps")?;
    ensure!(
        steps.len() <= 256
            && steps.iter().any(|s| s["op"] == "assert")
            && steps.last().is_some_and(|s| s["op"] == "shot"),
        "validation requires an assertion and a screenshot"
    );
    ensure!(
        policy["godot_version"]
            .as_str()
            .is_some_and(|v| v.starts_with("4.")),
        "expected Godot 4 version"
    );
    for name in ["godot", "helper", "stage"] {
        let path = Path::new(policy[name].as_str().context("missing workstation path")?);
        ensure!(
            path.starts_with("/mnt/c")
                && path.canonicalize()? == path
                && if name == "stage" {
                    path.is_dir()
                } else {
                    path.is_file()
                },
            "workstation path unavailable: {name}"
        );
    }
    // This pid belongs to the service slot, not the detach-capable pane.
    policy["owner_pid"] = json!(std::process::id());
    policy["session"] = session;
    policy["source"] = json!(m.bindings.source);
    Ok(Some(policy))
}

/// Recheck the operator-pinned executable and interop from the actual caller.
pub async fn probe(policy: &Value) -> Result<()> {
    let helper = policy["helper"].as_str().context("game helper absent")?;
    ensure!(
        Path::new("/usr/bin/python3").is_file() && Path::new("/usr/bin/wslpath").is_file(),
        "game bridge runtime unavailable"
    );
    let bytes = tokio::fs::read(helper).await?;
    ensure!(
        policy["helper_sha256"] == format!("{:x}", Sha256::digest(bytes)),
        "game helper changed"
    );
    let godot = policy["godot"].as_str().context("Godot path")?.to_owned();
    let hash = tokio::task::spawn_blocking(move || -> Result<String> {
        let mut hasher = Sha256::new();
        // Large reads avoid thousands of small DrvFS round trips per probe.
        let mut input = std::io::BufReader::with_capacity(1024 * 1024, std::fs::File::open(godot)?);
        std::io::copy(&mut input, &mut hasher)?;
        Ok(format!("{:x}", hasher.finalize()))
    })
    .await??;
    ensure!(policy["godot_sha256"] == hash, "Godot binary changed");
    let output = timeout(
        Duration::from_secs(4),
        Command::new(helper)
            .arg("--probe")
            .env_clear()
            .envs(std::env::vars_os().filter(|(k, _)| k == "WSL_INTEROP" || k == "WSL_DISTRO_NAME"))
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    ensure!(
        output.status.success() && std::str::from_utf8(&output.stdout)?.trim() == "aq-play-2",
        "game helper probe failed"
    );
    Ok(())
}

pub struct Broker(Child);
impl Broker {
    pub async fn launch(
        path: &Path,
        config: &crate::sandbox_driver::DriverConfig,
    ) -> Result<Option<Self>> {
        let Some(mut policy) = config.play.clone() else {
            return Ok(None);
        };
        probe(&policy).await?;
        let dir = path.parent().context("driver directory")?;
        let socket = config
            .docker_local
            .channel_root
            .as_ref()
            .context("channel root")?
            .join(config.owner.attempt_id.to_string())
            .join("play.sock");
        ensure!(
            config.agent_channel
                && config.checkpoint_worker.is_some()
                && policy["session"]["attempt_id"] == json!(config.owner.attempt_id)
                && policy["session"]["boot_id"] == json!(config.owner.boot_id)
                && policy["session"]["node_id"] == json!(config.owner.node_id),
            "wrong game owner"
        );
        policy["socket"] = json!(socket);
        policy["expires_ms"] = json!(
            config.hard_deadline_ms.min(
                policy["qualified_until_ms"]
                    .as_u64()
                    .context("qualification expiry")?
            )
        );
        policy["workspace"] = json!(config.workspace);
        ensure!(
            !dir.join("play.json").try_exists()? && !dir.join("active").try_exists()?,
            "game launch requires fresh ownership"
        );
        write_private(&dir.join("play.json"), &serde_json::to_vec(&policy)?)?;
        write_private(&dir.join("probe.gd"), PROBE)?;
        let mut cmd = Command::new("/usr/bin/python3");
        cmd.env_clear()
            .env("PATH", "/usr/bin:/bin")
            .env("LANG", "C.UTF-8");
        for k in ["WSL_INTEROP", "WSL_DISTRO_NAME"] {
            if let Some(v) = std::env::var_os(k) {
                cmd.env(k, v);
            }
        }
        let mut child = cmd
            .args(["-I", "-c", BROKER])
            .arg(dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()?;
        let mut line = String::new();
        timeout(
            Duration::from_secs(15),
            BufReader::new(child.stdout.as_mut().context("broker pipe")?).read_line(&mut line),
        )
        .await??;
        ensure!(line == "ready\n", "game broker did not qualify");
        Ok(Some(Self(child)))
    }
    pub async fn drain(&mut self) -> Result<()> {
        self.0
            .stdin
            .as_mut()
            .context("driver pipe")?
            .write_all(b"drain\n")
            .await?;
        let mut line = String::new();
        timeout(
            Duration::from_secs(12),
            BufReader::new(self.0.stdout.as_mut().context("broker pipe")?).read_line(&mut line),
        )
        .await??;
        ensure!(line == "drained\n", "unproven live game stop");
        Ok(())
    }
    pub async fn validate(mut self, dir: &Path) -> Result<()> {
        let mut pipe = self.0.stdin.take().context("broker stdin")?;
        pipe.write_all(b"validate\n").await?;
        ensure!(
            timeout(Duration::from_secs(95), self.0.wait())
                .await??
                .success()
                && !dir.join("cancel").try_exists()?
                && valid(dir)?,
            "game validation or stop failed"
        );
        present(dir).await
    }
}

/// Optional final image hand-in. AQ owns the scoped credentials and storage policy.
async fn present(dir: &Path) -> Result<()> {
    let grant: Value = serde_json::from_slice(&read_private(&dir.join("play.json"), 1 << 20)?)?;
    let Some(requirement) = grant.get("image_requirement") else {
        return Ok(());
    };
    let socket = Path::new(grant["socket"].as_str().context("play socket")?)
        .with_file_name(aq_agent_channel::SOCKET_NAME);
    let proof: Value =
        serde_json::from_slice(&read_private(&dir.join("validated.json"), 8 << 20)?)?;
    let index = proof["media"]
        .as_array()
        .context("game captures")?
        .len()
        .checked_sub(1)
        .context("no image")?;
    let png = read_private(&dir.join(format!("final-{index}.png")), 32 << 20)?;
    ensure!(
        proof["media"][index] == format!("{:x}", Sha256::digest(&png[..])),
        "capture mismatch"
    );
    let body = presentation_command(requirement, &proof, &png);
    let response = reqwest::Client::builder()
        .unix_socket(socket)
        .no_proxy()
        .redirect(reqwest::redirect::Policy::none())
        .timeout(Duration::from_secs(15))
        .build()?
        .post("http://aq/api/v1/commands/result.present")
        .header("X-AQ-Request", "1")
        .json(&body)
        .send()
        .await?;
    ensure!(response.status().is_success(), "game presentation refused");
    let receipt: Value = response.json().await?;
    ensure!(
        accepted_image(&receipt, &grant["session"]["attempt_id"]),
        "invalid game presentation receipt"
    );
    write_private(
        &dir.join("presentation.json"),
        &serde_json::to_vec(&receipt)?,
    )?;
    write_private(&dir.join("presented"), b"accepted")
}

fn accepted_image(receipt: &Value, attempt: &Value) -> bool {
    receipt["api_version"] == 1
        && attempt.is_string()
        && receipt["attempt_id"] == *attempt
        && receipt["media_count"]
            .as_u64()
            .is_some_and(|count| count > 0)
        && receipt["artifact_ids"].as_array().is_some_and(|ids| {
            ids.len() == 1
                && ids[0]
                    .as_str()
                    .is_some_and(|s| uuid::Uuid::parse_str(s).is_ok_and(|id| !id.is_nil()))
        })
}

fn presentation_command(requirement: &Value, proof: &Value, png: &[u8]) -> Value {
    use base64::Engine;
    json!({"params":{
        "headline":"Godot validation",
        "summary":format!("Validated source snapshot {}",proof["snapshot"].as_str().unwrap_or_default()),
        "files":[{"requirement_id":requirement,"filename":"game.png",
          "data_base64":base64::engine::general_purpose::STANDARD.encode(png)}]
    }})
}

fn valid(dir: &Path) -> Result<bool> {
    let proof: Value =
        serde_json::from_slice(&read_private(&dir.join("validated.json"), 8 << 20)?)?;
    let grant = read_private(&dir.join("play.json"), 1 << 20)?;
    let last: Value = serde_json::from_slice(&read_private(&dir.join("last-stop"), 4096)?)?;
    let Some(media) = proof["media"].as_array() else {
        return Ok(false);
    };
    ensure!(
        !media.is_empty() && media.len() <= 32,
        "game validation evidence count"
    );
    for (i, sha) in media.iter().enumerate() {
        let data = read_private(&dir.join(format!("final-{i}.png")), 32 << 20)?;
        ensure!(
            sha == &format!("{:x}", Sha256::digest(&data[..])),
            "game evidence changed"
        );
    }
    // Reconciliation must still have the final Win32 job's empty receipt.
    // A matching snapshot and last-stop pointer alone cannot replace it.
    let run = proof["run"].as_str().context("validation run")?;
    ensure!(
        run.len() == 32 && run.bytes().all(|b| b.is_ascii_hexdigit()),
        "invalid validation run"
    );
    let job: Vec<String> =
        serde_json::from_slice(&read_private(&dir.join(format!("job-{run}")), 4096)?)?;
    Ok(job.len() == 5
        && job[..3].iter().all(|n| n.parse::<u32>().is_ok())
        && job[0] != "0"
        && job[3] == "empty"
        && matches!(
            (job[4].as_str(), last["exit"].as_i64()),
            ("72", Some(1)) | ("0", Some(0))
        )
        && !dir.join("active").try_exists()?
        && proof["grant"] == format!("{:x}", Sha256::digest(&grant[..]))
        && proof["report"]["ok"] == true
        && proof["run"] == last["run"]
        && proof["snapshot"] == last["snapshot"]
        && proof["run"].is_string()
        && proof["snapshot"].is_string())
}

pub fn exit_success(path: &Path) -> Option<bool> {
    let result = aq_handoff_note::driver_exit_success(path)?;
    if !result {
        return Some(false);
    }
    let dir = path.parent()?;
    if dir.join("play.json").try_exists().ok()? {
        let policy: Value =
            serde_json::from_slice(&read_private(&dir.join("play.json"), 1 << 20).ok()?).ok()?;
        if policy.get("image_requirement").is_some() && !dir.join("presented").try_exists().ok()? {
            return None;
        }
        return valid(dir).ok();
    }
    if dir.join("driver.json").try_exists().ok()? {
        let cfg: Value =
            serde_json::from_slice(&read_private(&dir.join("driver.json"), 1 << 20).ok()?).ok()?;
        if !cfg["play"].is_null() {
            return None;
        }
    }
    Some(true)
}

/// Do not acknowledge stop when the helper died without proving an empty job.
pub async fn revoke(dir: &Path) -> Result<()> {
    if !dir.join("play.json").try_exists()? {
        return Ok(());
    }
    if !dir.join("cancel").try_exists()? {
        write_private(&dir.join("cancel"), b"stop")?;
    }
    for _ in 0..80 {
        if std::fs::File::open(dir.join("play.json"))?
            .try_lock()
            .is_ok()
            && !dir.join("active").try_exists()?
        {
            return Ok(());
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    anyhow::bail!("Windows writer stop unproven; preserve attempt")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn recovery_checks_game_proof_and_writer_quiescence() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        let exit = dir.join("exit.json");
        write_private(&exit, br#"{"success":true}"#)?;
        assert_eq!(exit_success(&exit), Some(true));
        write_private(&dir.join("driver.json"), br#"{"play":{}}"#)?;
        assert_ne!(exit_success(&exit), Some(true));
        let grant = br#"{"image_requirement":"gate"}"#;
        write_private(&dir.join("play.json"), grant)?;
        write_private(&dir.join("presented"), b"accepted")?;
        assert_ne!(exit_success(&exit), Some(true));
        let run = "0123456789abcdef0123456789abcdef";
        let proof = json!({"run":run,"snapshot":"s","report":{"ok":true},
            "media":[format!("{:x}",Sha256::digest(b"image"))],
            "grant":format!("{:x}",Sha256::digest(grant))});
        write_private(&dir.join("validated.json"), &serde_json::to_vec(&proof)?)?;
        let last = json!({"run":run,"snapshot":"s","exit":1});
        write_private(&dir.join("last-stop"), &serde_json::to_vec(&last)?)?;
        write_private(&dir.join("final-0.png"), b"image")?;
        assert_ne!(exit_success(&exit), Some(true));
        let job = dir.join(format!("job-{run}"));
        write_private(&job, br#"["1","2","3","empty","73"]"#)?;
        assert_ne!(exit_success(&exit), Some(true));
        write_private(&job, br#"["1","2","3","empty","72"]"#)?;
        assert_eq!(exit_success(&exit), Some(true));
        write_private(&dir.join("active"), b"unknown")?;
        assert_ne!(exit_success(&exit), Some(true));
        std::fs::remove_file(dir.join("active"))?;
        std::fs::remove_file(dir.join("presented"))?;
        assert_ne!(exit_success(&exit), Some(true));
        write_private(&dir.join("presented"), b"accepted")?;
        write_private(&dir.join("final-0.png"), b"corrupt")?;
        assert_ne!(exit_success(&exit), Some(true));
        Ok(())
    }

    #[tokio::test]
    #[ignore = "requires an isolated successful sandbox-harness gate fixture"]
    async fn replay_completed_game_with_missing_and_stale_windows_proof() -> Result<()> {
        let source = std::path::PathBuf::from(std::env::var("AQ_PLAY_TRIAL")?).join("private");
        let proof: Value =
            serde_json::from_slice(&read_private(&source.join("validated.json"), 8 << 20)?)?;
        let run = proof["run"].as_str().context("run")?;
        ensure!(run.len() == 32 && run.bytes().all(|b| b.is_ascii_hexdigit()));
        let missing = format!("job-{run}");
        let tmp = tempfile::tempdir()?;
        let dir = tmp.path();
        for file in [
            "play.json",
            "exit.json",
            "validated.json",
            "presented",
            "last-stop",
            "final-0.png",
        ] {
            write_private(&dir.join(file), &read_private(&source.join(file), 8 << 20)?)?;
        }
        let exit = dir.join("exit.json");
        assert_ne!(exit_success(&exit), Some(true));
        let receipt = read_private(&source.join(&missing), 4096)?;
        write_private(&dir.join(&missing), &receipt)?;
        assert_eq!(exit_success(&exit), Some(true));
        let stop = dir.join("last-stop");
        let saved = read_private(&stop, 4096)?;
        let mut stale: Value = serde_json::from_slice(&saved)?;
        stale["run"] = json!("stale");
        write_private(&stop, &serde_json::to_vec(&stale)?)?;
        assert_ne!(exit_success(&exit), Some(true));
        write_private(&stop, &saved)?;
        revoke(dir).await?;
        // Normal pre-stop also revokes the channel. It must not discard a
        // previously completed validation.
        assert_eq!(exit_success(&exit), Some(true));
        Ok(())
    }

    #[test]
    #[ignore = "requires a validated play fixture and a fresh command output path"]
    fn export_presentation_command() -> Result<()> {
        let dir = std::path::PathBuf::from(std::env::var("AQ_PLAY_TRIAL")?).join("private");
        ensure!(valid(&dir)?);
        let proof: Value =
            serde_json::from_slice(&read_private(&dir.join("validated.json"), 8 << 20)?)?;
        let grant: Value = serde_json::from_slice(&read_private(&dir.join("play.json"), 1 << 20)?)?;
        ensure!(
            proof["media"].as_array().unwrap().len() == 1
                && grant["image_requirement"] == "fixture-png"
        );
        let png = read_private(&dir.join("final-0.png"), 32 << 20)?;
        let command = presentation_command(&grant["image_requirement"], &proof, &png);
        write_private(
            Path::new(&std::env::var("AQ_PLAY_COMMAND")?),
            &serde_json::to_vec(&command)?,
        )
    }

    #[test]
    fn accepts_only_an_image_receipt_for_this_attempt() {
        let id = json!(uuid::Uuid::new_v4());
        let mut ack = json!({"api_version":1,"attempt_id":id,"artifact_ids":[uuid::Uuid::new_v4()],"media_count":1});
        assert!(accepted_image(&ack, &id));
        assert!(!accepted_image(&ack, &json!(uuid::Uuid::new_v4())));
        ack["artifact_ids"] = json!([]);
        assert!(!accepted_image(&ack, &id));
        assert!(!accepted_image(&json!({}), &id));
    }

    #[tokio::test]
    #[ignore = "requires a supervised WSL qualification policy and isolated sandbox driver"]
    async fn private_fixture_grant_and_windows_probe() -> Result<()> {
        // Local test only. No enrolled slot, inventory or production policy is written.
        let root = std::path::PathBuf::from(std::env::var("AQ_PLAY_TRIAL")?).join("private");
        let driver: Value =
            serde_json::from_slice(&read_private(&root.join("driver.json"), 1 << 20)?)?;
        let fixture: Value = serde_json::from_slice(include_bytes!(
            "../../../vendor/aq-admission-0.1.9/artifacts/startup.fixture.json"
        ))?;
        let mut raw = fixture["native_offer"]["offered"]["offer"]["manifest"].clone();
        let bundle = &driver["harness_bundle"];
        let (model, adapter) = match bundle["name"].as_str() {
            Some("claude") => ("claude-opus-5-6", "aq.claude-result-local-adapter"),
            Some("codex") => ("gpt-6.3-astra", "aq.codex-docker-result-local-adapter"),
            _ => anyhow::bail!("unexpected test harness"),
        };
        raw["harness"]["environment"]["id"] = json!(ENVIRONMENT);
        raw["harness"]["harness"] = bundle["name"].clone();
        raw["harness"]["cli_version"] = bundle["version"].clone();
        raw["harness"]["adapter"]["id"] = json!(adapter);
        raw["model"]["model"] = json!(model);
        let m: aq_session_protocol::LaunchManifest = serde_json::from_value(raw)?;
        let template = driver["template"].as_str().context("template")?;
        let session = json!(m.bindings.session);
        let mut policy = driver["play"].clone();
        let until = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_millis() as u64
            + 120_000;
        let attrs = json!({"node":session["node_id"],"boot":session["boot_id"],"project":m.bindings.project_id,"protocol":1,
            "template":template,"environment":m.harness.environment,"profiles":[{"harness":m.harness.harness,"cli":m.harness.cli_version,"model":model,"adapter":m.harness.adapter}],
            "qualified_until_ms":until,"vision":true,"job_cleanup":true,"desktop_safe":true});
        policy
            .as_object_mut()
            .unwrap()
            .extend(attrs.as_object().unwrap().clone());
        let dir = tempfile::tempdir()?;
        write_private(
            &dir.path().join("workstation.json"),
            &serde_json::to_vec(&policy)?,
        )?;
        assert!(grant(dir.path(), &m, template, false).is_err());
        assert!(grant(dir.path(), &m, "other", true).is_err());
        let mut granted = grant(dir.path(), &m, template, true)?.context("missing play grant")?;
        probe(&granted).await?;
        granted["helper_sha256"] = json!("stale");
        assert!(probe(&granted).await.is_err());
        Ok(())
    }

    #[test]
    fn grant_requires_private_operator_opt_in() -> Result<()> {
        let fixture: Value = serde_json::from_slice(include_bytes!(
            "../../../vendor/aq-admission-0.1.9/artifacts/startup.fixture.json"
        ))?;
        let mut m: aq_session_protocol::LaunchManifest = serde_json::from_value(
            fixture["native_offer"]["offered"]["offer"]["manifest"].clone(),
        )?;
        let tmp = tempfile::tempdir()?;
        assert!(grant(tmp.path(), &m, "test", true)?.is_none());
        m.harness.environment.id = aq_session_protocol::Text::new(ENVIRONMENT)?;
        assert!(grant(tmp.path(), &m, "test", true).is_err());
        write_private(&tmp.path().join("workstation.json"), b"{}")?;
        assert!(grant(tmp.path(), &m, "test", true).is_err());
        Ok(())
    }
}
