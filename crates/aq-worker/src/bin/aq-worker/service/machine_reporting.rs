use super::*;
use tokio::task::JoinHandle;

pub(super) fn machine_reporter(
    layout: &Layout,
    samples: watch::Sender<Option<aq_machine_load::MachineReport>>,
    mut stop: watch::Receiver<bool>,
) -> Option<JoinHandle<()>> {
    // Sample shared resources once; each enrolled node authenticates its own report.
    let layout = layout.clone();
    aq_machine_load::sampler_from_file(&layout.machine_json(), layout.state_root.clone()).map(
        |(sampler, interval)| {
            tokio::spawn(aq_machine_load::report_loop(
                sampler,
                interval,
                move |mut report| {
                    // Any slot's deferral is the machine's: they share its disk and daemon.
                    report.sandbox_admission = layout
                        .admission_deferral()
                        .or_else(aq_node_service::transport_health::deferral);
                    samples.send_replace(Some(report));
                    std::future::ready(Ok(()))
                },
                async move {
                    while !*stop.borrow() {
                        if stop.changed().await.is_err() {
                            break;
                        }
                    }
                },
            ))
        },
    )
}

pub(super) async fn report_node(
    node: Uuid,
    primary: bool,
    layout: Layout,
    storage: disk::Reporting,
    session: Arc<NodeSession>,
    link: Arc<ServerLink>,
    mut samples: watch::Receiver<Option<aq_machine_load::MachineReport>>,
) {
    let disk::Reporting { config, policy } = storage;
    let mut legacy_until = None;
    let mut legacy_recovery_until = None;
    let mut startup = true;
    while samples.changed().await.is_ok() {
        let Some(mut report) = samples.borrow_and_update().clone() else {
            continue;
        };
        report.disk_capacity =
            disk::observe(&layout, node, config.as_ref(), &session, &policy, startup).await;
        startup = false;
        let now = tokio::time::Instant::now();
        if legacy_until.is_none_or(|until| now >= until) {
            report.slot_availability = session.slot_availability(node, report.observed_at_ms);
        }
        if let Some(availability) = &mut report.slot_availability {
            enrich_held_slots(
                availability,
                &layout,
                config.as_ref().map(|c| c.capacity.clone()),
            );
        }
        // The primary keeps machine-wide load visible while boot registration or coverage is pending.
        if report.slot_availability.is_none() && !primary {
            continue;
        }
        if legacy_recovery_until.is_some_and(|until| now < until)
            && let Some(snapshot) = report.slot_availability.as_mut()
        {
            snapshot.recovery_incidents.clear();
        }
        let mut result = link.machine_report(&report).await;
        if result
            .as_ref()
            .is_err_and(|e| e.is::<aq_node_service::link::UnknownRecoveryIncidents>())
            && let Some(snapshot) = report.slot_availability.as_mut()
        {
            legacy_recovery_until = Some(now + std::time::Duration::from_secs(60));
            snapshot.recovery_incidents.clear();
            result = link.machine_report(&report).await;
        }
        if report.slot_availability.is_some()
            && result
                .as_ref()
                .is_err_and(|e| e.is::<aq_node_service::link::UnknownSlotAvailability>())
        {
            legacy_until = Some(now + std::time::Duration::from_secs(60));
            tracing::warn!(%node, "server rejected slot report schema; probing again in one minute");
            if primary {
                report.slot_availability = None;
                result = link.machine_report(&report).await;
            }
        }
        match result {
            Ok(()) if report.slot_availability.is_some() => {
                session.slot_report_accepted(report.observed_at_ms);
            }
            Ok(()) => {}
            Err(e) => tracing::warn!(%node, "machine report failed: {e:#}"),
        }
    }
}

pub(super) fn enrich_held_slots(
    report: &mut aq_machine_load::slot_availability::SlotAvailability,
    layout: &Layout,
    limits: Option<aq_worker::native::journal::Limits>,
) {
    for slot in &mut report.unavailable {
        slot.identity = recover_checkout::diagnose::held_identity(
            layout,
            report.node_id,
            slot.slot,
            limits.clone(),
            &slot.code,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{Json, Router, http::StatusCode, routing::post};
    use serde_json::{Value, json};
    use std::time::Duration;

    #[tokio::test]
    async fn primary_preserves_machine_load_across_a_legacy_schema_refusal() {
        let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
        let app = Router::new().route("/v1/worker/machine", post(move |Json(payload): Json<Value>| {
            let extended = payload.get("slot_availability").is_some();
            requests.send(payload).unwrap();
            async move {
                if extended {
                    (StatusCode::BAD_REQUEST, Json(json!({"error":"bad_request","message":"unknown field `slot_availability`"})))
                } else {
                    (StatusCode::OK, Json(json!({"recorded":true})))
                }
            }
        }));
        let socket = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let link = ServerLink::new(
            &format!("http://{}", socket.local_addr().unwrap()),
            "test",
            None,
        )
        .unwrap();
        let server = tokio::spawn(async move { axum::serve(socket, app).await.unwrap() });
        let session = Arc::new(NodeSession::default());
        session
            .register_current(|_, _| async { Ok(()) })
            .await
            .unwrap();
        session
            .recovery_slots
            .lock()
            .unwrap()
            .observe(1, Some("recovery_retry"), 1);
        let node = Uuid::new_v4();
        let (samples, rx) = watch::channel(None);
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout {
            node: Some(1),
            config_dir: dir.path().join("config"),
            state_root: dir.path().join("state"),
            runtime_root: dir.path().join("run"),
        };
        let reporter = tokio::spawn(report_node(
            node,
            true,
            layout,
            disk::Reporting {
                config: None,
                policy: Default::default(),
            },
            session.clone(),
            Arc::new(link),
            rx,
        ));
        let mut report: aq_machine_load::MachineReport = serde_json::from_value(json!({
            "schema_version":1,"machine":{"kind":"local"},"observed_at_ms":10,"source":"linux",
            "host_probe":"not_applicable","logical_cpus":2,"memory_total_bytes":100,"memory_used_bytes":20,"cpu_busy_bps":10
        })).unwrap();
        samples.send_replace(Some(report.clone()));
        let collect = async {
            let extended = received.recv().await.unwrap();
            assert_eq!(extended["slot_availability"]["node_id"], node.to_string());
            assert_eq!(
                extended["slot_availability"]["boot_id"],
                session.boot_id.to_string()
            );
            assert_eq!(
                extended["slot_availability"]["unavailable"][0]["code"],
                "recovery_retry"
            );
            let fallback = received.recv().await.unwrap();
            assert_eq!(fallback, serde_json::to_value(&report).unwrap());
            report.observed_at_ms += 1;
            samples.send_replace(Some(report.clone()));
            assert_eq!(
                received.recv().await.unwrap(),
                serde_json::to_value(&report).unwrap()
            );
        };
        tokio::time::timeout(Duration::from_secs(5), collect)
            .await
            .unwrap();
        drop(samples);
        reporter.await.unwrap();
        server.abort();
    }
}
