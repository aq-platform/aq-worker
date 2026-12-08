//! Antigravity CLI 1.5.25 stream-json replay of the committed qualification
//! fixtures (docs/implementation/evidence/antigravity-cli-1.5.25/streams).
//! Shared by the aq-observation and aq-observation-engine normalizer tests.
use super::*;
use std::path::PathBuf;

const STREAMS: &str = "../../docs/implementation/evidence/antigravity-cli-1.5.25/streams";

fn streams() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(STREAMS)
}
/// `(fixture name, exit code)` for every fixture with a stream.
fn index() -> Vec<(String, Option<i32>)> {
    let index: Value =
        serde_json::from_slice(&std::fs::read(streams().join("index.json")).unwrap()).unwrap();
    index
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            let exit = row["exit"]
                .as_str()
                .unwrap()
                .strip_prefix("rc=")
                .and_then(|rc| rc.parse().ok());
            (row["fixture"].as_str().unwrap().to_owned(), exit)
        })
        .filter(|(name, _)| streams().join(format!("{name}.stream.jsonl")).exists())
        .collect()
}
fn name(number: &str) -> String {
    index()
        .into_iter()
        .map(|(name, _)| name)
        .find(|name| name.starts_with(&format!("{number}-")))
        .unwrap()
}
fn lines(fixture: &str) -> Vec<Value> {
    std::fs::read_to_string(streams().join(format!("{fixture}.stream.jsonl")))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}
fn stderr(fixture: &str) -> Vec<u8> {
    std::fs::read(streams().join(format!("{fixture}.stderr.txt"))).unwrap_or_default()
}
fn conversation(records: &[Value]) -> String {
    records
        .iter()
        .find_map(|r| {
            r["conversation_id"]
                .as_str()
                .or_else(|| r["step_update"]["conversation_id"].as_str())
                .or_else(|| r["result"]["conversation_id"].as_str())
                .filter(|id| !id.is_empty())
        })
        .unwrap_or("agy-pre-session")
        .to_owned()
}
fn agy_source(provider: &str, records: &[Value]) -> Source {
    let mut source = source(Format::AntigravityStreamJson1525);
    source.native_session_key = Text::new(conversation(records)).unwrap();
    source.provider = Text::new(provider).unwrap();
    source
}
/// Replays `records` as consecutive stdout lines. When `error` is given the
/// reader has read the run's stderr before the terminal `result` record.
fn replay(records: &[Value], error: Option<AgyError>) -> (Normalizer, Vec<ObservationRecord>) {
    let mut s = Normalizer::new(agy_source("google", records), 128).unwrap();
    s.agy_error = error;
    let mut out = vec![];
    let mut offset = 0;
    for record in records {
        let mut bytes = serde_json::to_vec(record).unwrap();
        bytes.push(b'\n');
        let frame = Frame {
            start: offset,
            bytes,
            oversized: false,
        };
        offset = frame.end().unwrap();
        let (next, events) = s.apply(&frame, 100).unwrap();
        for event in &events {
            event.validate().unwrap();
        }
        s = next;
        out.extend(events);
    }
    (s, out)
}
fn kinds(events: &[ObservationRecord]) -> Vec<&ObservationKind> {
    events.iter().map(|e| &e.body.kind).collect()
}
fn provider_errors(events: &[ObservationRecord]) -> Vec<(String, bool)> {
    kinds(events)
        .into_iter()
        .filter_map(|k| match k {
            ObservationKind::ProviderError { code, retryable } => {
                Some((code.as_str().to_owned(), *retryable))
            }
            _ => None,
        })
        .collect()
}
fn gaps(events: &[ObservationRecord]) -> Vec<GapReason> {
    kinds(events)
        .into_iter()
        .filter_map(|k| match k {
            ObservationKind::Gap { reason, .. } => Some(reason.clone()),
            _ => None,
        })
        .collect()
}
fn turns(events: &[ObservationRecord]) -> Vec<bool> {
    kinds(events)
        .into_iter()
        .filter_map(|k| match k {
            ObservationKind::TurnBoundary { in_turn } => Some(*in_turn),
            _ => None,
        })
        .collect()
}
fn known(counter: &Counter) -> u64 {
    match counter {
        Counter::Known { value } => *value,
        other => panic!("counter not known: {other:?}"),
    }
}
fn result_record(records: &[Value]) -> &Value {
    &records.iter().rfind(|r| r["event"] == "result").unwrap()["result"]
}

#[test]
fn antigravity_f01_f02_text_turns_and_usage_attributed_to_init_model() {
    for (number, model, chunks) in [
        ("01", "unreported:model", 2),
        ("02", "gemini-3.8-flash-medium", 1),
    ] {
        let records = lines(&name(number));
        let cid = conversation(&records);
        let (_, events) = replay(&records, None);
        assert_eq!(turns(&events), vec![true, false], "F{number}");
        let text: Vec<_> = kinds(&events)
            .into_iter()
            .filter_map(|k| match k {
                ObservationKind::TextReference {
                    role,
                    content,
                    utf8_bytes,
                } => Some((role.clone(), content.clone(), *utf8_bytes)),
                _ => None,
            })
            .collect();
        assert_eq!(text.len(), 1, "F{number}");
        let (role, content, bytes) = &text[0];
        let response = result_record(&records)["response"].as_str().unwrap();
        assert_eq!(
            (role, *bytes),
            (&TextRole::Assistant, response.len() as u64)
        );
        assert!(content.id.as_str().starts_with("agy-text-chain:"));
        // One chunk is the plain text digest; streamed chunks are chained.
        assert_eq!(
            content.digest == Digest::of(response.as_bytes()),
            chunks == 1,
            "F{number}"
        );
        let usage = usages(&events);
        assert_eq!(usage.len(), 1, "F{number}");
        let usage = usage[0];
        assert_eq!(usage.call.provider.as_str(), "google");
        assert_eq!(usage.call.model.as_str(), model);
        assert_eq!(
            usage.call.native_call_id.as_str(),
            format!("agy-step:{cid}/1")
        );
        assert_eq!(usage.basis, CounterBasis::PerCall);
        assert!(matches!(
            usage.category_semantics,
            CategorySemantics::MayOverlap { .. }
        ));
        let c = &usage.counters;
        assert_eq!(
            [&c.input, &c.output, &c.cache_read, &c.reasoning].map(known),
            [276, 6, 1024, 0]
        );
        assert_eq!(
            c.cache_write,
            Counter::Unknown {
                reason: UnknownReason::Unsupported
            }
        );
    }
}

#[test]
fn antigravity_f03_f04_f09_tools_start_and_result_keyed_by_step() {
    for (number, tool, output) in [
        ("03", "write_file", None),
        ("04", "run_command", Some("output")),
        ("09", "write_file", Some("error")),
    ] {
        let records = lines(&name(number));
        let cid = conversation(&records);
        let (_, events) = replay(&records, None);
        let call = format!("{cid}/2");
        let tools: Vec<_> = kinds(&events)
            .into_iter()
            .filter(|k| {
                matches!(
                    k,
                    ObservationKind::ToolStarted { .. } | ObservationKind::ToolResult { .. }
                )
            })
            .collect();
        assert_eq!(tools.len(), 2, "F{number}: one start, one result");
        assert!(
            matches!(tools[0], ObservationKind::ToolStarted { call_id, tool_name }
            if call_id.as_str() == call && tool_name.as_str() == tool)
        );
        let ObservationKind::ToolResult { call_id, content } = tools[1] else {
            panic!("F{number}: result after start");
        };
        assert_eq!(call_id.as_str(), call);
        if let Some(field) = output {
            let step = records
                .iter()
                .rfind(|r| r["step_update"]["step_index"] == 2)
                .unwrap();
            let native = &step["step_update"]["tool_info"][field];
            let expected = match native.as_str() {
                Some(s) => Digest::of(s.as_bytes()),
                None => {
                    let mut sorted = native.clone();
                    sorted.sort_all_objects();
                    Digest::of(&serde_json::to_vec(&sorted).unwrap())
                }
            };
            assert_eq!(content.digest, expected, "F{number}");
        }
        // Without the ACTIVE update, DONE synthesizes the missing start.
        let without_active: Vec<_> = records
            .iter()
            .filter(|r| r["step_update"]["state"] != "ACTIVE")
            .cloned()
            .collect();
        let (_, events) = replay(&without_active, None);
        let started = kinds(&events)
            .into_iter()
            .filter(|k| matches!(k, ObservationKind::ToolStarted { call_id, .. } if call_id.as_str() == call))
            .count();
        assert_eq!(started, 1, "F{number}");
    }
}

#[test]
fn antigravity_f11_ask_question_is_an_unsupported_gap_and_keeps_init_model() {
    let mut records = lines(&name("11"));
    records[0]["init"]["model"] = "gemini-3.8-flash-medium".into();
    let (_, events) = replay(&records, None);
    assert_eq!(gaps(&events), vec![GapReason::UnsupportedFormat]);
    let usage = usages(&events);
    assert_eq!(usage.len(), 2);
    for usage in usage {
        assert_eq!(usage.call.model.as_str(), "gemini-3.8-flash-medium");
    }
}

#[test]
fn antigravity_f14_f15_provider_errors_use_agy_error_status_and_retryable() {
    for (number, code, retryable) in [
        ("14", "INVALID_ARGUMENT", false),
        ("15", "RESOURCE_EXHAUSTED", true),
    ] {
        let fixture = name(number);
        let records = lines(&fixture);
        let error = AgyError::from_stderr(&stderr(&fixture)).unwrap();
        let (_, events) = replay(&records, Some(error));
        assert_eq!(
            provider_errors(&events),
            vec![(code.to_owned(), retryable)],
            "F{number}"
        );
        assert_eq!(turns(&events), vec![true, false]);
        assert!(
            usages(&events).is_empty(),
            "error_message steps carry no usage"
        );
        assert!(gaps(&events).is_empty(), "F{number}: {:?}", gaps(&events));
        // Without the stderr line the code falls back to `error`.
        let (_, events) = replay(&records, None);
        assert_eq!(provider_errors(&events), vec![("error".to_owned(), false)]);
        let exit = index().into_iter().find(|(n, _)| *n == fixture).unwrap().1;
        let reason = result_record(&records)["finished_reason"].as_str();
        assert_eq!(AntigravityExit::of(exit, reason), AntigravityExit::Failed);
    }
    // Failures before a session exists still end the turn with an error.
    for number in ["16", "25"] {
        let records = lines(&name(number));
        let (_, events) = replay(&records, None);
        assert_eq!(turns(&events), vec![false]);
        assert_eq!(provider_errors(&events), vec![("error".to_owned(), false)]);
    }
}

#[test]
fn antigravity_f18_f21_interrupts_and_print_timeout_are_process_outcomes() {
    for (number, outcome) in [
        ("18", AntigravityExit::Cancelled),
        ("19", AntigravityExit::Cancelled),
        ("20", AntigravityExit::Cancelled),
        ("21", AntigravityExit::TimedOut),
    ] {
        let fixture = name(number);
        let records = lines(&fixture);
        // F21's stderr has AGY_ERROR DEADLINE_EXCEEDED: still not a provider error.
        let (_, events) = replay(&records, AgyError::from_stderr(&stderr(&fixture)));
        assert!(provider_errors(&events).is_empty(), "F{number}");
        assert_eq!(turns(&events).last(), Some(&false), "F{number}");
        let exit = index().into_iter().find(|(n, _)| *n == fixture).unwrap().1;
        let reason = result_record(&records)["finished_reason"].as_str();
        assert_eq!(AntigravityExit::of(exit, reason), outcome, "F{number}");
    }
    assert_eq!(
        AntigravityExit::of(Some(0), None),
        AntigravityExit::Completed
    );
    assert_eq!(
        AntigravityExit::of(Some(1), Some("error")),
        AntigravityExit::Failed
    );
    assert_eq!(AntigravityExit::of(None, None), AntigravityExit::Failed);
}

#[test]
fn antigravity_f23_thinking_tokens_are_reasoning_inside_output() {
    let (_, events) = replay(&lines(&name("23")), None);
    let usage = usages(&events);
    assert_eq!(usage.len(), 1);
    let c = &usage[0].counters;
    assert_eq!(
        [&c.input, &c.output, &c.cache_read, &c.reasoning].map(known),
        [276, 56, 1024, 50]
    );
    assert!(matches!(
        usage[0].category_semantics,
        CategorySemantics::MayOverlap { .. }
    ));
    assert_eq!(usage[0].call.model.as_str(), "gemini-3.8-flash-medium");
}

/// Every committed stream: usage is per step, attributed to `init.model` and
/// `google`, sums to the cumulative `result.usage`, which is never emitted
/// itself; no raw prompt, response or tool text is retained or emitted.
#[test]
fn antigravity_all_fixtures_usage_sums_to_result_and_no_raw_text_is_kept() {
    let fixtures = index();
    assert!(fixtures.len() >= 26, "{fixtures:?}");
    for (fixture, _) in fixtures {
        let records = lines(&fixture);
        let model = records
            .iter()
            .find(|r| r["event"] == "init")
            .and_then(|r| r["init"]["model"].as_str())
            .unwrap_or("unreported:model");
        let (state, events) = replay(&records, AgyError::from_stderr(&stderr(&fixture)));
        let usage = usages(&events);
        let steps_with_usage = records
            .iter()
            .filter(|r| r["step_update"]["state"] == "DONE" && !r["step_update"]["usage"].is_null())
            .count();
        assert_eq!(
            usage.len(),
            steps_with_usage,
            "{fixture}: result.usage not emitted"
        );
        let mut sum = [0; 4];
        for u in &usage {
            assert_eq!(u.call.provider.as_str(), "google", "{fixture}");
            assert_eq!(u.call.model.as_str(), model, "{fixture}");
            let c = &u.counters;
            for (total, counter) in
                sum.iter_mut()
                    .zip([&c.input, &c.output, &c.reasoning, &c.cache_read])
            {
                *total += known(counter);
            }
        }
        let total = &result_record(&records)["usage"];
        let reported = [
            "input_tokens",
            "output_tokens",
            "thinking_tokens",
            "cache_read_tokens",
        ]
        .map(|k| total[k].as_u64().unwrap());
        assert_eq!(sum, reported, "{fixture}: per-step sum equals result.usage");
        assert!(
            !gaps(&events).contains(&GapReason::Truncated),
            "{fixture}: cross-check agrees"
        );
        let retained = serde_json::to_string(&state).unwrap();
        let emitted = serde_json::to_string(&events).unwrap();
        for raw in [
            "stub reply",
            "stub r",
            "Say hello",
            "STUB_TOOL",
            "hello_cmd",
            "Command output",
            "hardcoded system protection",
            "quota exhausted",
            "/work/ws",
        ] {
            assert!(!retained.contains(raw), "{fixture}: retained {raw:?}");
            assert!(!emitted.contains(raw), "{fixture}: emitted {raw:?}");
        }
    }
}

#[test]
fn antigravity_cross_check_foreign_session_and_provider_attribution() {
    let records = lines(&name("04"));
    // A dropped step makes the cumulative cross-check disagree: a gap, not usage.
    let dropped: Vec<_> = records
        .iter()
        .filter(|r| r["step_update"]["step_index"] != 1)
        .cloned()
        .collect();
    let (_, events) = replay(&dropped, None);
    assert_eq!(gaps(&events), vec![GapReason::Truncated]);
    assert_eq!(usages(&events).len(), 1);
    // Another conversation's record is refused, not normalized.
    let (state, _) = replay(&records[..1], None);
    let mut foreign = records[1].clone();
    foreign["step_update"]["conversation_id"] = "another-conversation".into();
    let frame = Frame {
        start: 0,
        bytes: serde_json::to_vec(&foreign).unwrap(),
        oversized: false,
    };
    assert!(state.apply(&frame, 100).is_err());
    // A source leased for another provider never attributes the account.
    let mut s = Normalizer::new(agy_source("openai", &records), 128).unwrap();
    let mut out = vec![];
    for record in &records {
        let frame = Frame {
            start: 0,
            bytes: serde_json::to_vec(record).unwrap(),
            oversized: false,
        };
        let (next, events) = s.apply(&frame, 100).unwrap();
        s = next;
        out.extend(events);
    }
    for usage in usages(&out) {
        assert_eq!(usage.call.provider.as_str(), "google");
        assert_eq!(
            usage.call.account_reference.as_str(),
            "unattributed:account"
        );
    }
    assert!(gaps(&out).contains(&GapReason::ReplayUnavailable));
}

#[test]
fn antigravity_agy_error_reads_only_status_and_retryable_of_the_last_line() {
    let error = AgyError::from_stderr(&stderr(&name("15"))).unwrap();
    assert_eq!(
        (error.status.as_str(), error.retryable),
        ("RESOURCE_EXHAUSTED", true)
    );
    assert_eq!(AgyError::from_stderr(&stderr(&name("18"))), None);
    let stderr = b"AGY_ERROR: {\"status\":\"UNAVAILABLE\",\"retryable\":true}\nAGY_ERROR: {\"status\":\"lower case\"}\n";
    assert_eq!(AgyError::from_stderr(stderr), None);
}
