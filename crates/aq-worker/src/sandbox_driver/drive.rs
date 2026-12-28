use super::completion::{COPY_BACK_BOUND, NOTIFY_GRACE, TurnWatch, Wait, WaitJournal};
use super::*;
pub(super) struct Drive<'a, T: DockerTransport> {
    pub(super) backend: &'a mut DockerLocalBackend<T>,
    pub(super) config: &'a DriverConfig,
    pub(super) sandbox: &'a SandboxIdentity,
    pub(super) container_id: &'a str,
    pub(super) login: &'a Login,
    pub(super) handoff: &'a Path,
    pub(super) runner_may_have_started: bool,
    pub(super) workspace_budget: u64,
    pub(super) cache: Option<&'a aq_sandbox_archive::build_cache::Opened>,
    pub(super) ended_stream: Option<Vec<u8>>,
}
pub(super) struct Signals {
    pub(super) hup: tokio::signal::unix::Signal,
    pub(super) term: tokio::signal::unix::Signal,
}
struct Ended {
    exit: RunnerExit,
    stream: Vec<u8>,
    handoff: Option<aq_handoff_note::Stop>,
}
impl<T: DockerTransport> Drive<'_, T> {
    pub(super) async fn run<A, AF, S>(
        &mut self,
        prompt: &[u8],
        terminal: A,
        signals: &mut Signals,
    ) -> Result<Drove>
    where
        A: FnOnce(PathBuf, String) -> AF,
        AF: std::future::Future<Output = Result<(S, Pane)>>,
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static,
    {
        let original =
            projects::LaunchTrees::collect(&self.config.workspace, self.workspace_budget)?;
        let login = self.login;
        self.stage(prompt, &original).await?;
        // The sandbox's terminal on this pane, from here until the sandbox stops.
        let id = &self.sandbox.backend_id;
        let attach = format!(
            "{}/containers/{id}/attach?stream=1&stdin=1&stdout=1&stderr=1",
            crate::backend::docker_local::API_VERSION
        );
        let (stream, pane) = terminal(self.config.docker_local.socket.clone(), attach)
            .await
            .context("sandbox terminal attach")?;
<<<<<<< HEAD
        let gate = self.config.suspension_gate()?;
        let relay = match gate {
=======
        let mut relay = match self.config.parking_gate()? {
>>>>>>> refs/remotes/central/main
            Some(gate) => {
                pane::Relay::start_with_admission(stream, pane, login.redact.clone(), move || {
                    gate.admit_input(uuid::Uuid::new_v4())
                })
            }
            None => pane::Relay::start(stream, pane, login.redact.clone()),
        };
<<<<<<< HEAD
        let ended = self.wait_for_end(signals).await?;
        let pane_leak = relay.finish().await;
        ensure!(
            !self.config.parking_input_closed()?,
            "source copy-back owned by suspension"
        );
        self.copy_back(ended, &secrets, pane_leak).await
=======
        let ended = relay.guard(self.wait_for_end(signals)).await;
        // Errors (including a missing notify) must close the attach too. Dropping
        // JoinHandles would detach the relay and leave its pane writer alive.
        let pane_leak = relay.finish().await;
        let ended = ended?;
        self.ended_stream = Some(ended.stream.clone());
        self.config.wait_for_parking().await?;
        let mut latest = Vec::new();
        if self.config.harness == DriverHarness::Antigravity && agy_login::is_login(&login.token) {
            let bytes = self
                .backend
                .read_file(self.sandbox, agy_login::FILE)
                .await?;
            latest = agy_login::Login::parse(&Zeroizing::new(bytes))?.secrets();
        }
        let redactions = [login.redact.as_slice(), &latest].concat();
        let tokens: Vec<Vec<u8>> = redactions.iter().map(|t| t.to_vec()).collect();
        self.copy_back(ended, tokens, pane_leak, &redactions, original)
            .await
>>>>>>> refs/remotes/central/main
    }
    pub(super) async fn preserve(
        &mut self,
        error: anyhow::Error,
        config_path: &Path,
    ) -> Result<i32> {
        // Keep the disk: stop (killing stray processes) and preserve, never destroy unretained work.
        let stopped = self.backend.stop_or_kill(self.sandbox).await;
        say!(
            "aq-sandbox-harness: preserved sandbox {} after error: {error:#} (stop confirmed: {})",
            self.sandbox.backend_id,
            stopped.is_confirmed()
        );
        let retained_final = self.retain_ended_stream(config_path);
        if self.runner_may_have_started {
            save_conversation(self.backend, self.config, self.sandbox, &self.login.token).await;
        } else if let Err(error) = staging::record(
            &self.config.workspace,
            self.sandbox,
            self.container_id,
            staging::Phase::PrepareFailed,
        ) {
            tracing::warn!(%error, "sandbox preparation failure receipt unavailable");
        }
        let backend_unavailable = matches!(
            error.downcast_ref::<BackendError>(),
            Some(BackendError::Unavailable(_) | BackendError::Uncertain(_))
        );
        if error.is::<completion::WaitExceeded>()
            || (backend_unavailable && !self.runner_may_have_started)
        {
            aq_handoff_note::write_platform_failure(config_path);
        } else {
            write_exit(config_path, false);
        }
        // The marker precedes the claim: the node never destroys a preserved sandbox.
        let Some(mut claim) = preserved_claim(&error, &self.sandbox.backend_id, config_path) else {
            say!(
                "aq-sandbox-harness: no claim (incomplete copy-back or no preserved marker); salvage copies the preserved sandbox again"
            );
            return Ok(5);
        };
        if let Some(final_msg) = retained_final {
            claim = format!("{claim}\n\nFinal message:\n{final_msg}");
        }
        let claimed = if error.is::<completion::WaitExceeded>() {
            submit_claim_now(self.config.result_dir.as_deref(), claim)
        } else {
            submit_claim(self.config, claim)
        };
        Ok(claimed.exit_code(3))
    }
    fn retain_ended_stream(&mut self, config_path: &Path) -> Option<String> {
        let stream = self.ended_stream.take()?;
        if self
            .login
            .redact
            .iter()
            .any(|t| aq_handoff_note::holds_secret(&stream, t))
        {
            return None;
        }
        aq_handoff_note::write_transcript(
            config_path,
            self.config.harness.transcript_file(),
            &stream,
        );
        final_message::post_from_stream(
            self.config.agent_channel,
            &self.config.docker_local.channel_root,
            self.config.owner.attempt_id,
            &stream,
        );
        let text = aq_handoff_note::final_text(&stream)?;
        if let Some(dir) = config_path.parent() {
            let _ = std::fs::write(dir.join("final-message.txt"), text.as_bytes());
        }
        Some(text)
    }
    async fn stage(&mut self, prompt: &[u8], original: &projects::LaunchTrees) -> Result<()> {
        self.backend
            .put_archive(
                self.sandbox,
                tree_archive("aq/in", &input_entries(self.config, prompt)?)?,
            )
            .await
            .context("sandbox launch input upload")?;
        let image = self
            .config
            .docker_local
            .template_image(&self.config.template);
        let daemon = (self.config.docker_local.socket.as_path(), image);
        let archive = aq_sandbox_archive::build_cache::work_spool(
            self.cache,
            &original.upload_home(),
            daemon,
        )
        .await
        .context("prepare sandbox workspace archive")?;
        self.backend
            .put_workspace(self.sandbox, archive)
            .await
            .context("sandbox workspace upload")?;
        for tree in &original.siblings {
            let target = &tree.target;
            self.backend
                .put_workspace(
                    self.sandbox,
                    aq_sandbox_archive::tar::spool::archive(
                        target.trim_start_matches('/'),
                        &original.upload_sibling(tree),
                        &|_| 0,
                    )?,
                )
                .await
                .context("sandbox related project upload")?;
        }
        self.backend
            .deliver_private_material(
                self.sandbox,
                PrivateMaterial::new(self.login.token.to_vec()),
            )
            .await
            .context("sandbox private material upload")?;
        ensure!(
            now_ms() < self.config.hard_deadline_ms,
            "sandbox preparation reached the attempt deadline"
        );
        self.runner_may_have_started = true;
        self.backend
            .start_runner(self.sandbox)
            .await
            .context("sandbox runner start")?;
        ensure!(
            self.backend.container_id(self.sandbox).await?.as_deref() == Some(self.container_id),
            "sandbox container changed during staging"
        );
        staging::record(
            &self.config.workspace,
            self.sandbox,
            self.container_id,
            staging::Phase::Started,
        )
        .context("record staged sandbox start")?;
        if self.config.postgres {
            self.backend
                .start_task_postgres(self.sandbox)
                .await
                .context("start required task PostgreSQL")?;
        }
        println!("aq-sandbox-harness: runner started");
        Ok(())
    }
    async fn wait_for_end(&mut self, signals: &mut Signals) -> Result<Ended> {
        let config = self.config;
        let sandbox = self.sandbox;
        let backend = &mut self.backend;
        let journal = WaitJournal::new(config);
        journal.record(Wait::Notify, "started")?;
        let mut turns = TurnWatch::default();
        let mut resized =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::window_change())?;
        // A resize also makes a TUI that started before the attach paint again.
        let mut size = pane::window_size();
        let mut handoff_reason = None;
        let mut gate_recorded = false;
        let (exit, stream) = loop {
            if let Some(size) = size.take() {
                let _ = backend.resize(sandbox, size).await;
            }
            tokio::select! {
                _ = tokio::time::sleep(Duration::from_secs(2)) => {},
                _ = resized.recv() => { size = pane::window_size(); continue; },
                _ = signals.term.recv() => bail!("stop requested"),
                _ = signals.hup.recv() => bail!("pane closed"),
            }
            let mount = (config.docker_local.transcript.as_ref()).zip(config.transcript_bound);
            let over = || mount.and_then(|((directory, _), bound)| bound.exceeded(directory));
            let over = || over().or_else(|| self.cache.and_then(|c| c.exceeded()));
            // Check the exit first so a marker published immediately before exit is visible.
            let exit = backend.runner_exit(sandbox).await.ok();
            if config.postgres && !gate_recorded {
                let status = backend.read_file(sandbox, postgres::GATE_STATUS).await.ok();
                if status.is_some() || exit.is_some() {
                    let version = backend
                        .read_file(sandbox, postgres::VERSION)
                        .await
                        .unwrap_or_default();
                    let outcome = postgres::GateOutcome::observed(
                        status.as_deref().unwrap_or_default(),
                        &version,
                    );
                    let dir = config
                        .token_file
                        .parent()
                        .context("driver gate receipt directory")?;
                    outcome.retain(dir)?;
                    gate_recorded = true;
                }
            }
            if let Some(reason) = read_handoff_marker(self.handoff)
                .map(Into::into)
                .or_else(over)
            {
                handoff_reason = Some(reason);
                // A stopped container still serves get_archive for the copy-back.
                let _ = backend.stop_or_kill(sandbox).await;
                break (RunnerExit::Signalled, Vec::new());
            }
            let turn = backend.read_file(sandbox, STOP_MARKER).await.ok();
            if let Some(stream) = checked_stop_stream(turn.as_deref(), config.harness)? {
                let _ = backend.stop_or_kill(sandbox).await;
                break (exit.unwrap_or(RunnerExit::Exited(0)), stream);
            }
            if let Some(exit) = exit {
                let _ = backend.stop_or_kill(sandbox).await;
                break (exit, Vec::new());
            }
            if matches!(config.harness, DriverHarness::Codex | DriverHarness::Claude)
                && let Some((directory, _)) = &config.docker_local.transcript
            {
                turns.poll_for(directory, config.harness)?;
                if turns.overdue(tokio::time::Instant::now(), NOTIFY_GRACE) {
                    return Err(journal.exceeded(Wait::Notify)?.into());
                }
            }
            if now_ms() >= config.hard_deadline_ms {
                return Err(journal.exceeded(Wait::Notify)?.into());
            }
        };
        journal.record(Wait::Notify, "completed")?;
        Ok(Ended {
            exit,
            stream,
            handoff: handoff_reason,
        })
    }
    async fn copy_back(
        &mut self,
        ended: Ended,
        tokens: Vec<Vec<u8>>,
        pane_leak: bool,
        redact: &[Zeroizing<Vec<u8>>],
        original: projects::LaunchTrees,
    ) -> Result<Drove> {
        let journal = WaitJournal::new(self.config);
        journal.record(Wait::CopyBack, "started")?;
        let deadline = tokio::time::Instant::now() + COPY_BACK_BOUND;
        let transfer = async {
            let container_id = self
                .backend
                .container_id(self.sandbox)
                .await?
                .context("sandbox container absent")?;
            staging::require_started(&self.config.workspace, self.sandbox, &container_id)
                .context("verify staged sandbox start")?;
            let Ended {
                exit,
                stream,
                handoff: handoff_reason,
            } = ended;
            let config = self.config;
            // Below the TUI's last screen, so the driver's own lines do not overwrite it.
            print!("\r\n\x1b[J");
            let rc = match exit {
                RunnerExit::Exited(code) => Some(code),
                RunnerExit::Signalled => None,
            };
            let stderr = self
                .backend
                .read_file(self.sandbox, aq_sandbox_archive::cli_error::STDERR_FILE)
                .await
                .unwrap_or_default();
            // Read-only mounts consume staging space but never come back.
            let max = u64::MAX;
            let entries = self
                .backend
                .stopped_work_tree(self.sandbox, max)
                .await
                .context("workspace copy-back")?;
            // A read-only child mounted below /aq/work comes back with the work
            // volume; it never enters the parent checkout.
            let entries = projects::without_children(&config.workspace, None, entries)?;
            let (backend, sandbox) = (&*self.backend, self.sandbox);
            let siblings = projects::returned_trees(
                &config.workspace,
                projects::after_tree(max, &entries)?,
                |project, limit| async move {
                    Ok(backend
                        .stopped_project_tree(sandbox, project, limit)
                        .await?)
                },
            )
            .await?;
            ensure!(
                self.backend.container_id(self.sandbox).await?.as_deref()
                    == Some(container_id.as_str()),
                "sandbox container changed during copy-back"
            );
            Ok::<_, anyhow::Error>((rc, stream, stderr, entries, siblings, handoff_reason))
        };
        let (rc, stream, stderr, entries, siblings, handoff_reason) =
            match tokio::time::timeout_at(deadline, transfer).await {
                Ok(result) => result?,
                Err(_) => return Err(journal.exceeded(Wait::CopyBack)?.into()),
            };
        let workspace = self.config.workspace.clone();
        let redactions: Vec<Zeroizing<Vec<u8>>> = redact.to_vec();
        let mut copying = tokio::task::spawn_blocking(move || {
            let token_refs: Vec<&[u8]> = tokens.iter().map(Vec::as_slice).collect();
            let secrets =
                aq_sandbox_archive::workspace::secrets_of_trees(token_refs, original.home.iter())?;
            let mut leak =
                aq_sandbox_archive::workspace::try_token_leak(&entries, &stream, &secrets)?;
            for tree in &siblings {
                leak = leak.or(aq_sandbox_archive::workspace::try_token_leak(
                    &tree.entries,
                    &[],
                    &secrets,
                )?);
            }
            leak = leak
                .or(pane_leak.then_some("a login secret appeared in the sandbox terminal output"));
            // Inspect the original stream for leaks before replacing it with a redacted error.
            let stream =
                aq_sandbox_archive::cli_error::failure_stream(&stream, &stderr, rc, &redactions)
                    .unwrap_or_else(|| if leak.is_some() { Vec::new() } else { stream });
            let changed = if leak.is_none() {
                original.copy_back(&workspace, &entries, &siblings)?
            } else {
                Vec::new()
            };
            Ok(Drove {
                rc,
                changed,
                stream,
                leak,
                handoff: handoff_reason.filter(|_| leak.is_none()),
            })
        });
        // A blocking filesystem sync cannot be cancelled safely: record the typed
        // wait at its bound, then join it before claiming or preserving anything.
        let result = match tokio::time::timeout_at(deadline, &mut copying).await {
            Ok(result) => result,
            Err(_) => {
                let recorded = journal.exceeded(Wait::CopyBack);
                let result = copying.await;
                recorded?;
                result
            }
        }
        .context("wait for workspace copy-back")?;
        journal.record(Wait::CopyBack, "completed")?;
        result
    }
}
