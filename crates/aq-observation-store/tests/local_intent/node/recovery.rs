//! Synthetic format-5 redb history, including the pre-upgrade native-key output.
use super::*;
use aq_observation_engine::framing::Frame;
use aq_observation_store::{Limits, RetainedRange, SourceRow};
use redb::{Database, ReadableTable, TableDefinition};
use serde_json::Value;

const FIRST: u64 = 2;
const LAST: u64 = 3;
const LEGACY_CATALOG: &str = "bcb7569a445f458e500301921ac2925008e9ba8a1722d0ce64dc2d3c9c4ae92c";

const SOURCES: TableDefinition<&[u8], &[u8]> = TableDefinition::new("sources");
const META: TableDefinition<&str, &[u8]> = TableDefinition::new("meta");
const OUTBOX: TableDefinition<u64, &[u8]> = TableDefinition::new("outbox");
const IDS: TableDefinition<&[u8], &[u8]> = TableDefinition::new("event_ids");

fn acknowledged_prefix_with_retained_packet(temp: &tempfile::TempDir, server: &Server) -> Packet {
    acknowledged_history_with_retained_packet(temp, server, 3, 2)
}

fn acknowledged_history_with_retained_packet(
    temp: &tempfile::TempDir,
    server: &Server,
    acknowledged: u64,
    retained: u64,
) -> Packet {
    let root = transcripts(temp, "observations").join(NODE.to_string());
    let mut peer = server.clone();
    let mut intent = LocalIntent::create(
        &root,
        Limits::fixture(),
        Uuid::from_u128(401),
        Uuid::from_u128(402),
    )
    .unwrap();
    intent.prepare(&mut peer).unwrap();
    intent.create_store(&mut peer).unwrap();
    intent.activate(&mut peer, Uuid::from_u128(403)).unwrap();
    intent
        .with_active(|store| {
            store.attach(crate::support::source(8))?;
            for call in 1..=acknowledged {
                crate::support::append(store, call);
            }
            while let Some(prefix) = store.prepare()? {
                store.acknowledge(&peer.batch(&prefix)?.receipt)?;
            }
            for call in acknowledged + 1..=acknowledged + retained {
                crate::support::append(store, call);
            }
            Ok(store.prepare()?.unwrap())
        })
        .unwrap()
}

#[test]
fn retained_format_five_catalogs_advance_boot_without_rewriting_history() {
    for catalog in [
        // a90cc889, 61d4371b, 16ac98e9 and c124a2c0, independently computed from released source.
        "d04d2f59e7b54185920b15a889f092786a6b8141c7533589a82f7ce739744a24",
        "1b89982dd619f750292a6bee17243ab36f3dd5a90bc54ae8b9bf952113f8aa4d",
        "f98cfac562c82316146caf9dc66c7556c56f2409f322f603fa3a70e92277732c",
        "a1c031f34e8e99f08522260b0673b6bd8cd503e3b3d05b0073a73005d79fd886",
    ] {
        let temp = tempfile::tempdir().unwrap();
        let server = Server::on(6);
        let packet = acknowledged_history_with_retained_packet(&temp, &server, 1, 2);
        let root = temp.path().join("observations").join(NODE.to_string());
        stamp_catalog(&root, catalog);
        let marker = root.join("store/store.format");
        let before = std::fs::read(&marker).unwrap();
        drop(LocalIntent::open(&root, Uuid::from_u128(6)).unwrap());

        server.state().boot = Uuid::from_u128(60);
        let (node, _, _) = start(&temp, 60, &server);
        wait("retained history replay", || server.state().through == 3);
        node.shutdown();
        let state = server.state();
        assert_eq!(state.calls, ["prepare", "activate", "boot"]);
        assert_eq!(state.owner.as_ref().unwrap().current_boot_id, state.boot);
        assert!(state.gap_reports.is_empty());
        assert_eq!(state.posts.len(), 2);
        assert_eq!(state.posts[1], serde_json::to_vec(&packet).unwrap());
        assert_eq!(std::fs::read(&marker).unwrap(), before);
        drop(LocalIntent::open(&root, state.boot).unwrap());
    }
}

#[test]
fn server_behind_worker_refuses_boot_and_logs_cursor_evidence() {
    let temp = tempfile::tempdir().unwrap();
    let server = Server::on(6);
    acknowledged_prefix_with_retained_packet(&temp, &server);
    {
        let mut state = server.state();
        assert_eq!(state.through, 3);
        state.through = 1;
        state.events.truncate(1);
        state.boot = Uuid::from_u128(60);
    }
    let (node, _, log) = start(&temp, 60, &server);
    wait("boot cursor refusal", || {
        log.lock().unwrap().iter().any(|line| {
            line.contains(
                "transport owner not active: boot accepted cursor outside retained prefix",
            )
        })
    });
    node.shutdown();

    let state = server.state();
    let receipt = state
        .receipts
        .values()
        .find(|receipt| receipt.resulting_owner.revision == 3)
        .unwrap();
    let lines = log.lock().unwrap();
    let refusal = lines
        .iter()
        .find(|line| line.contains("boot accepted cursor outside retained prefix"))
        .unwrap();
    for field in [
        "operation=advance_boot",
        &format!("operation_id={}", receipt.operation_id),
        "expected_owner_revision=2",
        "receipt_owner_revision=3",
        "server_owner_revision=3",
        "server_cursor=1",
        "local_acknowledged_cursor=3",
        "retained_range=4..=5",
    ] {
        assert!(refusal.contains(field), "missing {field} in {refusal}");
    }
    assert_eq!(state.through, 1);
    assert_eq!(state.posts.len(), 1);
}

#[test]
fn gap_survives_another_restart_after_the_previous_boot_committed() {
    let temp = tempfile::tempdir().unwrap();
    let server = Server::on(6);
    let packet = acknowledged_prefix_with_retained_packet(&temp, &server);
    let root = temp.path().join("observations").join(NODE.to_string());
    stamp_catalog(
        &root,
        "51ca720f7850c8c44068d53bd9b46716c9587bdc97c2a362cba871ca83eae846",
    );
    let marker = root.join("store/store.format");
    let original = std::fs::read(&marker).unwrap();
    {
        let mut state = server.state();
        state.through = 1;
        state.events.truncate(1);
        state.boot = Uuid::from_u128(60);
    }
    let (node, _, _) = start(&temp, 60, &server);
    wait("first boot applied", || {
        !server.state().gap_reports.is_empty()
    });
    node.shutdown();
    let (pending, receipt) = {
        let mut state = server.state();
        state.boot = Uuid::from_u128(61);
        state.gap_reports.clear();
        let request = state.boot_requests[0].clone();
        let receipt = state.receipts.remove(&request.operation_id).unwrap();
        (request, receipt)
    };
    let (node, _, log) = start(&temp, 61, &server);
    wait("matching owner without its receipt refused", || {
        log.lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("transport owner not active"))
    });
    {
        let mut state = server.state();
        assert!(state.gap_reports.is_empty());
        assert_eq!((state.through, state.posts.len()), (1, 1));
        state.receipts.insert(pending.operation_id, receipt);
    }
    wait("new registration reports its stale committed boot", || {
        log.lock()
            .unwrap()
            .iter()
            .any(|l| l.contains("report accepted"))
    });
    {
        let mut state = server.state();
        let gap = &state.gap_reports.last().unwrap().1;
        assert_eq!(gap.admitted_boot_id, state.boot);
        assert_eq!(gap.worker_owner_revision, 2);
        assert_eq!(gap.server_owner_revision, 3);
        assert_eq!(gap.worker_acknowledged_through, 3);
        assert_eq!(gap.retained, Some(RetainedRange { first: 4, last: 5 }));
        assert!(state.boot_requests.iter().all(|r| r == &pending));
        assert_eq!(
            state.owner.as_ref().unwrap().current_boot_id,
            Uuid::from_u128(60)
        );
        assert_eq!((state.through, state.posts.len()), (1, 1));
        // Only the separately authorized server recovery can change this.
        state.through = 3;
    }
    wait("new boot and retained packet", || {
        server.state().through == 5
    });
    node.shutdown();
    let state = server.state();
    assert_eq!(state.calls, ["prepare", "activate", "boot", "boot"]);
    assert_eq!(state.owner.as_ref().unwrap().current_boot_id, state.boot);
    assert_eq!(state.posts[1], serde_json::to_vec(&packet).unwrap());
    assert_eq!(std::fs::read(&marker).unwrap(), original);
}

#[test]
fn authorized_baseline_drains_the_original_packet_and_replaying_boot_is_a_noop() {
    for (boot, server_revision) in [(6, 2), (60, 3)] {
        let temp = tempfile::tempdir().unwrap();
        let server = Server::on(6);
        let packet = acknowledged_prefix_with_retained_packet(&temp, &server);
        {
            let mut state = server.state();
            assert_eq!(state.through, 3);
            state.through = 1;
            state.events.truncate(1);
            state.boot = Uuid::from_u128(boot);
            state.conflict_next_gap_report = true;
        }
        let (node, _, log) = start(&temp, boot, &server);
        wait("cursor gap report retried after conflict", || {
            log.lock()
                .unwrap()
                .iter()
                .any(|line| line.contains("report accepted"))
        });
        {
            let mut state = server.state();
            let (first_read, _) = &state.gap_reports[0];
            let (next_read, gap) = &state.gap_reports[1];
            assert!(next_read > first_read, "report retry requires fresh status");
            assert_eq!(
                *gap,
                CursorGap {
                    node_id: NODE,
                    owner_id: Uuid::from_u128(400),
                    store_id: Uuid::from_u128(402),
                    admitted_boot_id: Uuid::from_u128(boot),
                    server_owner_revision: server_revision,
                    worker_owner_revision: 2,
                    server_through: 1,
                    worker_acknowledged_through: 3,
                    retained: Some(RetainedRange { first: 4, last: 5 }),
                }
            );
            assert_eq!(state.through, 1);
            assert_eq!(state.posts.len(), 1);
            // Model the owner-authorized transaction. The ledger records the
            // loss of 2..=3 while publishing baseline 3 through Status/Reply.
            state.through = gap.worker_acknowledged_through;
        }
        wait("retained packet accepted after recovery", || {
            server.state().through == 5
        });
        node.shutdown();

        assert_eq!(sequences(&server), [1, 4, 5]);
        {
            let state = server.state();
            assert_eq!(state.posts.len(), 2);
            assert_eq!(state.posts[1], serde_json::to_vec(&packet).unwrap());
            if boot == 60 {
                assert_eq!(state.calls, ["prepare", "activate", "boot"]);
                assert!(state.boot_requests.len() >= 3);
                let original = &state.boot_requests[0];
                assert!(
                    state
                        .boot_requests
                        .iter()
                        .all(|request| request == original)
                );
                assert_eq!(
                    state.receipts[&original.operation_id]
                        .resulting_owner
                        .revision,
                    3
                );
            } else {
                assert_eq!(state.calls, ["prepare", "activate"]);
                assert!(state.boot_requests.is_empty());
            }
        }
        let lines = log.lock().unwrap();
        assert!(
            lines
                .iter()
                .any(|line| line.contains("report failed: cursor gap report HTTP status 409"))
        );
        let recovered = lines
            .iter()
            .find(|line| line.contains("transport cursor recovered"))
            .unwrap();
        for field in [
            "operation=resume",
            "worker_owner_revision=2",
            &format!("server_owner_revision={server_revision}"),
            "previous_server_cursor=1",
            "server_cursor=3",
            "local_acknowledged_cursor=3",
            "retained_range=4..=5",
        ] {
            assert!(recovered.contains(field), "missing {field} in {recovered}");
        }
        drop(lines);

        let (node, _, log) = start(&temp, boot, &server);
        wait("recovered store reopens", || {
            log.lock()
                .unwrap()
                .iter()
                .any(|line| line.ends_with("transport owner active"))
        });
        node.shutdown();
        let state = server.state();
        assert_eq!(state.through, 5);
        assert_eq!(state.posts.len(), 2);
        assert_eq!(
            *log.lock().unwrap(),
            ["node observations: transport owner active"]
        );
    }
}

// Translate the incident's 76733/76834/76835..77094 cursors by 76732:
// server 1, local ACK 102. Retain 32 records within the raw fixture quota.
// The missing 101 records were
// acknowledged and deleted locally, so only the server can authorize the loss.
#[test]
fn server_behind_ack_by_101_blocks_fresh_attempt_until_authorized_recovery() {
    let temp = tempfile::tempdir().unwrap();
    let server = Server::on(6);
    let packet = acknowledged_history_with_retained_packet(&temp, &server, 102, 32);
    {
        let mut state = server.state();
        assert_eq!(state.through, 102);
        state.through = 1;
        state.events.truncate(1);
        state.boot = Uuid::from_u128(60);
    }
    let fresh = spec(
        20,
        60,
        &transcripts(&temp, "fresh").join("fresh.jsonl"),
        "fresh-native",
    );
    let source = fresh.source().unwrap();
    append(&fresh.transcript, &line("fresh-native", 1, false));
    let (node, observations, log) = start(&temp, 60, &server);
    let handle = observations.register(fresh).unwrap();
    wait("101-record cursor gap reported", || {
        !server.state().gap_reports.is_empty()
    });
    {
        let mut state = server.state();
        let gap = state.gap_reports.last().unwrap().1.clone();
        assert_eq!(gap.server_through, 1);
        assert_eq!(gap.worker_acknowledged_through, 102);
        assert_eq!(
            gap.retained,
            Some(RetainedRange {
                first: 103,
                last: 134
            })
        );
        assert_eq!(
            (gap.worker_owner_revision, gap.server_owner_revision),
            (2, 3)
        );
        assert_eq!(state.through, 1, "a report alone cannot authorize loss");
        assert_eq!(state.posts.len(), 4, "transport must hold all uploads");
        assert!(
            !state
                .events
                .iter()
                .any(|e| e.body.provenance.source_id == source.source_id)
        );
        // Model the companion server's authorized, ledger-backed baseline.
        // Reporting a gap is deliberately separate from applying that decision.
        state.through = gap.worker_acknowledged_through;
    }
    wait(
        "fresh attempt events delivered after cursor recovery",
        || {
            server
                .state()
                .events
                .iter()
                .any(|e| e.body.provenance.source_id == source.source_id)
        },
    );
    node.shutdown();

    assert_eq!(handle.status(), Some(SourceStatus::Collecting));
    let state = server.state();
    assert_eq!(state.posts[4], serde_json::to_vec(&packet).unwrap());
    let delivered: Vec<_> = state.events.iter().map(|e| e.body.sequence).collect();
    let expected: Vec<_> = std::iter::once(1).chain(103..=state.through).collect();
    assert_eq!(
        delivered, expected,
        "missing ACKed records must never be fabricated or replayed"
    );
    assert!(
        state.through > 134,
        "new attempt must progress beyond retained history"
    );
    assert!(state.events.iter().any(|e| e.body.provenance.source_id == source.source_id && kind(e) == "text_reference"));
    assert!(
        state
            .events
            .iter()
            .any(|e| e.body.provenance.source_id == source.source_id && kind(e) == "tool_started")
    );
    let lines = log.lock().unwrap();
    assert!(
        lines
            .iter()
            .any(|line| line.contains("transport cursor recovered"))
    );
}

#[test]
fn consistent_boot_delivers_the_retained_packet_unchanged() {
    let temp = tempfile::tempdir().unwrap();
    let server = Server::on(6);
    let packet = acknowledged_prefix_with_retained_packet(&temp, &server);
    server.state().boot = Uuid::from_u128(60);
    let (node, _, log) = start(&temp, 60, &server);
    wait("retained packet accepted", || server.state().through == 5);
    node.shutdown();

    assert_eq!(sequences(&server), [1, 2, 3, 4, 5]);
    let state = server.state();
    assert_eq!(state.calls, ["prepare", "activate", "boot"]);
    assert!(state.gap_reports.is_empty());
    assert_eq!(state.posts.len(), 2);
    assert_eq!(state.posts[1], serde_json::to_vec(&packet).unwrap());
    assert_eq!(
        *log.lock().unwrap(),
        ["node observations: transport owner active"]
    );
}

struct Fixture {
    temp: tempfile::TempDir,
    root: PathBuf,
    server: Server,
    legacy: SourceSpec,
    canonical: SourceSpec,
    packet: Packet,
}
impl Fixture {
    fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let server = Server::on(6);
        let directory = transcripts(&temp, "observations");
        let root = directory.join(NODE.to_string());
        let mut intent = LocalIntent::create(
            &root,
            Limits::fixture(),
            Uuid::from_u128(401),
            Uuid::from_u128(402),
        )
        .unwrap();
        let mut peer = server.clone();
        intent.prepare(&mut peer).unwrap();
        intent.create_store(&mut peer).unwrap();
        intent.activate(&mut peer, Uuid::from_u128(403)).unwrap();
        let legacy = spec(
            4,
            6,
            &transcripts(&temp, "legacy").join("old.jsonl"),
            "old-native",
        );
        let canonical = spec(
            9,
            6,
            &transcripts(&temp, "canonical").join("new.jsonl"),
            "new-native",
        );
        let packet = intent
            .with_active(|store| {
                // A receipt-backed prefix makes restart reconcile from a nonzero
                // server cursor instead of accidentally testing a fresh store.
                let source = canonical.source()?;
                store.attach_engine(source.clone(), 4096, false)?;
                store.collect_frame(
                    source.source_id,
                    &Frame {
                        start: 0,
                        bytes: usage(&canonical.native_session_key, 0),
                        oversized: false,
                    },
                    99,
                )?;
                let prefix = store.prepare()?.unwrap();
                let reply = peer.batch(&prefix)?;
                store.acknowledge(&reply.receipt)?;
                // Historical output used the admitted native key even when the
                // registration also named a canonical key. Build its parser/dedupe
                // rows with native output, then restore that registration below.
                for (spec, old) in [(&legacy, true), (&canonical, false)] {
                    let mut source = spec.source()?;
                    if old {
                        source.registered_session_key = None;
                    }
                    store.attach_engine(source.clone(), 4096, false)?;
                    store.collect_frame(
                        source.source_id,
                        &Frame {
                            start: store.source(source.source_id)?.cursor,
                            bytes: usage(&spec.native_session_key, 1),
                            oversized: false,
                        },
                        100,
                    )?;
                }
                Ok(store.prepare()?.unwrap())
            })
            .unwrap();
        drop(intent);
        // This is a closed, synthetic fixture only. No queued fact, dedupe row,
        // event ID, digest, packet or sequence is rewritten by the upgrade.
        let source = legacy.source().unwrap();
        edit_registration(&root, source.source_id, |row| {
            row.source.registered_session_key = source.registered_session_key.clone();
            row.engine
                .as_mut()
                .unwrap()
                .context
                .source
                .registered_session_key = source.registered_session_key.clone();
        });
        stamp_catalog(&root, LEGACY_CATALOG);
        for spec in [&legacy, &canonical] {
            let source = spec.source().unwrap();
            server.state().enrolled.insert(source.source_id, source);
        }
        Self {
            temp,
            root,
            server,
            legacy,
            canonical,
            packet,
        }
    }
    fn open(&self) -> Result<LocalIntent> {
        let mut intent = LocalIntent::open(&self.root, Uuid::from_u128(6))?;
        intent.resume(&mut self.server.clone())?;
        Ok(intent)
    }
}

// Keep usage-bearing input in this fixture, so exact record equality also
// checks accounting outcomes, not just progress events.
fn usage(key: &str, call: u64) -> Vec<u8> {
    let mut row: Value = serde_json::from_slice(&crate::support::row(call)).unwrap();
    row["sessionId"] = json!(key);
    let mut bytes = serde_json::to_vec(&row).unwrap();
    bytes.push(b'\n');
    bytes
}

fn edit_registration(root: &Path, id: Uuid, edit: impl FnOnce(&mut SourceRow)) {
    let db = Database::open(root.join("store/store.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    let mut sources = tx.open_table(SOURCES).unwrap();
    let before = sources
        .get(id.as_bytes().as_slice())
        .unwrap()
        .unwrap()
        .value()
        .to_vec();
    let mut row: SourceRow = serde_json::from_slice(&before).unwrap();
    edit(&mut row);
    let after = serde_json::to_vec(&row).unwrap();
    sources
        .insert(id.as_bytes().as_slice(), after.as_slice())
        .unwrap();
    drop(sources);
    adjust_meta(&tx, after.len() as i64 - before.len() as i64, false);
    tx.commit().unwrap();
}
fn adjust_meta(tx: &redb::WriteTransaction, delta: i64, event: bool) {
    let mut table = tx.open_table(META).unwrap();
    let mut meta: Value =
        serde_json::from_slice(table.get("state").unwrap().unwrap().value()).unwrap();
    for key in if event {
        &["logical_bytes", "ordinary_bytes"][..]
    } else {
        &["logical_bytes"][..]
    } {
        meta[*key] = json!(
            meta[*key]
                .as_u64()
                .unwrap()
                .checked_add_signed(delta)
                .unwrap()
        );
    }
    table
        .insert("state", serde_json::to_vec(&meta).unwrap().as_slice())
        .unwrap();
}

fn stamp_catalog(root: &Path, catalog: &str) {
    let db = Database::open(root.join("store/store.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    {
        let mut table = tx.open_table(META).unwrap();
        let mut meta: Value =
            serde_json::from_slice(table.get("state").unwrap().unwrap().value()).unwrap();
        meta["control_catalog"] = json!(catalog);
        table
            .insert("state", serde_json::to_vec(&meta).unwrap().as_slice())
            .unwrap();
    }
    tx.commit().unwrap();
    std::fs::write(
        root.join("store/store.format"),
        serde_json::to_vec(&json!({"format":5,"control_catalog":catalog})).unwrap(),
    )
    .unwrap();
}

#[test]
fn retained_native_registration_reopens_retries_exact_packet_and_accepts_fresh_usage() {
    let fixture = Fixture::new();
    // The old enrollment may name the original key. The server's shared
    // refusal reducer admits it only under that exact enrolled key.
    let legacy_id = fixture.legacy.source().unwrap().source_id;
    fixture
        .server
        .state()
        .enrolled
        .get_mut(&legacy_id)
        .unwrap()
        .registered_session_key = None;
    let intent = fixture.open().unwrap();
    let before = intent
        .with_active(|store| {
            assert_eq!(store.snapshot()?.acked, FIRST - 1);
            assert_eq!(store.prepare()?.unwrap(), fixture.packet);
            Ok((store.snapshot()?, store.source(legacy_id)?))
        })
        .unwrap();
    // Server commits, reply is lost: local ACK must wait for exact replay.
    fixture.server.state().lose = true;
    assert!(fixture.server.clone().batch(&fixture.packet).is_err());
    drop(intent);
    fixture.server.state().down = false;
    let intent = fixture.open().unwrap();
    intent
        .with_active(|store| {
            assert_eq!((store.snapshot()?, store.source(legacy_id)?), before);
            let packet = store.prepare()?.unwrap();
            assert_eq!(packet, fixture.packet);
            let reply = fixture.server.clone().batch(&packet)?;
            assert!(reply.refused_sources.is_empty());
            store.acknowledge(&reply.receipt)?;
            store.acknowledge(&reply.receipt)?;
            assert_eq!(store.snapshot()?.queued, 0);
            // The old parser/dedupe state consumes the replay without charging it.
            let row = store.source(legacy_id)?;
            let replay = usage(&fixture.legacy.native_session_key, 1);
            assert_eq!(
                store
                    .collect_frame(
                        legacy_id,
                        &Frame {
                            start: row.cursor,
                            bytes: replay,
                            oversized: false
                        },
                        101
                    )?
                    .facts_added,
                0
            );
            let canonical = fixture.canonical.source().unwrap();
            let row = store.source(canonical.source_id)?;
            let fresh = usage(&fixture.canonical.native_session_key, 2);
            assert!(
                store
                    .collect_frame(
                        canonical.source_id,
                        &Frame {
                            start: row.cursor,
                            bytes: fresh,
                            oversized: false
                        },
                        102
                    )?
                    .facts_added
                    > 0
            );
            let fresh = store.prepare()?.unwrap();
            let Message::Batch(batch) = &fresh.body.message else {
                panic!()
            };
            assert!(batch.events.iter().all(
                |e| e.body.provenance.native_session_key == *canonical.provenance_session_key()
            ));
            let reply = fixture.server.clone().batch(&fresh)?;
            assert!(reply.refused_sources.is_empty());
            store.acknowledge(&reply.receipt)?;
            store.audit()?;
            Ok(())
        })
        .unwrap();
    drop(intent);
    fixture
        .open()
        .unwrap()
        .with_active(|store| {
            assert!(store.prepare()?.is_none());
            Ok(())
        })
        .unwrap();
    let state = fixture.server.state();
    let Message::Batch(batch) = &fixture.packet.body.message else {
        panic!()
    };
    assert_eq!(&state.events[1..1 + batch.events.len()], &batch.events);
    assert_eq!(state.posts[1], state.posts[2]);
    assert_eq!(
        state
            .events
            .iter()
            .map(|e| e.body.sequence)
            .collect::<Vec<_>>(),
        (1..=state.through).collect::<Vec<_>>()
    );
}

#[test]
fn retained_refusal_replay_is_reported_for_orphans_and_fresh_source_progresses() {
    let fixture = Fixture::new();
    // Current enrollment only accepts canonical provenance. This is a supported
    // refusal, not authorization to relabel the old facts or their digests.
    let reply = fixture.server.clone().batch(&fixture.packet).unwrap();
    assert_eq!(reply.refused_sources.len(), 1);
    let refused = &reply.refused_sources[0];
    assert_eq!(
        refused.source_id,
        fixture.legacy.source().unwrap().source_id
    );
    assert_eq!(refused.reason, RefusalReason::Provenance);
    assert_eq!(fixture.server.state().events.len(), 2);
    // Leave that reply unacknowledged locally, just as if it were lost.
    let fresh = spec(
        20,
        6,
        &transcripts(&fixture.temp, "fresh").join("fresh.jsonl"),
        "fresh-native",
    );
    let source = fresh.source().unwrap();
    fixture
        .server
        .state()
        .enrolled
        .insert(source.source_id, source.clone());
    append(&fresh.transcript, &line("fresh-native", 1, false));
    let (node, observations, log) = start(&fixture.temp, 6, &fixture.server);
    let handle = observations.register(fresh).unwrap();
    wait("retained ACK replay and fresh progress", || {
        fixture
            .server
            .state()
            .events
            .iter()
            .any(|e| e.body.provenance.source_id == source.source_id)
    });
    node.shutdown();
    assert_eq!(handle.status(), Some(SourceStatus::Collecting));
    let log = log.lock().unwrap();
    assert!(
        log.iter().any(|line| {
            line.contains(&refused.source_id.to_string())
                && line.contains("Provenance")
                && line.contains(&fixture.packet.body.message_id.to_string())
                && line.contains(fixture.packet.body_digest.as_str())
                && line.contains(&format!("sequence {FIRST}..={LAST}"))
        }),
        "missing bounded orphan refusal evidence: {log:?}"
    );
    let state = fixture.server.state();
    assert_eq!(state.posts[1], state.posts[2]);
    assert_eq!(state.events.iter().filter(|e| e.body.provenance.source_id == fixture.canonical.source().unwrap().source_id).count(), 2);
    assert_eq!(state.through, LAST + 2);
    assert_eq!(state.events.len(), 4); // one refused, four admitted
    drop(state);
    fixture
        .open()
        .unwrap()
        .with_active(|store| {
            store.audit()?;
            assert_eq!(store.snapshot()?.acked, LAST + 2);
            assert_eq!(store.snapshot()?.queued, 0);
            Ok(())
        })
        .unwrap();
}

fn rewrite_first_event(root: &Path, edit: impl FnOnce(&mut Observation)) -> Vec<u8> {
    let db = Database::open(root.join("store/store.redb")).unwrap();
    let tx = db.begin_write().unwrap();
    let mut out = tx.open_table(OUTBOX).unwrap();
    let before = out.get(FIRST).unwrap().unwrap().value().to_vec();
    let event: ObservationRecord = serde_json::from_slice(&before).unwrap();
    let mut body = event.body;
    edit(&mut body);
    let event = ObservationRecord::seal(event.event_id, body).unwrap();
    let after = serde_json::to_vec(&event).unwrap();
    out.insert(FIRST, after.as_slice()).unwrap();
    drop(out);
    tx.open_table(IDS)
        .unwrap()
        .insert(
            event.event_id.as_bytes().as_slice(),
            serde_json::to_vec(&event.body_digest).unwrap().as_slice(),
        )
        .unwrap();
    adjust_meta(&tx, after.len() as i64 - before.len() as i64, true);
    tx.commit().unwrap();
    after
}

#[test]
fn retained_recovery_refuses_cross_source_unknown_keys_bindings_generations_and_parsers() {
    for mismatch in [
        "cross-native",
        "cross-registered",
        "unknown",
        "binding",
        "generation",
        "parser",
    ] {
        let fixture = Fixture::new();
        let other = fixture.canonical.source().unwrap();
        let bytes = rewrite_first_event(&fixture.root, |body| match mismatch {
            "cross-native" => body.provenance.native_session_key = other.native_session_key.clone(),
            "cross-registered" => {
                body.provenance.native_session_key = other.provenance_session_key().clone()
            }
            "unknown" => {
                body.provenance.native_session_key = Text::new("unregistered-native").unwrap()
            }
            "binding" => body.binding = other.binding,
            "generation" => body.provenance.source_generation = 2,
            "parser" => body.provenance.parser.digest = Digest::of(b"unregistered parser"),
            _ => unreachable!(),
        });
        for _ in 0..2 {
            let error = match fixture.open() {
                Ok(_) => panic!("accepted {mismatch}"),
                Err(error) => format!("{error:#}"),
            };
            assert!(error.contains("fact source scope"), "{mismatch}: {error}");
            assert!(
                error.contains(&format!("sequence {FIRST}")),
                "{mismatch}: {error}"
            );
            assert!(error.contains("recovery held"), "{mismatch}: {error}");
        }
        // Failed recovery never silently replaces or discards the evidence.
        let db = Database::open(fixture.root.join("store/store.redb")).unwrap();
        let tx = db.begin_read().unwrap();
        use redb::ReadableDatabase;
        assert_eq!(
            tx.open_table(OUTBOX)
                .unwrap()
                .get(FIRST)
                .unwrap()
                .unwrap()
                .value(),
            bytes
        );
    }
}

#[test]
fn retained_batch_http_refusal_replays_exact_receipt_and_keeps_other_source() {
    use aq_observation_store::HttpOwnerPeer;
    use std::io::Read;
    use std::net::TcpListener;
    let fixture = Fixture::new();
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let server = fixture.server.clone();
    let thread = std::thread::spawn(move || {
        let mut replies = Vec::new();
        for attempt in 0..2 {
            let (mut socket, _) = listener.accept().unwrap();
            socket
                .set_read_timeout(Some(Duration::from_secs(5)))
                .unwrap();
            let mut bytes = Vec::new();
            let (end, size) = loop {
                let mut buf = [0u8; 4096];
                let n = socket.read(&mut buf).unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&buf[..n]);
                if let Some(end) = bytes.windows(4).position(|b| b == b"\r\n\r\n") {
                    let header = String::from_utf8_lossy(&bytes[..end]);
                    assert!(header.starts_with("POST /v1/worker/observations/batch HTTP/1.1\r\n"));
                    let size = header
                        .lines()
                        .find_map(|l| {
                            l.split_once(':')
                                .filter(|(k, _)| k.eq_ignore_ascii_case("content-length"))
                                .map(|(_, v)| v.trim().parse::<usize>().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= end + 4 + size {
                        break (end, size);
                    }
                }
            };
            let packet: Packet = serde_json::from_slice(&bytes[end + 4..end + 4 + size]).unwrap();
            let reply = server.clone().batch(&packet).unwrap();
            replies.push(reply.clone());
            if attempt == 0 {
                continue;
            } // committed, HTTP reply lost
            let body = serde_json::to_vec(&reply).unwrap();
            write!(socket, "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nCache-Control: no-store\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len()).unwrap();
            socket.write_all(&body).unwrap();
        }
        assert_eq!(replies[0], replies[1]);
    });
    let peer = HttpOwnerPeer::for_node(
        &origin,
        NODE,
        &Uuid::new_v4().to_string(),
        &[],
        Duration::from_secs(5),
    )
    .unwrap();
    let intent = fixture.open().unwrap();
    assert!(peer.batch(&fixture.packet).is_err());
    drop(intent);
    let intent = fixture.open().unwrap();
    intent
        .with_active(|store| {
            let packet = store.prepare()?.unwrap();
            assert_eq!(packet, fixture.packet);
            let reply = peer.batch(&packet)?;
            assert_eq!(reply.refused_sources[0].reason, RefusalReason::Provenance);
            store.acknowledge(&reply.receipt)?;
            store.acknowledge(&reply.receipt)?;
            store.audit()?;
            assert_eq!(store.snapshot()?.acked, LAST);
            Ok(())
        })
        .unwrap();
    thread.join().unwrap();
    assert_eq!(fixture.server.state().events.len(), 2);
    let state = fixture.server.state();
    assert_eq!(state.posts[1], state.posts[2]);
}

#[test]
fn retained_catalog_is_preserved_and_unknown_or_mismatched_markers_stay_refused() {
    let fixture = Fixture::new();
    let marker = fixture.root.join("store/store.format");
    let before = std::fs::read(&marker).unwrap();
    let intent = fixture.open().unwrap();
    let fingerprint = intent
        .with_active(|store| store.audit_fingerprint())
        .unwrap();
    drop(intent);
    let intent = fixture.open().unwrap();
    assert_eq!(
        intent
            .with_active(|store| store.audit_fingerprint())
            .unwrap(),
        fingerprint
    );
    drop(intent);
    assert_eq!(std::fs::read(&marker).unwrap(), before);

    // A current known marker cannot stand in for the retained metadata's
    // different catalog, even though each is individually supported.
    let current_root = fixture.temp.path().join("current");
    drop(aq_observation_store::Store::create(&current_root, Limits::fixture()).unwrap());
    let current = std::fs::read(current_root.join("store.format")).unwrap();
    assert_ne!(current, before);
    std::fs::write(&marker, current).unwrap();
    assert!(fixture.open().is_err());

    let unknown = Digest::of(b"unknown format-5 catalog");
    stamp_catalog(&fixture.root, unknown.as_str());
    let db_before = std::fs::read(fixture.root.join("store/store.redb")).unwrap();
    let error = match fixture.open() {
        Ok(_) => panic!("unknown catalog accepted"),
        Err(e) => e.to_string(),
    };
    assert!(
        error.contains("unknown store format/control catalog"),
        "{error}"
    );
    assert_eq!(
        std::fs::read(fixture.root.join("store/store.redb")).unwrap(),
        db_before
    );
}

#[test]
fn retained_native_key_requires_the_original_generation_one_registration() {
    for change in ["generation", "registered-key"] {
        let fixture = Fixture::new();
        let id = fixture.legacy.source().unwrap().source_id;
        edit_registration(&fixture.root, id, |row| {
            if change == "generation" {
                row.source.generation = 2;
                row.generations.push(2);
                row.engine.as_mut().unwrap().context.source.generation = 2;
            } else {
                row.source.registered_session_key =
                    Some(Text::new("unproven-registration").unwrap());
                row.engine
                    .as_mut()
                    .unwrap()
                    .context
                    .source
                    .registered_session_key = row.source.registered_session_key.clone();
            }
        });
        let error = match fixture.open() {
            Ok(_) => panic!("unproven registration accepted"),
            Err(e) => e.to_string(),
        };
        assert!(
            error.contains("fact source scope") && error.contains("key=false"),
            "{change}: {error}"
        );
    }
}

#[test]
fn retained_unknown_server_enrollment_is_a_separate_explicit_disposition() {
    let fixture = Fixture::new();
    let id = fixture.legacy.source().unwrap().source_id;
    fixture.server.state().enrolled.remove(&id);
    let reply = fixture.server.clone().batch(&fixture.packet).unwrap();
    assert_eq!(reply.refused_sources.len(), 1);
    assert_eq!(reply.refused_sources[0].source_id, id);
    assert_eq!(
        reply.refused_sources[0].reason,
        RefusalReason::UnknownSource
    );
    assert_eq!(
        fixture.server.clone().batch(&fixture.packet).unwrap(),
        reply
    );
    let intent = fixture.open().unwrap();
    intent
        .with_active(|store| {
            store.acknowledge(&reply.receipt)?;
            store.audit()?;
            assert_eq!(store.snapshot()?.acked, LAST);
            Ok(())
        })
        .unwrap();
    // Server enrollment was not created or repaired by opening the local store.
    assert!(!fixture.server.state().enrolled.contains_key(&id));
}
