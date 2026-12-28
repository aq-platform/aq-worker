//! Self-repair P47, R16: a qualification job's commands (the project's
//! `node_check`) in a sandbox set up as an attempt's is: the same
//! [`DriverConfig`] gives its template, network mode, resources, PostgreSQL
//! and build cache (`sandbox_base`, `create_request`). Only the runner
//! differs: no harness, no login and no agent channel; it runs the commands in
//! `/aq/work` one after another and stops at the first that fails, or when
//! the job's time limit passes.
use super::*;
use crate::backend::DestroyAuthorization;

/// The bytes of output the server keeps, and so the bytes read back.
pub const OUTPUT_BYTES: usize = 4096;
/// Where the runner leaves the tail of the commands' output.
const LOG: &str = "/aq/out/qualify.log";
/// All of the commands' output so far: read when they are stopped at the limit.
const OUT: &str = "/aq/out/qualify.out";

/// Each uploaded command file runs in `/aq/work` with bash, in name order,
/// under the variables an attempt's tools get for the build cache and
/// PostgreSQL; the first failure ends the run with its exit code.
fn script(environment: &[(String, String)]) -> String {
    let mut script = String::from("umask 077\nmkdir -p /aq/out\ncd /aq/work || exit 1\n");
    for (name, value) in environment {
        script.push_str(&format!("export {name}={}\n", shell_quote(value)));
    }
    script.push_str(&format!(
        "( for f in /aq/in/qualify/*.sh; do printf '$ %s\\n' \"$(cat \"$f\")\"; bash \"$f\" || exit $?; done ) > {OUT} 2>&1\n\
         rc=$?\ntail -c {OUTPUT_BYTES} {OUT} > {LOG}\nexit \"$rc\"\n"
    ));
    script
}
fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

/// The sandbox harness an offer's `harness.harness` names, if it runs in one.
pub fn harness(name: &str) -> Option<DriverHarness> {
    serde_json::from_value(serde_json::json!(name)).ok()
}

/// The sandbox configuration of qualification `job` on this node, from the
/// node's docker-local settings, as `prepare` builds an attempt's: the offered
/// environment's template, the job's resources, the network mode of its
/// harness, PostgreSQL and the project's build cache. `Err`: the job cannot
/// run here (an environment the node does not hold), which the caller reports
/// as its failure; the lease keeps a held one while the job runs.
pub fn driver_config(
    settings: &crate::native::runner::ClaudeDockerSettings,
    owner: Ownership,
    job: &aq_environment_builder::qualify::Job,
    workspace: PathBuf,
) -> Result<(DriverConfig, Option<aq_environment_builder::node::Lease>)> {
    let host = &settings.host;
    let mut docker_local = host.docker_local.clone();
    let lease =
        (docker_local.environments).select(&settings.environment, &job.setup.environment)?;
    docker_local.workspace_bind_paths = docker_local.project_bind_paths();
    let template = docker_local.offered_template(&job.setup.environment, &host.template)?;
    let harness = harness(&job.harness).context("harness not supported here")?;
    let r = job.setup.resources;
    let mut build_cache = (host.build_cache.as_ref())
        .and_then(|c| c.slot(job.project_id, job.job_id, template.as_str()));
    if let (Some(cache), Some(held)) = (
        &mut build_cache,
        docker_local.environments.get(&job.setup.environment),
    ) {
        cache.warm_from_environment(held.warm);
    }
    let config = DriverConfig {
        docker_local,
        template,
        owner,
        // A label on the sandbox: DockerLocal never stops a sandbox for it.
        hard_deadline_ms: now_ms().saturating_add(7 * 24 * 3600 * 1000),
        resources: ResourceLimits {
            cpu_millis: u32::try_from(r.cpu_millis)?,
            memory_bytes: r.memory_bytes,
            pids: r.process_limit,
            disk_bytes: None,
        },
        workspace,
        token_file: PathBuf::new(),
        executable: String::new(),
        arguments: Vec::new(),
        environment: BTreeMap::new(),
        settings_json: String::new(),
        result_dir: None,
        max_workspace_bytes: host.max_workspace_bytes,
        agent_channel: false,
        postgres: job.setup.postgres,
        read_only_git: false,
        conversation_outbox: None,
        transcript_bound: None,
        harness,
        codex_runtime_bundle: None,
        build_cache,
        play: None,
        checkpoint_worker: None,
        #[cfg(feature = "provider_records")]
        harness_bundle: None,
        ollama: None,
    };
    Ok((config, lease))
}

/// Runs `commands` in a sandbox of `config` and answers whether they passed
/// and the tail of their output. Commands still running after `limit` are
/// stopped and answered as a failure that says so. An error means the sandbox
/// could not be set up or read here, or the node is stopping.
pub async fn run<T, C, F>(
    config: &DriverConfig,
    commands: &[String],
    limit: Option<Duration>,
    connect: C,
    mut stop: tokio::sync::watch::Receiver<bool>,
) -> Result<(bool, String)>
where
    T: DockerTransport,
    C: FnOnce(DockerLocalConfig) -> F,
    F: std::future::Future<Output = std::result::Result<DockerLocalBackend<T>, BackendError>>,
{
    ensure!(!commands.is_empty(), "a qualification job has commands");
    let (mut docker, budget) = config.sandbox_base()?;
    let mut environment: Vec<(String, String)> = Vec::new();
    for (name, target) in config.build_cache.iter().flat_map(|c| c.environment()) {
        environment.push((name.into(), target.into()));
    }
    if config.postgres {
        environment.extend(postgres::ENV.map(|(k, v)| (k.into(), v.into())));
    }
    let runner = aq_sandbox_archive::oom::protect(&script(&environment));
    let (request, cache) = config.create_request(&mut docker, runner);
    let mut backend = connect(docker).await.context("connect sandbox daemon")?;
    remove_leftovers(&mut backend, &config.owner).await?;
    let sandbox = match backend.create(&request).await {
        Ok(s) => s,
        Err(MISSING_TEMPLATE) => {
            (backend.pull_template(&config.template).await).context("pull sandbox template")?;
            backend.create(&request).await.context("create sandbox")?
        }
        Err(e) => return Err(e).context("create sandbox"),
    };
    let ran = async {
        let mut entries = vec![TreeEntry::Dir {
            path: "qualify".into(),
            mode: 0o700,
        }];
        for (i, command) in commands.iter().enumerate() {
            entries.push(TreeEntry::File {
                path: format!("qualify/{i:02}.sh"),
                mode: 0o600,
                data: format!("{command}\n").into_bytes(),
            });
        }
        let inputs = tree_archive("aq/in", &entries)?;
        backend
            .put_archive(&sandbox, inputs)
            .await
            .context("qualification input upload")?;
        let original = projects::LaunchTrees::collect(&config.workspace, budget)?;
        let image = config.docker_local.template_image(&config.template);
        let daemon = (config.docker_local.socket.as_path(), image);
        let archive = aq_sandbox_archive::build_cache::work_spool(
            cache.as_ref(),
            &original.upload_home(),
            daemon,
        )
        .await
        .context("prepare sandbox workspace archive")?;
        backend
            .put_workspace(&sandbox, archive)
            .await
            .context("sandbox workspace upload")?;
        for tree in &original.siblings {
            let archive = aq_sandbox_archive::tar::spool::archive(
                tree.target.trim_start_matches('/'),
                &original.upload_sibling(tree),
                &|_| 0,
            )?;
            backend
                .put_workspace(&sandbox, archive)
                .await
                .context("qualification related project upload")?;
        }
        backend
            .start_runner(&sandbox)
            .await
            .context("sandbox runner start")?;
        if config.postgres {
            (backend.start_task_postgres(&sandbox).await).context("start task PostgreSQL")?;
        }
        let deadline = limit.map(|limit| tokio::time::Instant::now() + limit);
        let exit = loop {
            if let Ok(exit) = backend.runner_exit(&sandbox).await {
                break Some(exit);
            }
            let limit_passed = async {
                match deadline {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => {}
                _ = limit_passed => break None,
                _ = stop.wait_for(|v| *v) => bail!("the node is stopping"),
            }
        };
        let Some(exit) = exit else {
            // Stopped at the limit: what the commands wrote so far, then why.
            let out = backend.read_file(&sandbox, OUT).await.unwrap_or_default();
            let out = &out[out.len().saturating_sub(OUTPUT_BYTES)..];
            let mut log = String::from_utf8_lossy(out).into_owned();
            if !log.is_empty() && !log.ends_with('\n') {
                log.push('\n');
            }
            log.push_str(&format!(
                "aq-worker: the check was stopped after {} s (node_check_limit_secs)\n",
                limit.unwrap_or_default().as_secs()
            ));
            return Ok((false, log));
        };
        let log = backend.read_file(&sandbox, LOG).await.unwrap_or_default();
        let log = String::from_utf8_lossy(&log).into_owned();
        Ok::<_, anyhow::Error>((matches!(exit, RunnerExit::Exited(0)), log))
    }
    .await;
    let _ = backend.stop(&sandbox).await;
    release(&mut backend, &sandbox).await;
    ran
}

/// A sandbox of this job left by a node that was stopped while it ran: it
/// holds no work, so it is stopped and removed before the job runs again.
async fn remove_leftovers<T: DockerTransport>(
    backend: &mut DockerLocalBackend<T>,
    owner: &Ownership,
) -> Result<()> {
    for entry in backend.list_owned(owner.node_id).await? {
        if entry.sandbox.owner.attempt_id == owner.attempt_id {
            ensure!(
                backend.stop(&entry.sandbox).await.is_confirmed(),
                "leftover qualification sandbox {} stop unconfirmed",
                entry.sandbox.backend_id
            );
            release(backend, &entry.sandbox).await;
        }
    }
    Ok(())
}

async fn release<T: DockerTransport>(
    backend: &mut DockerLocalBackend<T>,
    sandbox: &SandboxIdentity,
) {
    let reason = format!("qualification-ended:{}", sandbox.owner.attempt_id);
    let destroyed = match DestroyAuthorization::operator_released(sandbox.clone(), reason) {
        Ok(release) => backend.destroy(sandbox, &release).await.is_confirmed(),
        Err(_) => false,
    };
    if !destroyed {
        tracing::warn!(sandbox = %sandbox.backend_id, "qualification sandbox not removed");
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_runner_exports_quoted_variables_and_keeps_the_tail() {
        let script = script(&[("A".into(), "it's".into())]);
        assert!(script.contains("export A='it'\\''s'\n"), "{script}");
        assert!(script.contains("tail -c 4096 /aq/out/qualify.out > /aq/out/qualify.log"));
        assert!(script.contains("cd /aq/work || exit 1"));
    }
}
