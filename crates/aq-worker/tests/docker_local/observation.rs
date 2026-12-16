/// The server as a node's observation store sees it: the real transport contract,
/// optionally losing the first receipt for a usage batch.
#[derive(Clone)]
struct ObservationServer {
    boot: Uuid,
<<<<<<< HEAD
    events: std::sync::Arc<std::sync::Mutex<Vec<aq_lifecycle_protocol::ObservationRecord>>>,
=======
    ledger: Option<ObservationLedger>,
>>>>>>> refs/remotes/central/main
    owner: std::sync::Arc<std::sync::Mutex<Option<aq_observation_admission::Owner>>>,
    receipts: std::sync::Arc<
        std::sync::Mutex<std::collections::BTreeMap<Uuid, aq_observation_admission::Receipt>>,
    >,
}
impl aq_observation_store::AuthenticatedOwnerPeer for ObservationServer {
    fn mutate(
        &mut self,
        request: &aq_observation_admission::Request,
    ) -> anyhow::Result<aq_observation_admission::Reply> {
        use aq_observation_admission as a;
        let mut owner = self.owner.lock().unwrap();
        let access = a::Access {
            node_id: Uuid::from_u128(1),
            boot_id: self.boot,
            accepted_through: 0,
            max_pending_distance: a::MAX_PENDING_DISTANCE,
            new_boot_previously_owned: false,
        };
        let mut receipts = self.receipts.lock().unwrap();
        let known = receipts.get(&request.operation_id);
        let reply = a::apply(
            owner.as_ref(),
            known,
            request,
            &access,
            Some(Uuid::from_u128(400)),
        )?
        .reply;
        receipts.insert(request.operation_id, reply.receipt.clone());
        *owner = Some(reply.current_owner.clone());
        Ok(reply)
    }
    fn status(&mut self, node_id: Uuid) -> anyhow::Result<aq_observation_admission::Status> {
        Ok(aq_observation_admission::Status {
            version: 1,
            node_id,
            admitted_node_boot_id: self.boot,
            owner: self.owner.lock().unwrap().clone(),
            accepted_through: 0,
        })
    }
}
impl aq_observation_store::node::NodePeer for ObservationServer {
    fn batch(
        &mut self,
        packet: &aq_lifecycle_protocol::Packet,
    ) -> anyhow::Result<aq_observation_admission::BatchReply> {
        use aq_lifecycle_protocol::*;
        let Message::Batch(batch) = &packet.body.message else {
            anyhow::bail!("packet class")
        };
        packet.validate()?;
<<<<<<< HEAD
        self.events.lock().unwrap().extend(batch.events.clone());
=======
        if let Some(ledger) = &mut self.ledger {
            ledger.record(packet, batch)?;
        }
>>>>>>> refs/remotes/central/main
        let receipt = Receipt {
            schema_version: SCHEMA_VERSION,
            message_id: packet.body.message_id,
            body_digest: packet.body_digest.clone(),
            disposition: ReceiptDisposition::ObservationRecorded,
            through_sequence: Some(batch.last_sequence),
        };
        Ok(aq_observation_admission::BatchReply::new(receipt, vec![]))
    }
}

/// The launch's registration (`launch::claude_docker::observe`) against a running node
/// store: without a catalog entry or a store nothing is registered and nothing fails;
/// with them the source carries the server-derived ID, Claude's transcript is the
/// attempt's `<attempt>.jsonl`, and Codex's is the earliest rollout under `sessions/`.
/// Both must forward actual progress to the peer while the attempt is still running.
#[test]
fn a_launch_registers_its_transcript_with_the_node_store() {
    use aq_admission::observation_source;
    use aq_observation_store::node::SourceStatus;
    use aq_worker::native::launch::claude_docker::observe;
    let temp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(temp.path()).unwrap();
    let entry = reference_entry();

    let mount = |name: &str| {
        let directory = root.join(name);
        std::fs::create_dir(&directory).unwrap();
        directory
    };
    let events = Default::default();
    let node = transcript_node(&root, &events);
    let store = node.observations();
    let account = |_: &str| Some("owner-account".to_owned());

    let unobserved = observation_offer(&entry, 7, "claude", false);
    assert!(observe(Some(&store), &unobserved, account, mount("none")).is_none());
    let unobserved = observation_offer(&entry, 10, "codex", false);
    assert!(
        observe(
            Some(&store),
            &unobserved,
            account,
            mount("codex-no-catalog")
        )
        .is_none()
    );
    assert!(
        observe(
            None,
            &observation_offer(&entry, 8, "claude", true),
            account,
            mount("no-store")
        )
        .is_none()
    );
    assert!(
        observe(
            Some(&store),
            &observation_offer(&entry, 9, "claude", true),
            |_| None,
            mount("no-lease")
        )
        .is_none()
    );

    let (claude, codex) = (mount("claude"), mount("codex"));
    for (attempt, harness, directory) in [(4, "claude", claude), (5, "codex", codex)] {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        let handle = observe(
            Some(&store),
            &observation_offer(&entry, attempt, harness, true),
            account,
            directory.clone(),
        )
        .unwrap_or_else(|| panic!("{harness} launch not registered"));
        let derived = observation_source::source_id(Uuid::from_u128(attempt), 1, &entry).unwrap();
        assert_eq!(handle.source_id(), derived);
        // Launch registration precedes the harness creating its transcript.
        write_transcript_fixture(&directory, harness);
        while handle.status() != Some(SourceStatus::Collecting) {
            assert!(
                std::time::Instant::now() < deadline,
                "{harness}: {:?}",
                handle.status()
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        // Registration/Collecting alone does not prove the server sees activity.
        // Keep the source handle alive until the peer has received progress.
        loop {
            let received = events.lock().unwrap();
            let progress = received.iter().any(|event| {
                event.body.provenance.source_id == derived
                    && matches!(
                        event.body.kind,
                        aq_lifecycle_protocol::ObservationKind::TextReference {
                            role: aq_lifecycle_protocol::TextRole::Assistant,
                            ..
                        }
                    )
            });
            assert!(
                !received.iter().any(|event| {
                    event.body.provenance.source_id == derived
                        && matches!(
                            event.body.kind,
                            aq_lifecycle_protocol::ObservationKind::Gap { .. }
                        )
                }),
                "{harness} forwarded a gap"
            );
            drop(received);
            if progress {
                break;
            }
            assert!(
                std::time::Instant::now() < deadline,
                "{harness}: no forwarded progress"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    node.shutdown();
}
fn observation_offer(
    entry: &aq_session_protocol::ArtifactRef,
    attempt: u128,
    harness: &str,
    observed: bool,
) -> aq_session_protocol::ProfiledOffer {
    use aq_admission::observation_source;
    use aq_session_protocol::{ProfiledOffer, SessionIdentity, canonical_digest};
    let mut offer: ProfiledOffer = serde_json::from_str(include_str!(
        "../../../aq-agent-client/tests/fixtures/profiled-offer.json"
    ))
    .unwrap();
    let attempt_id = Uuid::from_u128(attempt);
    let SessionIdentity::Remote {
        node_id,
        boot_id,
        session_id,
        assignment_generation,
        ..
    } = offer.binding.session
    else {
        panic!("remote fixture")
    };
    let session = SessionIdentity::Remote {
        node_id,
        boot_id,
        attempt_id,
        assignment_generation,
        session_id,
    };
    offer.binding.attempt_id = attempt_id;
    offer.binding.session = session.clone();
    let m = &mut offer.manifest;
    m.bindings.attempt_id = attempt_id;
    m.bindings.session = session;
    m.harness.harness = harness.try_into().unwrap();
    if observed {
        m.modules.push(observation_source::module(entry).unwrap().0);
    }
    offer.binding.launch_manifest_digest = canonical_digest(m).unwrap();
    offer
}
fn reference_entry() -> aq_session_protocol::ArtifactRef {
    serde_json::from_value(
        json!({"id":"aq.observation-catalog/fixture","version":"1","digest":"ab".repeat(32)}),
    )
    .unwrap()
}

<<<<<<< HEAD
fn transcript_node(
    root: &std::path::Path,
    events: &std::sync::Arc<std::sync::Mutex<Vec<aq_lifecycle_protocol::ObservationRecord>>>,
=======
fn transcript_node(root: &std::path::Path) -> aq_observation_store::node::Node {
    observation_node(root, None)
}

fn observation_node(
    root: &std::path::Path,
    ledger: Option<ObservationLedger>,
>>>>>>> refs/remotes/central/main
) -> aq_observation_store::node::Node {
    use aq_observation_store::node::{Node, NodeLimits};
    let boot = Uuid::from_u128(1);
    let log = ledger.as_ref().map(|ledger| ledger.output.clone());
    let server = ObservationServer {
        boot,
<<<<<<< HEAD
        events: events.clone(),
        owner: Default::default(),
        receipts: Default::default(),
    };
    let limits = NodeLimits::default();
=======
        ledger,
        owner: Default::default(),
        receipts: Default::default(),
    };
    let limits = NodeLimits {
        poll: Duration::from_millis(5),
        retry_start: Duration::from_millis(5),
        ..NodeLimits::default()
    };
>>>>>>> refs/remotes/central/main
    Node::start(
        &root.join("store"),
        Uuid::from_u128(1),
        boot,
        limits,
        server,
        move |message| {
            if let Some(log) = &log {
                log.send(message.into_bytes()).unwrap();
            }
        },
    )
    .unwrap()
}

fn write_transcript_fixture(directory: &std::path::Path, harness: &str) {
    if harness == "claude" {
        let session = Uuid::from_u128(4);
        let line = json!({"type":"assistant","uuid":"u1","sessionId":session,
        "message":{"id":"m1","model":"model-a","content":[{"type":"text","text":"step"}]}});
        std::fs::write(
            directory.join(format!("{session}.jsonl")),
            format!("{line}\n"),
        )
        .unwrap();
        return;
    }
    assert_eq!(harness, "codex");
    // The later rollout is not this session's: choosing it would never collect.
    let day = directory.join("2026/11/18");
    std::fs::create_dir_all(&day).unwrap();
    let rollout = "0199a213-81c0-7800-8aa1-bbab2a035a53";
    for (time, name, id) in [
        ("10-00-00", rollout, rollout),
        ("11-00-00", "0199a213-81c0-7800-8aa1-bbab2a035a54", "other"),
    ] {
        std::fs::write(
            day.join(format!("rollout-2026-11-18T{time}-{name}.jsonl")),
            codex_0166_rollout(id),
        )
        .unwrap();
    }
}

<<<<<<< HEAD
/// A rollout in the record shapes Codex 0.166.0 writes (compared with a `codex exec`
/// rollout of codex-cli 0.166.0): a large `session_meta` first record carrying the base
/// instructions, `ordinal` on every record, `turn_attribution`, and the auxiliary
/// `world_state`/`thread_settings_applied`/`item_completed` records, then visible progress.
fn codex_0166_rollout(id: &str) -> String {
    let turn = "019b0d7e-55a1-7bd2-ac29-9eee190770d1";
    let records = [
        json!({"type":"session_meta","payload":{"session_id":id,"id":id,"cwd":"/aq/work",
            "originator":"codex_tui","cli_version":"0.166.0","source":"cli","model_provider":"openai",
            "base_instructions":{"text":"instructions ".repeat(3_000)},"history_mode":"paginated"}}),
        json!({"type":"event_msg","payload":{"type":"task_started","turn_id":turn,"root_turn_id":turn,
            "turn_attribution":{"turn_id":turn,"turn_trigger":"user","parent_turn_id":null,"root_turn_id":turn},
            "model_context_window":258_400}}),
        json!({"type":"response_item","payload":{"type":"message","role":"developer",
            "content":[{"type":"input_text","text":"developer context"}]}}),
        json!({"type":"world_state","payload":{"full":true,"state":{}}}),
        json!({"type":"turn_context","payload":{"turn_id":turn,"cwd":"/aq/work","model":"gpt-6.1-sol"}}),
        json!({"type":"event_msg","payload":{"type":"thread_settings_applied","thread_id":id,
            "thread_settings":{"model":"gpt-6.1-sol"}}}),
        json!({"type":"event_msg","payload":{"type":"item_completed","thread_id":id,"turn_id":turn,
            "item":{"type":"UserMessage","content":[{"type":"text","text":"task"}]}}}),
        json!({"type":"event_msg","payload":{"type":"agent_message","message":"Working on the task"}}),
    ];
    let mut rollout = String::new();
    for (ordinal, mut record) in records.into_iter().enumerate() {
        record["timestamp"] = json!("2026-11-18T10:00:00.000Z");
        record["ordinal"] = json!(ordinal);
        rollout.push_str(&format!("{record}\n"));
    }
    rollout
=======
#[derive(Clone)]
struct ObservationLedger {
    source: Uuid,
    binding: aq_lifecycle_protocol::Binding,
    parser: aq_lifecycle_protocol::ArtifactRef,
    through: u64,
    lost: Option<aq_lifecycle_protocol::Packet>,
    accepted: std::sync::mpsc::Sender<aq_lifecycle_protocol::ObservationRecord>,
    replayed: std::sync::mpsc::Sender<()>,
    output: std::sync::mpsc::Sender<Vec<u8>>,
}

impl ObservationLedger {
    fn record(
        &mut self,
        packet: &aq_lifecycle_protocol::Packet,
        batch: &aq_lifecycle_protocol::ObservationBatch,
    ) -> anyhow::Result<()> {
        self.output.send(serde_json::to_vec(packet)?)?;
        let key = aq_admission::observation_source::session_key(self.binding.attempt_id, 1)?;
        let mut refusals = aq_observation_admission::Refusals::default();
        if let Some(lost) = self.lost.take() {
            assert!(&lost == packet, "retry must replay the same sealed batch");
            self.replayed.send(()).unwrap();
            return Ok(());
        }
        assert_eq!(batch.first_sequence, self.through + 1);
        for event in &batch.events {
            let p = &event.body.provenance;
            assert_eq!((p.source_id, p.source_generation), (self.source, 1));
            refusals.check(event, true, &self.binding, &key, p.parser == self.parser);
        }
        assert!(refusals.list().is_empty());
        for event in refusals.admitted(batch) {
            self.through += 1;
            assert_eq!(event.body.sequence, self.through);
            self.accepted.send(event.clone()).unwrap();
            if event.body.kind.is_usage() {
                self.lost = Some(packet.clone());
            }
        }
        if self.lost.is_some() {
            anyhow::bail!("lost usage receipt")
        }
        Ok(())
    }
>>>>>>> refs/remotes/central/main
}
