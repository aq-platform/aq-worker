use super::*;

fn session(key: &str) -> Normalizer {
    session_with_parent(key, Value::Null)
}

fn session_with_parent(key: &str, parent: Value) -> Normalizer {
    let mut src = source(Format::CodexRollout67f0994);
    src.native_session_key = Text::new(key).unwrap();
    let mut state = Normalizer::new(src, 128).unwrap();
    apply(
        &mut state,
        &json!({"type":"session_meta","payload":{"id":key,"cli_version":aq_harness_catalog::CODEX_CLI_VERSION,"forked_from_id":parent}}),
    );
    apply(
        &mut state,
        &json!({"type":"turn_context","payload":{"model":"model-a"}}),
    );
    state
}

fn sample([input, output, cached, write, reasoning]: [u64; 5]) -> Value {
    json!({"input_tokens":input, "output_tokens":output, "cached_input_tokens":cached,
        "cache_write_input_tokens":write, "reasoning_output_tokens":reasoning,
        "total_tokens":input+output})
}

fn row(total: [u64; 5], last: [u64; 5]) -> Value {
    json!({"type":"event_msg", "payload":{"type":"token_count","info":{
        "last_usage_includes_reasoning":true,
        "total_token_usage":sample(total), "last_token_usage":sample(last)
    }}})
}

const FIRST: [u64; 5] = [100, 10, 20, 0, 2];
const SECOND: [u64; 5] = [200, 20, 40, 0, 4];

#[test]
fn native_calls_reconcile_every_category_and_keep_unique_stable_endpoints() {
    let mut state = session("one");
    let mut ids = Vec::new();
    // Four cumulative updates. The first two calls have identical deltas.
    for (total, last) in [
        (FIRST, FIRST),
        (SECOND, FIRST),
        ([340, 32, 48, 0, 6], [140, 12, 8, 0, 2]),
        ([474, 65, 158, 0, 20], [134, 33, 110, 0, 14]),
    ] {
        let mut record = row(total, last);
        let events = apply(&mut state, &record);
        assert_eq!(events.len(), 1);
        let u = usages(&events)[0];
        assert_eq!(u.basis, CounterBasis::PerCall);
        assert!(u.correction_of.is_none());
        assert!(matches!(u.cost, Cost::Unknown { .. }));
        let c = &u.counters;
        for (observed, value) in [
            &c.input,
            &c.output,
            &c.cache_read,
            &c.cache_write,
            &c.reasoning,
        ]
        .into_iter()
        .zip(last)
        {
            assert_eq!(*observed, Counter::Known { value });
        }
        assert!(!ids.contains(&u.call.native_call_id));
        ids.push(u.call.native_call_id.clone());
        state = serde_json::from_slice(&serde_json::to_vec(&state).unwrap()).unwrap();
        record["payload"]["info"]["last_token_usage"] = Value::Null;
        record["payload"]["info"]["total_token_usage"]["extra"] = json!("auxiliary");
        assert!(apply(&mut state, &record).is_empty());
    }
    let id = |key| {
        usages(&apply(&mut session(key), &row(FIRST, FIRST)))[0]
            .call
            .native_call_id
            .clone()
    };
    assert_eq!(ids[0], id("one"));
    assert_ne!(ids[0], id("two"));
}

fn assert_gap(state: &mut Normalizer, record: &Value) {
    let events = apply(state, record);
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0].body.kind, ObservationKind::Gap { .. }));
}

#[test]
fn imported_prefix_missing_categories_and_inconsistent_increments_fail_closed() {
    assert_gap(&mut session("prefix"), &row(SECOND, FIRST));
    assert_gap(
        &mut session_with_parent("fork", json!("original")),
        &row(FIRST, FIRST),
    );
    for (field, value) in [
        ("last_token_usage", Value::Null),
        ("last_token_usage/input_tokens", json!(101)),
        ("last_token_usage/reasoning_output_tokens", json!(3)),
        ("total_token_usage/cache_write_input_tokens", Value::Null),
        ("total_token_usage/cached_input_tokens", json!(41)),
        ("total_token_usage/total_tokens", json!(221)),
        ("last_usage_includes_reasoning", json!(false)),
    ] {
        let mut state = session("one");
        apply(&mut state, &row(FIRST, FIRST));
        let mut next = row(SECOND, FIRST);
        *next.pointer_mut(&format!("/payload/info/{field}")).unwrap() = value;
        assert_gap(&mut state, &next);
        // A later valid-looking increment cannot resurrect a broken chain.
        assert_gap(&mut state, &row(SECOND, FIRST));
    }
}

#[test]
fn reset_mixed_model_generation_and_replay_never_rebill_a_call() {
    let mut state = session("one");
    apply(&mut state, &row(FIRST, FIRST));
    apply(&mut state, &row(SECOND, FIRST));
    assert_gap(&mut state, &row(FIRST, FIRST));
    let mut state = session("one");
    apply(
        &mut state,
        &json!({"type":"turn_context","payload":{"model":"model-b"}}),
    );
    assert_gap(&mut state, &row(FIRST, FIRST));
    let mut state = session("one");
    state.context.source.generation = 2;
    assert_gap(&mut state, &row(FIRST, FIRST));
    let mut state = session("one");
    state.begin_history_replay();
    assert_gap(&mut state, &row(FIRST, FIRST));
}

#[test]
fn a_large_codex_record_requires_one_unambiguous_tool_payload() {
    let output = "x".repeat(MAX_RECORD_BYTES);
    let valid = json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"mock","output":output}});
    let mut state = session("sample");
    let events = apply(&mut state, &valid);
    assert!(
        matches!(&events[0].body.kind,ObservationKind::ToolResult{content,..} if content.digest==Digest::of(output.as_bytes()))
    );
    assert!(apply(&mut state, &valid).is_empty());
    assert!(!state.context_gap);
    let bad_type = json!({"type":"event_msg","payload":{"type":"token_count","info":output}});
    let malformed_output = json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"mock","output":[{"type":"input_image","other":output}]}});
    let complex = json!({"type":"response_item","payload":{"type":"function_call_output","call_id":"mock","output":output,"meta":vec![0;8193]}});
    let duplicate = format!(
        r#"{{"type":"event_msg","type":"response_item","payload":{{"type":"function_call_output","call_id":"mock","output":"{output}"}}}}"#
    );
    for row in [
        bad_type.to_string(),
        malformed_output.to_string(),
        complex.to_string(),
        duplicate,
        format!("{{{output}"),
        format!("{valid}\n{valid}"),
    ] {
        let frame = Frame {
            start: 1,
            bytes: format!("{row}\n").into_bytes(),
            oversized: false,
        };
        let (next, events) = state.apply(&frame, 2).unwrap();
        assert!(next.context_gap);
        assert!(matches!(
            events[0].body.kind,
            ObservationKind::Gap {
                reason: GapReason::Malformed,
                ..
            }
        ));
    }
    let claude = Normalizer::new(source(Format::ClaudeV1Jsonl9a9b8e8), 128).unwrap();
    assert!(
        claude
            .apply(
                &Frame {
                    start: 0,
                    bytes: valid.to_string().into_bytes(),
                    oversized: false
                },
                1
            )
            .is_err()
    );
}
