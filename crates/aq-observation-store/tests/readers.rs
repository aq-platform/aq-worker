#[allow(dead_code)]
mod support;
use aq_lifecycle_protocol::*;
use aq_observation::{source::SourceFile, spool::OverflowPolicy};
use aq_observation_engine::{self as engine, framing::Frame};
use aq_observation_store::{Limits, Store};
use std::io::Write;
use uuid::Uuid;
fn source() -> engine::Source {
    serde_json::from_value(serde_json::to_value(support::source(8)).unwrap()).unwrap()
}
fn fixture(temp: &tempfile::TempDir, bytes: &[u8]) -> (Store, SourceFile, std::path::PathBuf) {
    fixture_with_source(temp, bytes, source())
}
fn fixture_with_source(
    temp: &tempfile::TempDir,
    bytes: &[u8],
    src: engine::Source,
) -> (Store, SourceFile, std::path::PathBuf) {
    let native = temp.path().join("native");
    std::fs::create_dir(&native).unwrap();
    let path = native.join("native.jsonl");
    std::fs::write(&path, bytes).unwrap();
    let permit = SourceFile::inspect(
        Uuid::from_u128(8),
        &native,
        "native.jsonl",
        Text::new("native-fixture").unwrap(),
    )
    .unwrap();
    let file = SourceFile::open(permit.clone()).unwrap();
    let store = Store::create(&temp.path().join("rows"), Limits::fixture()).unwrap();
    store.attach_file_engine(src, 4096, permit).unwrap();
    (store, file, path)
}
#[test]
fn file_partial_idle_poll_restart_and_oversized_source_keep_explicit_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let raw = support::row(1);
    let (partial, tail) = raw.split_at(raw.len() - 2);
    let (store, file, path) = fixture(&temp, partial);
    store.monitor().reset();
    let result = store
        .collect_file(Uuid::from_u128(8), &file, 100, OverflowPolicy::Hold)
        .unwrap();
    assert_eq!(result.consumed_bytes, 0);
    assert_eq!(store.monitor().stats().syncs, 0);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(tail)
        .unwrap();
    let result = store
        .collect_file(Uuid::from_u128(8), &file, 101, OverflowPolicy::Hold)
        .unwrap();
    assert_eq!(result.consumed_bytes, raw.len() as u64);
    assert_eq!(result.facts_added, 1);
    assert!(
        store
            .source(Uuid::from_u128(8))
            .unwrap()
            .reader
            .unwrap()
            .cursor
            .anchor
            .is_some()
    );
    drop(store);
    let store = Store::open(&temp.path().join("rows"), Limits::fixture()).unwrap();
    assert_eq!(
        store
            .collect_file(Uuid::from_u128(8), &file, 102, OverflowPolicy::Hold)
            .unwrap()
            .consumed_bytes,
        0
    );
    let block = vec![b'x'; engine::framing::MAX_RECORD_BYTES];
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&block)
        .unwrap();
    let result = store
        .collect_file(Uuid::from_u128(8), &file, 103, OverflowPolicy::Hold)
        .unwrap();
    assert_eq!(result.facts_added, 1);
    assert!(
        store
            .source(Uuid::from_u128(8))
            .unwrap()
            .reader
            .unwrap()
            .discarding
    );
    store.audit().unwrap();
}
#[test]
fn file_generation_identity_and_bounded_anchor_changes_report_durable_gaps_without_retarget() {
    let temp = tempfile::tempdir().unwrap();
    let raw = support::row(1);
    let (store, file, path) = fixture(&temp, &raw);
    store
        .collect_file(Uuid::from_u128(8), &file, 100, OverflowPolicy::Hold)
        .unwrap();
    std::fs::write(&path, b"short").unwrap();
    let change = store
        .collect_file(Uuid::from_u128(8), &file, 101, OverflowPolicy::Hold)
        .unwrap();
    assert_eq!(change.consumed_bytes, 0);
    assert_eq!(change.facts_added, 1);
    assert!(change.blocked);
    assert_eq!(
        store
            .collect_file(Uuid::from_u128(8), &file, 102, OverflowPolicy::Hold)
            .unwrap()
            .facts_added,
        0
    );
    std::fs::rename(&path, temp.path().join("old.jsonl")).unwrap();
    std::fs::write(&path, &raw).unwrap();
    assert_eq!(
        store
            .collect_file(Uuid::from_u128(8), &file, 103, OverflowPolicy::Hold)
            .unwrap()
            .facts_added,
        0
    );
    assert!(
        store
            .collect_frame(
                Uuid::from_u128(8),
                &Frame {
                    start: raw.len() as u64,
                    bytes: raw.clone(),
                    oversized: false
                },
                104
            )
            .is_err()
    );
    let new = SourceFile::inspect(
        Uuid::from_u128(8),
        path.parent().unwrap(),
        "native.jsonl",
        Text::new("native-fixture").unwrap(),
    )
    .unwrap();
    assert!(store.attach_file_engine(source(), 4096, new).is_err());
    drop(store);
    let store = Store::open(&temp.path().join("rows"), Limits::fixture()).unwrap();
    assert_eq!(store.snapshot().unwrap().queued, 2);
    store.audit().unwrap();
}
#[test]
fn first_rotation_reports_one_control_gap_and_holds_until_owner_generation() {
    let temp = tempfile::tempdir().unwrap();
    let raw = support::row(1);
    let (store, file, path) = fixture(&temp, &raw);
    std::fs::rename(&path, temp.path().join("old-native")).unwrap();
    std::fs::write(&path, &raw).unwrap();
    let gap = store
        .collect_file(Uuid::from_u128(8), &file, 100, OverflowPolicy::Hold)
        .unwrap();
    assert_eq!(gap.facts_added, 1);
    assert!(gap.blocked);
    assert_eq!(gap.consumed_bytes, 0);
    let row = store.source(Uuid::from_u128(8)).unwrap();
    assert_eq!(
        row.hold,
        Some(aq_observation_store::HoldReason::SourceChange)
    );
    assert_eq!(row.last_control_sequence, Some(1));
    assert_eq!(
        store
            .collect_file(row.source.source_id, &file, 101, OverflowPolicy::Hold)
            .unwrap()
            .facts_added,
        0
    );
    store.audit().unwrap();
}

#[test]
fn foreign_handles_symlinks_and_root_replacement_refuse_original_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let raw = support::row(1);
    let (store, file, path) = fixture(&temp, &raw);
    let mut foreign = file.permit().clone();
    foreign.native_session_key = Text::new("foreign-key").unwrap();
    let other = SourceFile::open(foreign).unwrap();
    assert!(
        store
            .collect_file(Uuid::from_u128(8), &other, 100, OverflowPolicy::Hold)
            .is_err()
    );
    std::fs::rename(&path, temp.path().join("held.jsonl")).unwrap();
    std::os::unix::fs::symlink(temp.path().join("held.jsonl"), &path).unwrap();
    assert!(
        store
            .collect_file(Uuid::from_u128(8), &file, 101, OverflowPolicy::Hold)
            .is_err()
    );
    assert_eq!(store.source(Uuid::from_u128(8)).unwrap().cursor, 0);
    let root = path.parent().unwrap();
    std::fs::rename(root, temp.path().join("old-native-root")).unwrap();
    std::fs::create_dir(root).unwrap();
    std::fs::write(root.join("native.jsonl"), raw).unwrap();
    let changed = store
        .collect_file(Uuid::from_u128(8), &file, 102, OverflowPolicy::Hold)
        .unwrap();
    assert_eq!(changed.facts_added, 1);
    assert_eq!(changed.consumed_bytes, 0);
    store.audit().unwrap();
}
struct Owner;
impl aq_observation_store::SourceAuthority for Owner {
    fn admit_generation(
        &self,
        plan: &aq_observation_store::FileGenerationPlan,
    ) -> anyhow::Result<()> {
        admit_scope(plan.source_id, &plan.binding, "source")
    }
    fn admit_history(&self, plan: &aq_observation_store::HistoryBoundary) -> anyhow::Result<()> {
        admit_scope(plan.source_id, &plan.binding, "history")
    }
}
fn checkpoint(name: &str) -> ArtifactRef {
    ArtifactRef {
        id: Text::new(name).unwrap(),
        version: Text::new("1").unwrap(),
        digest: Digest::of(name.as_bytes()),
    }
}
#[test]
fn explicit_generation_retains_native_identity_and_requires_owner_history_boundary() {
    let temp = tempfile::tempdir().unwrap();
    let raw = support::row(1);
    let (store, file, path) = fixture(&temp, &raw);
    store
        .collect_file(Uuid::from_u128(8), &file, 100, OverflowPolicy::Hold)
        .unwrap();
    std::fs::rename(&path, temp.path().join("old-native.jsonl")).unwrap();
    std::fs::write(&path, &raw).unwrap();
    let permit = SourceFile::inspect(
        Uuid::from_u128(8),
        path.parent().unwrap(),
        "native.jsonl",
        Text::new("native-fixture").unwrap(),
    )
    .unwrap();
    let plan = aq_observation_store::FileGenerationPlan {
        operation_id: Uuid::from_u128(500),
        source_id: Uuid::from_u128(8),
        binding: support::binding(),
        expected_generation: 1,
        new_generation: 2,
        parser: source().parser(),
        new_permit: permit.clone(),
        owner_checkpoint: checkpoint("synthetic-current-host-source-generation"),
    };
    let verified =
        aq_observation_store::VerifiedFileGeneration::verify(plan.clone(), &Owner).unwrap();
    store.adopt_file_generation(&verified, 101).unwrap();
    let after = store.snapshot().unwrap();
    store.adopt_file_generation(&verified, 101).unwrap();
    assert_eq!(store.snapshot().unwrap(), after);
    let new = SourceFile::open(permit).unwrap();
    let replay = store
        .collect_file(Uuid::from_u128(8), &new, 102, OverflowPolicy::Hold)
        .unwrap();
    assert_eq!(replay.facts_added, 0);
    assert!(
        store
            .source(Uuid::from_u128(8))
            .unwrap()
            .engine
            .unwrap()
            .context
            .history_replay
    );
    finish_history(&store, raw.len() as u64);
    std::fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(&support::row(2))
        .unwrap();
    assert_eq!(
        store
            .collect_file(Uuid::from_u128(8), &new, 103, OverflowPolicy::Hold)
            .unwrap()
            .facts_added,
        1
    );
    store.audit().unwrap();
    drop(store);
    let store = Store::open(&temp.path().join("rows"), Limits::fixture()).unwrap();
    assert_eq!(
        store.source(Uuid::from_u128(8)).unwrap().source.generation,
        2
    );
    assert_eq!(store.snapshot().unwrap().queued, 3);
}

fn admit_scope(id: Uuid, binding: &Binding, kind: &str) -> anyhow::Result<()> {
    anyhow::ensure!(
        id == Uuid::from_u128(8) && binding == &support::binding(),
        "fixture owner refused {kind}"
    );
    Ok(())
}

fn finish_history(store: &Store, cursor: u64) {
    let boundary = aq_observation_store::HistoryBoundary {
        operation_id: Uuid::from_u128(501),
        source_id: Uuid::from_u128(8),
        binding: support::binding(),
        generation: 2,
        cursor,
        checkpoint: checkpoint("synthetic-authenticated-native-history-end"),
    };
    let verified = aq_observation_store::VerifiedHistoryBoundary::verify(boundary, &Owner).unwrap();
    store.finish_file_history(&verified).unwrap();
    store.finish_file_history(&verified).unwrap();
}

fn codex_fixture(
    temp: &tempfile::TempDir,
    bytes: &[u8],
) -> (Store, SourceFile, std::path::PathBuf) {
    let mut src = source();
    src.format = engine::Format::CodexRollout67f0994;
    fixture_with_source(temp, bytes, src)
}

fn codex_setup() -> String {
    format!(
        "{{\"type\":\"session_meta\",\"payload\":{{\"id\":\"native-fixture\",\"cli_version\":\"{}\"}}}}\n{}\n",
        aq_harness_catalog::CODEX_CLI_VERSION,
        r#"{"type":"turn_context","payload":{"model":"model-a"}}"#
    )
}

fn codex_row(bytes: usize, command: bool) -> String {
    let (head, tail) = if command {
        (
            r#"{"type":"event_msg","payload":{"type":"item_completed","item":{"type":"CommandExecution","id":"call","aggregated_output":""#,
            r#""}}}"#,
        )
    } else if bytes > 1_000_000 {
        (
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"call","output":[{"type":"input_image","image_url":"data:image/png;base64,"#,
            r#""}]}}"#,
        )
    } else {
        (
            r#"{"type":"response_item","payload":{"type":"function_call_output","call_id":"call","output":""#,
            r#""}}"#,
        )
    };
    format!(
        "{head}{}{tail}\n",
        "x".repeat(bytes - head.len() - tail.len() - 1)
    )
}

fn token_count(calls: u64) -> String {
    let sample = |n: u64| {
        serde_json::json!({"input_tokens":100*n,"output_tokens":20*n,"total_tokens":120*n,
        "cached_input_tokens":10*n,"cache_write_input_tokens":0,"reasoning_output_tokens":5*n})
    };
    format!(
        "{}\n",
        serde_json::json!({"type":"event_msg","payload":{"type":"token_count","info":{
            "last_usage_includes_reasoning":true,"last_token_usage":sample(1),"total_token_usage":sample(calls)
        }}})
    )
}

#[test]
fn large_codex_command_and_tool_output_do_not_break_verified_usage() {
    let id = Uuid::from_u128(8);
    for (command_size, output_size) in [(68_271, 38_678), (31_000, 4_039_503)] {
        let temp = tempfile::tempdir().unwrap();
        let command = codex_row(command_size, true);
        let output = codex_row(output_size, false);
        let prefix = codex_setup() + &token_count(1) + &command;
        let stream = prefix.clone() + &output + &token_count(2);
        let (store, file, _) = codex_fixture(&temp, stream.as_bytes());
        let mut bytes = 0;
        for _ in 0..32 {
            let frame = store
                .collect_file(id, &file, 100, OverflowPolicy::Hold)
                .unwrap();
            bytes += frame.consumed_bytes;
            if frame.consumed_bytes == 0 {
                break;
            }
        }
        assert_eq!(bytes, stream.len() as u64);
        let packet = store.prepare().unwrap().unwrap();
        let Message::Batch(batch) = packet.body.message else {
            panic!()
        };
        assert_eq!(batch.events.len(), 3);
        assert!(batch.events[0].body.kind.is_usage());
        assert!(batch.events[2].body.kind.is_usage());
        let tool = &batch.events[1].body;
        assert!(matches!(tool.kind, ObservationKind::ToolResult { .. }));
        assert_eq!(
            tool.provenance.cursor,
            SourceCursor::Bytes {
                start: prefix.len() as u64,
                end: (prefix.len() + output.len()) as u64
            }
        );
        assert_eq!(
            tool.provenance.raw_record,
            RawRecordEvidence::Available {
                digest: Digest::of(output.as_bytes()),
                byte_length: output.len() as u64
            }
        );
        store.audit().unwrap();
    }
}

#[test]
fn unfinished_large_tool_record_restarts_at_the_same_cursor() {
    let temp = tempfile::tempdir().unwrap();
    let id = Uuid::from_u128(8);
    let prefix = codex_setup();
    let record = codex_row(engine::MAX_CODEX_TOOL_RECORD_BYTES, false);
    let split = record.len() - 1;
    let (store, file, path) = codex_fixture(&temp, (prefix.clone() + &record[..split]).as_bytes());
    let collect = |s: &Store| {
        s.collect_file(id, &file, 100, OverflowPolicy::Hold)
            .unwrap()
    };
    assert_eq!(collect(&store).consumed_bytes, prefix.len() as u64);
    let partial = collect(&store);
    assert!(partial.blocked);
    assert_eq!((partial.consumed_bytes, partial.facts_added), (0, 0));
    assert_eq!(store.source(id).unwrap().cursor, prefix.len() as u64);
    drop(store);
    let store = Store::open(&temp.path().join("rows"), Limits::fixture()).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(path)
        .unwrap()
        .write_all(&record.as_bytes()[split..])
        .unwrap();
    let complete = collect(&store);
    assert_eq!(
        (complete.consumed_bytes, complete.facts_added),
        (record.len() as u64, 1)
    );
    assert_eq!(collect(&store).consumed_bytes, 0);
    store.audit().unwrap();
}

#[test]
fn a_record_larger_than_the_codex_bound_still_reports_loss() {
    let temp = tempfile::tempdir().unwrap();
    let id = Uuid::from_u128(8);
    let prefix = codex_setup();
    let bytes = prefix.clone() + &codex_row(engine::MAX_CODEX_TOOL_RECORD_BYTES + 1, false);
    let next = codex_row(68_271, false);
    let (store, file, _) = codex_fixture(&temp, (bytes.clone() + &next).as_bytes());
    let collect = || {
        store
            .collect_file(id, &file, 100, OverflowPolicy::Hold)
            .unwrap()
    };
    assert_eq!(collect().consumed_bytes, prefix.len() as u64);
    let overflow = collect();
    assert_eq!(
        overflow.consumed_bytes,
        engine::framing::MAX_READ_BYTES as u64
    );
    assert!(store.source(id).unwrap().reader.unwrap().discarding);
    let Message::Batch(batch) = store.prepare().unwrap().unwrap().body.message else {
        panic!()
    };
    assert!(batch.events.iter().all(|e| matches!(
        e.body.kind,
        ObservationKind::Gap {
            reason: GapReason::Malformed,
            ..
        }
    )));
    for _ in 0..20 {
        if !store.source(id).unwrap().reader.unwrap().discarding {
            break;
        }
        assert!(collect().consumed_bytes > 0);
    }
    assert_eq!(store.source(id).unwrap().cursor, bytes.len() as u64);
    let result = collect();
    assert_eq!(
        (result.consumed_bytes, result.facts_added),
        (next.len() as u64, 1)
    );
    store.audit().unwrap();
}
