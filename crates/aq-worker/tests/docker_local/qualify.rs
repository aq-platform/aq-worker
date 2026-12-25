// Self-repair P47: a qualification job's sandbox is set up from the same
// configuration as an attempt's and reports pass or fail with the output tail.
#[cfg(feature = "project_environments")]
mod qualification {
    use super::*;
    use aq_worker::sandbox_driver::{DriverHarness, qualify};

    /// Runs `commands` against the double with the runner exiting `code` and
    /// leaving `log`; the container is kept (its delete fails) to be read.
    async fn run(
        harness: DriverHarness,
        code: i32,
        log: &[u8],
    ) -> (anyhow::Result<(bool, String)>, ScriptedDocker, Value) {
        let docker = ScriptedDocker::new().runner(Runner::ExitsWith(code));
        docker.on_any_start_write("/aq/out/qualify.log", log.to_vec());
        run_in(docker, harness, None).await
    }

    async fn run_in(
        docker: ScriptedDocker,
        harness: DriverHarness,
        limit: Option<Duration>,
    ) -> (anyhow::Result<(bool, String)>, ScriptedDocker, Value) {
        let socket = owned_socket();
        let (cache, scratch) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        docker.script(Rule {
            method: DockerMethod::Delete,
            path_prefix: "/v1.44/containers/".into(),
            effect: Effect::FailBefore(500),
        });
        let work = tempfile::tempdir().unwrap();
        std::fs::write(work.path().join("README.md"), "# scratch\n").unwrap();
        let docker_local = base_config(&socket, &cache, &scratch);
        let mut config = fixture_driver_config(
            docker_local,
            work.path().to_path_buf(),
            std::path::PathBuf::new(),
        );
        config.harness = harness;
        let (_stop, stop) = tokio::sync::watch::channel(false);
        let commands = ["cargo check".to_owned(), "pg_isready".to_owned()];
        let connect = |c| DockerLocalBackend::connect(c, docker.clone());
        let result = bounded(qualify::run(&config, &commands, limit, connect, stop)).await;
        let name = config.owner.deterministic_name();
        let body = docker.container(&name).expect("the container is kept").body;
        (result, docker, body)
    }

    #[tokio::test]
    async fn a_passing_check_reports_its_tail_from_an_attempt_shaped_sandbox() {
        let (result, docker, body) = run(DriverHarness::Codex, 0, b"$ cargo check\nok\n").await;
        assert_eq!(result.unwrap(), (true, "$ cargo check\nok\n".to_owned()));
        let host = &body["HostConfig"];
        assert_eq!(host["NetworkMode"], "bridge", "{body}");
        assert_eq!(host["Memory"], LIMITS.memory_bytes);
        assert_eq!(host["PidsLimit"], LIMITS.pids);
        let cmd = body["Cmd"].to_string();
        assert!(cmd.contains("/aq/in/qualify/*.sh") && cmd.contains("cd /aq/work"), "{cmd}");
        let puts = docker.requests().into_iter().filter(|(m, _)| *m == DockerMethod::Put);
        assert!(puts.count() >= 2, "inputs and workspace are uploaded");
    }

    #[tokio::test]
    async fn a_failing_check_reports_failure_with_the_attempts_network_mode() {
        let (result, _, body) = run(DriverHarness::Antigravity, 3, b"$ pg_isready\nno\n").await;
        assert_eq!(result.unwrap(), (false, "$ pg_isready\nno\n".to_owned()));
        // Antigravity attempts run on loopback only; so does their qualification.
        assert_eq!(body["HostConfig"]["NetworkMode"], "none", "{body}");
    }

    /// R16: commands that never end are stopped at the job's limit, and the
    /// answer is a failure with what they wrote and why they were stopped.
    #[tokio::test]
    async fn a_check_still_running_at_its_limit_is_stopped_and_reported_as_a_failure() {
        let docker = ScriptedDocker::new().runner(Runner::StaysRunning);
        docker.on_any_start_write("/aq/out/qualify.out", b"$ sleep infinity\n".to_vec());
        let limit = Some(Duration::from_millis(1));
        let (result, docker, _) = run_in(docker, DriverHarness::Codex, limit).await;
        let (passed, output) = result.unwrap();
        assert!(!passed);
        assert_eq!(
            output,
            "$ sleep infinity\naq-worker: the check was stopped after 0 s (node_check_limit_secs)\n"
        );
        let stops = docker.requests().into_iter().filter(|(m, path)| {
            *m == DockerMethod::Post && (path.contains("/stop") || path.contains("/kill"))
        });
        assert!(stops.count() >= 1, "the sandbox is stopped");
    }
}
