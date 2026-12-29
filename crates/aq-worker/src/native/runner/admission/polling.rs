use super::*;

impl Admission {
    pub(super) async fn dispatch<E: NativeExecutor>(
        self,
        executor: &mut E,
        pause: Option<Pause>,
    ) -> Result<RunDisposition> {
        let mut shutdown = self.shutdown.clone();
        let (first, interval) = aq_node_service::polling::staggered(IDLE_POLL_INTERVAL);
        let mut pause = pause;
        if pause.is_some() {
            tokio::time::sleep(first).await;
        }
        let mut races = 0;
        let mut previous_task = None;
        loop {
            let found = if let Some((pause, hold)) = pause.as_mut() {
                match poll_until_offer(
                    |offers| self.poll_once(offers),
                    interval,
                    *hold,
                    &mut shutdown,
                    pause,
                )
                .await?
                {
                    PollLoop::Offer(found) => found,
                    PollLoop::Paused => return Ok(RunDisposition::PollingPaused),
                    PollLoop::Shutdown => return Ok(RunDisposition::ShutdownBeforeAdmission),
                }
            } else {
                match self.poll_once(true).await? {
                    Some(found) => found,
                    None if *shutdown.borrow() => {
                        return Ok(RunDisposition::ShutdownBeforeAdmission);
                    }
                    None => return Ok(RunDisposition::NoOffer),
                }
            };
            let attempt = found.0.offer.offered.offer.binding.attempt_id;
            let task = Some(found.0.offer.offered.lifecycle_binding.task_id);
            if task != previous_task {
                races = 0;
            }
            previous_task = task;
            match self.execute(executor, found).await {
                Err(error)
                    if error
                        .downcast_ref::<aq_node_service::native_transport::AdmissionRace>()
                        .is_some() =>
                {
                    // execute has returned, dropping the offer's InFlight before renewal.
                    self.pipeline
                        .release_admission_race(attempt, self.git.clone())
                        .await?;
                    #[cfg(feature = "provider_records")]
                    if let Some(
                        super::super::codex::ExecutorConfig::ClaudeDockerLocalResultLocal {
                            settings,
                            ..
                        },
                    ) = &self.config.executor
                    {
                        settings.host.docker_local.harness_bundles.release(attempt);
                    }
                    races += 1;
                    if races >= self.config.admission_race_limit {
                        return Err(
                            error.context(aq_node_service::AdmissionRaceExhausted { attempt })
                        );
                    }
                    self.client.decline_admission_race(attempt).await?;
                    let _gate = self.pipeline.inventory.gate.lock().await;
                    node_inventory(
                        &self.pipeline,
                        &self.producer,
                        self.config.inventory_ttl_ms,
                        u64::MAX,
                    )
                    .await?;
                }
                result => return result,
            }
        }
    }
    async fn poll_once(&self, offers: bool) -> Result<Option<Found>> {
        if let Some(h) = &self.heartbeat {
            h.check()?;
        }
        // A `worker.capabilities.refresh` order: reprobe now and send a new inventory, the
        // commit the server waits for, instead of reusing the recent ones.
        let refresh = self.config.capabilities_refresh_order();
        let deferral = self.backend_deferral(refresh.is_some()).await;
        let offers = offers && deferral.is_none();
        let inventory = &self.pipeline.inventory;
        let inventory_guard = inventory.gate.lock().await;
        let need = match refresh {
            Some(_) => u64::MAX,
            None => inventory.poll_need(self.config.inventory_ttl_ms),
        };
        let sequence = node_inventory(
            &self.pipeline,
            &self.producer,
            self.config.inventory_ttl_ms,
            need,
        )
        .await?;
        if let Some(order) = &refresh {
            (self.config).acknowledge_capabilities_refresh(order, deferral.as_ref());
        }
        if !offers || *self.shutdown.borrow() {
            return Ok(None);
        }
        let available = self.pipeline.available().await?;
        let mut page = self
            .client
            .poll(&Poll {
                schema_version: 1,
                operation_id: Uuid::new_v4(),
                identity: self.identity.clone(),
                inventory_sequence: sequence,
                available: Resources {
                    slots: available.slots,
                    memory_bytes: available.memory_bytes,
                    cpu_millis: available.cpu_millis,
                    disk_bytes: available.disk_bytes,
                },
                limit: 1,
                after_offer: None,
            })
            .await?;
        inventory.record_poll(crate::native::http::boot_ns()?);
        ensure!(
            page.page.offers.len() <= 1 && page.page.offers.len() == page.offer_deadlines_ns.len(),
            "native poll cardinality"
        );
        let found = page.page.offers.pop().zip(page.offer_deadlines_ns.pop());
        // From here a renewal of the node's report waits for this slot (see `poll_need`).
        let found = found.map(|(offer, deadline)| {
            let git_author = page.git_authors.pop().flatten();
            let workspace_required = page.workspace_required.pop().unwrap_or(false);
            (
                aq_worker_protocol::git_author::AttemptOffer { offer, git_author },
                workspace_required,
                deadline,
                inventory.flight(),
            )
        });
        drop(inventory_guard);
        if let Some((offer, ..)) = &found
            && !self.checkpoint_worker_ready(&offer.offer).await
        {
            // Keep polling in this generation so the refusal stays visible to the slot status.
            return Ok(None);
        }
        Ok(found)
    }

    async fn checkpoint_worker_ready(&self, offer: &aq_admission::startup::NativeOffer) -> bool {
        use crate::backend::docker_local::CheckpointWorkerError;
        let offered = &offer.offered.offer;
        let Err(error) = self.config.check_checkpoint_worker(&offered.manifest).await else {
            return true;
        };
        let code = if offered.manifest.harness.environment.id.as_str() == crate::play::ENVIRONMENT {
            "workstation_play_unqualified".to_string()
        } else {
            error
                .downcast_ref::<CheckpointWorkerError>()
                .unwrap_or(&CheckpointWorkerError::Probe)
                .to_string()
        };
        tracing::error!(attempt_id = %offered.binding.attempt_id, reason = %code, "{error:#}");
        let wait = aq_machine_load::AdmissionDeferral::new(code, None);
        aq_node_service::layout::report_admission_wait(&self.config.state_dir, Some(wait));
        false
    }
    pub(super) async fn backend_ready(&self) -> bool {
        self.backend_deferral(false).await.is_none()
    }
    async fn backend_deferral(&self, refresh: bool) -> Option<aq_machine_load::AdmissionDeferral> {
        let checked = self.config.check_backend_admission_refreshing(refresh);
        let deferral = checked.await.err();
        aq_node_service::layout::report_admission_wait(&self.config.state_dir, deferral.clone());
        deferral
    }
}
