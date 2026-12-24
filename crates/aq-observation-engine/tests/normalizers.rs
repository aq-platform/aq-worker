#[path = "../../aq-observation/tests/normalizers/antigravity.rs"]
mod antigravity;
#[path = "normalizers/codex.rs"]
mod codex;
#[path = "normalizers/framing.rs"]
mod frame_tests;
mod support;
use aq_observation_engine::{framing::*, lifecycle::*, *};
use serde_json::{Value, json};
use support::Normalizer;
use uuid::Uuid;
fn fixtures() -> Value {
    serde_json::from_str(include_str!("fixtures/native-synthetic.json")).unwrap()
}
fn source(format: Format) -> Source {
    Source{binding:serde_json::from_value(json!({"project_id":Uuid::from_u128(1),"task_id":Uuid::from_u128(2),"lineage_id":Uuid::from_u128(3),"attempt_id":Uuid::from_u128(4),"attempt_generation":1,"session":{"kind":"remote","node_id":Uuid::from_u128(5),"boot_id":Uuid::from_u128(6),"session_id":Uuid::from_u128(7),"attempt_id":Uuid::from_u128(4),"assignment_generation":1}})).unwrap(),source_id:Uuid::from_u128(8),generation:1,native_session_key:Text::new("native-fixture").unwrap(),format,provider:Text::new("fixture-provider").unwrap(),account_reference:Text::new("fixture-logical-account").unwrap(), registered_session_key: None}
}
fn apply(state: &mut Normalizer, value: &Value) -> Vec<ObservationRecord> {
    let mut bytes = serde_json::to_vec(value).unwrap();
    bytes.push(b'\n');
    let frame = Frame {
        start: 0,
        bytes,
        oversized: false,
    };
    let (next, events) = state.apply(&frame, 100).unwrap();
    *state = next;
    for event in &events {
        event.validate().unwrap();
    }
    events
}
fn usages(events: &[ObservationRecord]) -> Vec<&Usage> {
    events
        .iter()
        .filter_map(|v| {
            if let ObservationKind::Usage { usage } = &v.body.kind {
                Some(usage.as_ref())
            } else {
                None
            }
        })
        .collect()
}
#[test]
fn codex_current_cli_session_preserves_messages_turns_and_per_call_usage() {
    // Sanitized rollout written by the actual selected CLI against a scripted local
    // Responses endpoint (two calls; usage 100/10/7/1, then 200/20/14/2).
    let rows: Vec<Value> =
        include_str!("../../aq-worker/tests/fixtures/codex-offline-0.180.0.jsonl")
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
    let mut src = source(Format::CodexRollout67f0994);
    src.native_session_key = Text::new(rows[0]["payload"]["id"].as_str().unwrap()).unwrap();
    // Version bumps need a new native replay and parser review. The parser
    // digest covers format code, whereas CLI selection lives in the catalog.
    let selected = aq_harness_catalog::CODEX_CLI_VERSION;
    assert_eq!(rows[0]["payload"]["cli_version"], selected);
    let pair = format!("{selected}:{}", src.parser().digest.as_str());
    assert_eq!(
        Digest::of(pair.as_bytes()).as_str(),
        "ea688dacd9ec2e31a4e04e40b91f8d44e7d47b0c9b6df8e70449fe0ffd550b81",
        "requalify the selected Codex CLI and parser against native usage before updating this pair"
    );
    let mut state = Normalizer::new(src, 128).unwrap();
    let events: Vec<_> = rows.iter().flat_map(|row| apply(&mut state, row)).collect();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e.body.kind, ObservationKind::Gap { .. }))
    );
    let roles: Vec<_> = events
        .iter()
        .filter_map(|e| match &e.body.kind {
            ObservationKind::TextReference { role, .. } => Some(role.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(roles, [TextRole::User, TextRole::Assistant]);
    let boundaries: Vec<_> = events
        .iter()
        .filter_map(|e| match e.body.kind {
            ObservationKind::TurnBoundary { in_turn } => Some(in_turn),
            _ => None,
        })
        .collect();
    assert_eq!(boundaries, [true, false]);
    let usage = usages(&events);
    assert_eq!(usage.len(), 2);
    for (call, scale) in usage.iter().zip([1, 2]) {
        assert_eq!(call.call.model.as_str(), "gpt-6.3-astra");
        assert_eq!(call.basis, CounterBasis::PerCall);
        assert_eq!(call.counters.input, Counter::Known { value: 100 * scale });
        assert_eq!(call.counters.output, Counter::Known { value: 7 * scale });
        assert_eq!(
            call.counters.cache_read,
            Counter::Known { value: 10 * scale }
        );
        assert_eq!(call.counters.cache_write, Counter::Known { value: 0 });
        assert_eq!(call.counters.reasoning, Counter::Known { value: scale });
    }
}

#[test]
fn codex_cumulative_native_counts_unknown_zero_and_repeated_last_are_distinct() {
    let mut s = Normalizer::new(source(Format::CodexRollout67f0994), 128).unwrap();
    let rows = fixtures()["codex"].as_array().unwrap().clone();
    assert!(apply(&mut s, &rows[0]).is_empty());
    assert!(apply(&mut s, &rows[1]).is_empty());
    let first = apply(&mut s, &rows[2]);
    let usage = usages(&first)[0];
    let counters = &usage.counters;
    assert_eq!(
        (&counters.input, &counters.cache_read),
        (
            &Counter::Known { value: 100 },
            &Counter::Known { value: 25 }
        )
    );
    assert!(matches!(counters.cache_write, Counter::Unknown { .. }));
    assert!(matches!(
        usage.basis,
        CounterBasis::Cumulative {
            counter_generation: 1,
            ..
        }
    ));
    assert!(matches!(usage.cost, Cost::Unknown { .. }));
    let mut repeated = rows[2].clone();
    repeated["payload"]["info"]["last_token_usage"]["input_tokens"] = 999.into();
    assert!(
        apply(&mut s, &repeated).is_empty(),
        "quota-only reemit cannot rebill last usage"
    );
    let next = apply(&mut s, &rows[3]);
    assert_eq!(
        usages(&next)[0].counters.input,
        Counter::Known { value: 150 }
    );
    assert!(
        usages(&next)[0].correction_of.is_none(),
        "a new cumulative snapshot does not retract its predecessor"
    );
}
#[test]
fn codex_recorded_stream_keeps_models_and_deltas_sum_to_final_totals() {
    // Sanitized recorded CLI 0.166.0 rollout, shared with the worker adapter tests.
    let rows: Vec<Value> = include_str!("../../aq-worker/tests/fixtures/codex-real-0.166.0.jsonl")
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    let mut src = source(Format::CodexRollout67f0994);
    src.native_session_key = Text::new(rows[0]["payload"]["id"].as_str().unwrap()).unwrap();
    let mut s = Normalizer::new(src, 128).unwrap();
    let mut previous = [0u64; 5];
    let mut summed_deltas = [0u64; 5];
    let fields = [
        "input_tokens",
        "cached_input_tokens",
        "cache_write_input_tokens",
        "output_tokens",
        "reasoning_output_tokens",
    ];
    let mut usage_count = 0;
    let mut offset = 0;
    for row in &rows {
        let mut bytes = serde_json::to_vec(row).unwrap();
        bytes.push(b'\n');
        let frame = Frame {
            start: offset,
            bytes,
            oversized: false,
        };
        offset = frame.end().unwrap();
        let (next, events) = s.apply(&frame, 100).unwrap();
        s = next;
        for event in &events {
            event.validate().unwrap();
        }
        for usage in usages(&events) {
            usage_count += 1;
            assert_eq!(usage.call.model.as_str(), "gpt-6.1-sol");
            assert!(matches!(
                usage.basis,
                CounterBasis::Cumulative {
                    counter_generation: 1,
                    ..
                }
            ));
            let counters = &usage.counters;
            for (index, counter) in [
                &counters.input,
                &counters.cache_read,
                &counters.cache_write,
                &counters.output,
                &counters.reasoning,
            ]
            .iter()
            .enumerate()
            {
                let Counter::Known { value } = counter else {
                    panic!("recorded counter must be known")
                };
                let delta = value.checked_sub(previous[index]).unwrap();
                assert_eq!(
                    delta,
                    row["payload"]["info"]["last_token_usage"][fields[index]]
                        .as_u64()
                        .unwrap()
                );
                summed_deltas[index] += delta;
                previous[index] = *value;
            }
        }
        // Inject harmless future event subtypes between recorded snapshots.
        assert!(
            apply(
                &mut s,
                &json!({"type":"event_msg","payload":{"type":"future_auxiliary_event"}})
            )
            .is_empty()
        );
        assert!(!s.context_gap);
    }
    assert_eq!(usage_count, 4);
    let total = &rows.last().unwrap()["payload"]["info"]["total_token_usage"];
    let final_totals = fields.map(|key| total[key].as_u64().unwrap());
    assert_eq!(summed_deltas, final_totals);
    assert_eq!(summed_deltas, [115950, 85760, 0, 1060, 66]);
}

#[test]
fn codex_0_166_auxiliary_rollout_rows_preserve_model_attribution() {
    let mut s = Normalizer::new(source(Format::CodexRollout67f0994), 128).unwrap();
    let rows = fixtures()["codex"].as_array().unwrap().clone();
    apply(&mut s, &rows[0]);
    apply(&mut s, &rows[1]);
    let mut gaps = Vec::new();
    for auxiliary in [
        json!({"type":"world_state","payload":{"full":true,"state":{}}}),
        json!({"type":"token_usage_record","payload":{
            "usage":{"input_tokens":100},"thread_token_usage":{"input_tokens":100}
        }}),
    ] {
        gaps.extend(apply(&mut s, &auxiliary));
    }
    let out = apply(&mut s, &rows[2]);
    assert_eq!(usages(&out)[0].call.model.as_str(), "model-a");
    assert!(
        gaps.is_empty(),
        "auxiliary rows emit neither usage nor gaps"
    );
}

#[test]
fn codex_model_context_recovers_after_malformed_or_unsupported_record() {
    for lost_context in [
        json!(null),
        json!({"type":"future_rollout_record","payload":{"type":"unknown"}}),
    ] {
        let mut s = Normalizer::new(source(Format::CodexRollout67f0994), 128).unwrap();
        let rows = fixtures()["codex"].as_array().unwrap().clone();
        apply(&mut s, &rows[0]);
        apply(&mut s, &rows[1]);
        assert!(
            apply(&mut s, &lost_context)
                .iter()
                .any(|event| matches!(event.body.kind, ObservationKind::Gap { .. }))
        );
        assert!(s.context_gap && s.model.is_none());
        apply(&mut s, &json!({"type":"turn_context","payload":{}}));
        assert!(
            s.context_gap,
            "context without a model cannot restore attribution"
        );
        let out = apply(&mut s, &rows[2]);
        assert_eq!(
            usages(&out)[0].call.model.as_str(),
            "unattributed:source-gap"
        );
        apply(&mut s, &rows[1]);
        assert!(!s.context_gap);
        let out = apply(&mut s, &rows[3]);
        assert_eq!(usages(&out)[0].call.model.as_str(), "model-a");
    }
}

#[test]
fn cumulative_reset_and_mixed_model_attribution_never_invent_delta_or_invoice() {
    let mut s = Normalizer::new(source(Format::CodexRollout67f0994), 128).unwrap();
    let rows = fixtures()["codex"].as_array().unwrap().clone();
    for r in &rows {
        apply(&mut s, r);
    }
    apply(
        &mut s,
        &json!({"type":"turn_context","payload":{"model":"model-b"}}),
    );
    let mut changed = rows[3].clone();
    changed["payload"]["info"]["total_token_usage"]["input_tokens"] = 200.into();
    let out = apply(&mut s, &changed);
    assert_eq!(
        usages(&out)[0].call.model.as_str(),
        "unattributed:mixed-model-cumulative"
    );
    assert!(
        out.iter()
            .any(|v| matches!(v.body.kind, ObservationKind::Gap { .. }))
    );
    let mut reset = rows[2].clone();
    reset["payload"]["info"]["total_token_usage"] = json!({"input_tokens":3,"output_tokens":1,"cached_input_tokens":0,"reasoning_output_tokens":0});
    let out = apply(&mut s, &reset);
    assert!(matches!(
        usages(&out)[0].basis,
        CounterBasis::Cumulative {
            counter_generation: 2,
            ..
        }
    ));
    assert!(out.iter().any(|v| matches!(
        v.body.kind,
        ObservationKind::Gap {
            reason: GapReason::ReplayUnavailable,
            ..
        }
    )));
}
#[test]
fn claude_call_chunks_dedupe_and_corrections_reference_known_prior_fact() {
    let mut s = Normalizer::new(source(Format::ClaudeV1Jsonl9a9b8e8), 128).unwrap();
    let rows = fixtures()["claude"].as_array().unwrap().clone();
    let first = apply(&mut s, &rows[0]);
    let prior = first.iter().find(|e| e.body.kind.is_usage()).unwrap();
    assert!(usages(&apply(&mut s, &rows[1])).is_empty());
    let changed = apply(&mut s, &rows[2]);
    let correction = usages(&changed)[0];
    assert_eq!(
        (&correction.counters.output, &correction.counters.reasoning),
        (
            &Counter::Known { value: 8 },
            &Counter::Unknown {
                reason: UnknownReason::Unsupported
            }
        )
    );
    assert_eq!(
        correction.correction_of,
        Some(EventRef {
            event_id: prior.event_id,
            digest: prior.body_digest.clone()
        })
    );
    assert!(
        apply(&mut s, &rows[0]).is_empty(),
        "historical exact record cannot rollback corrected usage"
    );
}
#[test]
fn historical_changed_usage_is_gap_not_new_charge_or_budget_reset() {
    let mut s = Normalizer::new(source(Format::ClaudeV1Jsonl9a9b8e8), 128).unwrap();
    let rows = fixtures()["claude"].as_array().unwrap().clone();
    apply(&mut s, &rows[0]);
    s.begin_history_replay();
    let out = apply(&mut s, &rows[2]);
    assert!(usages(&out).is_empty());
    assert!(
        out.iter()
            .any(|v| matches!(v.body.kind, ObservationKind::Gap { .. }))
    );
    s.finish_history_replay();
    let out = apply(&mut s, &rows[2]);
    assert_eq!(usages(&out)[0].counters.output, Counter::Known { value: 8 });
}
#[test]
fn gemini_patch_rewind_and_replay_keep_mutation_provenance_without_raw_content() {
    let mut s = Normalizer::new(source(Format::GeminiRecording6814e00), 128).unwrap();
    let rows = fixtures()["gemini"].as_array().unwrap().clone();
    apply(&mut s, &rows[0]);
    let first = apply(&mut s, &rows[1]);
    assert_eq!(
        usages(&first)[0].counters.cache_read,
        Counter::Known { value: 0 }
    );
    assert!(matches!(
        usages(&first)[0].counters.cache_write,
        Counter::Unknown { .. }
    ));
    let patch = apply(&mut s, &rows[2]);
    assert!(usages(&patch).is_empty());
    assert!(!s.mutations[0].prior_events.is_empty());
    let retained = serde_json::to_string(&s).unwrap();
    assert!(!retained.contains("synthetic patched text"));
    assert!(!retained.contains("synthetic assistant text"));
    apply(&mut s, &rows[3]);
    assert!(s.display_order.is_empty());
    assert!(!s.seen.is_empty());
    assert!(
        usages(&apply(&mut s, &rows[1])).is_empty(),
        "rewind never undoes incurred usage"
    );
    let out = apply(
        &mut s,
        &json!({"$patch":{"id":"gemini-a","tokens":{"input":999}}}),
    );
    assert!(out.iter().any(|v| matches!(
        v.body.kind,
        ObservationKind::Gap {
            reason: GapReason::UnsupportedFormat,
            ..
        }
    )));
    assert_eq!(
        s.mutations.last().unwrap().operation.as_str(),
        "unsupported-patch"
    );
}
#[test]
fn opencode_public_dto_preserves_all_native_usage_but_cost_has_no_invoice_receipt() {
    let s = Normalizer::new(source(Format::OpenCodeSessionDto6c24ec9), 128).unwrap();
    assert!(
        s.clone()
            .bind_scoped_record_channel("other-session")
            .is_err()
    );
    let mut s = s.bind_scoped_record_channel("native-fixture").unwrap();
    let out = apply(&mut s, &fixtures()["opencode"][0]);
    let u = usages(&out)[0];
    assert_eq!(
        (&u.counters.cache_write, &u.counters.reasoning),
        (&Counter::Known { value: 1 }, &Counter::Known { value: 2 })
    );
    assert!(matches!(u.cost, Cost::Unknown { .. }));
    assert_tool_lifecycle(&out);
}
#[test]
fn malformed_duplicate_negative_and_identity_mismatch_are_not_empty_success() {
    let mut s = Normalizer::new(source(Format::ClaudeV1Jsonl9a9b8e8), 128).unwrap();
    let raw = Frame {
        start: 10,
        bytes: b"{\"type\":\"assistant\",\"type\":\"user\"}\n".to_vec(),
        oversized: false,
    };
    let (_, out) = s.apply(&raw, 100).unwrap();
    assert!(matches!(
        out[0].body.kind,
        ObservationKind::Gap {
            reason: GapReason::Malformed,
            ..
        }
    ));
    let mut other = fixtures()["claude"][0].clone();
    other["sessionId"] = "foreign-session".into();
    let raw = Frame {
        start: 0,
        bytes: serde_json::to_vec(&other).unwrap(),
        oversized: false,
    };
    assert!(s.apply(&raw, 100).is_err());
    let mut negative = fixtures()["claude"][0].clone();
    negative["message"]["usage"]["input_tokens"] = (-1).into();
    let out = apply(&mut s, &negative);
    assert!(usages(&out).is_empty());
    assert!(matches!(
        out[0].body.kind,
        ObservationKind::Gap {
            reason: GapReason::Malformed,
            ..
        }
    ));
}
#[test]
fn state_restart_replays_exact_native_records_and_parser_drift_refuses() {
    let mut s = Normalizer::new(source(Format::ClaudeV1Jsonl9a9b8e8), 128).unwrap();
    let row = &fixtures()["claude"][0];
    apply(&mut s, row);
    let bytes = serde_json::to_vec(&s).unwrap();
    let mut restored: Normalizer = serde_json::from_slice(&bytes).unwrap();
    assert!(apply(&mut restored, row).is_empty());
    restored.parser.digest = Digest::of(b"another-parser-build");
    let frame = Frame {
        start: 0,
        bytes: serde_json::to_vec(row).unwrap(),
        oversized: false,
    };
    assert!(restored.apply(&frame, 100).is_err());
}

#[test]
fn codex_structured_questions_and_lost_context_do_not_become_task_or_model_authority() {
    let mut s = Normalizer::new(source(Format::CodexRollout67f0994), 128).unwrap();
    let rows = fixtures()["codex"].as_array().unwrap().clone();
    apply(&mut s, &rows[0]);
    apply(&mut s, &rows[1]);
    let q = apply(
        &mut s,
        &json!({"type":"event_msg","payload":{"type":"agent_message","message":"synthetic clarification","questions":[{"title":"Synthetic choice?","options":["one","two"]}]}}),
    );
    assert!(
        q.iter()
            .any(|e| matches!(e.body.kind, ObservationKind::Question { .. }))
    );
    let raw = Frame {
        start: 10,
        bytes: b"malformed native record\n".to_vec(),
        oversized: false,
    };
    let (next, _) = s.apply(&raw, 100).unwrap();
    s = next;
    assert!(s.context_gap);
    let out = apply(&mut s, &rows[2]);
    assert_eq!(
        usages(&out)[0].call.model.as_str(),
        "unattributed:source-gap"
    );
    assert!(matches!(usages(&out)[0].cost, Cost::Unknown { .. }));
}
#[test]
fn opencode_1_18_35_with_parts_session_normalizes_usage_tools_text_and_turns() {
    let real: Value =
        serde_json::from_str(include_str!("fixtures/opencode-1.18.35-session.json")).unwrap();
    assert_eq!(real["version"], "1.18.35");
    let session = real["session_id"].as_str().unwrap();
    let mut src = source(Format::OpenCodeSessionDto6c24ec9);
    src.native_session_key = Text::new(session).unwrap();
    src.provider = Text::new("ollama").unwrap();
    let mut s = Normalizer::new(src, 128)
        .unwrap()
        .bind_scoped_record_channel(session)
        .unwrap();
    let mut out = vec![];
    for record in real["messages"].as_array().unwrap() {
        out.extend(apply(&mut s, record));
    }
    let kinds: Vec<_> = out.iter().map(|v| &v.body.kind).collect();
    let usage: Vec<_> = usages(&out);
    assert_eq!(usage.len(), 4, "one usage per assistant message");
    assert_eq!(
        (&usage[0].counters.input, &usage[0].counters.cache_read),
        (
            &Counter::Known { value: 2066 },
            &Counter::Known { value: 5365 }
        )
    );
    assert_eq!(usage[0].call.provider.as_str(), "ollama");
    let started = kinds
        .iter()
        .filter(|k| matches!(k, ObservationKind::ToolStarted { .. }))
        .count();
    let results = kinds
        .iter()
        .filter(|k| matches!(k, ObservationKind::ToolResult { .. }))
        .count();
    assert_eq!((started, results), (3, 3), "read, failed edit, edit");
    let roles: Vec<_> = kinds
        .iter()
        .filter_map(|k| match k {
            ObservationKind::TextReference { role, .. } => Some(role.clone()),
            _ => None,
        })
        .collect();
    assert_eq!(roles, vec![TextRole::User, TextRole::Assistant]);
    let turns = kinds
        .iter()
        .filter(|k| matches!(k, ObservationKind::TurnBoundary { .. }))
        .count();
    assert_eq!(turns, 1, "only the final stop ends the turn");
    assert!(
        !kinds
            .iter()
            .any(|k| matches!(k, ObservationKind::Gap { .. })),
        "step, reasoning and patch parts are not gaps"
    );
    let mut foreign = real["messages"][1].clone();
    foreign["info"]["sessionID"] = "ses_foreign".into();
    let raw = Frame {
        start: 0,
        bytes: serde_json::to_vec(&foreign).unwrap(),
        oversized: false,
    };
    assert!(s.apply(&raw, 100).is_err(), "foreign session refused");
}

/// I2: a recording written by the released Gemini CLI 0.67.0 itself (scripted
/// SSE upstream, one `write_file` call, then a text turn). The CLI re-records
/// the tool-calling message under the same id; usage is counted once.
#[test]
fn gemini_cli_0_67_0_recording_is_read_with_usage_once_and_no_raw_content() {
    let recording = include_str!("fixtures/gemini-cli-0.67.0-recording.jsonl");
    let header: Value = serde_json::from_str(recording.lines().next().unwrap()).unwrap();
    let mut bound = source(Format::GeminiRecording6814e00);
    bound.native_session_key = Text::new(header["sessionId"].as_str().unwrap()).unwrap();
    let mut s = Normalizer::new(bound, 128).unwrap();
    let mut seen = vec![];
    for line in recording.lines() {
        let value: Value = serde_json::from_str(line).unwrap();
        for usage in usages(&apply(&mut s, &value)) {
            seen.push(usage.counters.clone());
        }
    }
    assert_eq!(
        seen.len(),
        2,
        "one usage per native gemini message: {seen:?}"
    );
    for (counters, (input, output, cached)) in seen.iter().zip([(1200, 40, 0), (1300, 6, 1024)]) {
        assert_eq!(
            (&counters.input, &counters.output, &counters.cache_read),
            (
                &Counter::Known { value: input },
                &Counter::Known { value: output },
                &Counter::Known { value: cached }
            )
        );
    }
    let retained = serde_json::to_string(&s).unwrap();
    for raw in ["Fix add in m.py", "return a + b", "Fixed add in m.py."] {
        assert!(!retained.contains(raw), "retained raw content {raw:?}");
    }
}
fn assert_tool_lifecycle(out: &[ObservationRecord]) {
    assert!(
        out.iter()
            .any(|v| matches!(v.body.kind, ObservationKind::ToolStarted { .. }))
    );
    assert!(
        out.iter()
            .any(|v| matches!(v.body.kind, ObservationKind::ToolResult { .. }))
    );
}
