//! Native rollout fields at official source67f0994; source-format evidence only.
use crate::{lifecycle::*, normalize::*};
use anyhow::{Context as _, Result, ensure};
use serde_json::Value;

/// Admit one larger native tool record at a time. Bound the number of
/// structural JSON tokens as well as the bytes before allocating a value tree.
/// A 4 MiB string is cheap compared to millions of small array elements.
pub const MAX_TOOL_RECORD_BYTES: usize = 4 * 1024 * 1024;

pub(crate) fn parse_tool_record(bytes: &[u8]) -> Option<Value> {
    let line = bytes.strip_suffix(b"\n")?;
    let (mut quoted, mut escaped, mut tokens) = (false, false, 0);
    for &b in line {
        match b {
            b'\n' => return None,
            _ if escaped => escaped = false,
            b'\\' if quoted => escaped = true,
            b'"' => quoted = !quoted,
            b'[' | b'{' | b',' if !quoted => {
                tokens += 1;
                if tokens > 8192 {
                    return None;
                }
            }
            _ => {}
        }
    }
    let record = crate::json::parse(bytes).ok()?;
    let p = &record["payload"];
    match (record["type"].as_str()?, p["type"].as_str()?) {
        ("event_msg", "item_completed")
            if p["item"]["type"] == "CommandExecution"
                && p["item"]["id"].as_str().is_some_and(|s| !s.is_empty())
                && p["item"]["aggregated_output"].is_string() =>
        {
            Some(record)
        }
        ("response_item", "function_call_output" | "custom_tool_call_output")
            if p["output"].is_string()
                || p["output"].as_array().is_some_and(|parts| {
                    !parts.is_empty()
                        && parts.iter().all(|part| match part["type"].as_str() {
                            Some("input_text") => part["text"].is_string(),
                            Some("input_image") => part["image_url"].is_string(),
                            _ => false,
                        })
                }) =>
        {
            Some(record)
        }
        _ => None,
    }
}

// The selected CLI emits both the last call and the running total.
// Older rollouts retain cumulative semantics.
// The marker is committed with the outgoing record and cursor. Once a chain
// breaks we cannot safely resume it or bill a cumulative prefix over it.
const CALL_CHAIN: &str = "codex:call-chain";

fn sample(value: &Value) -> Option<[u64; 6]> {
    let input = value["input_tokens"].as_u64()?;
    let output = value["output_tokens"].as_u64()?;
    let cached = value["cached_input_tokens"].as_u64()?;
    let write = value["cache_write_input_tokens"].as_u64()?;
    let reasoning = value["reasoning_output_tokens"].as_u64()?;
    let total = value["total_tokens"].as_u64()?;
    (input.checked_add(output)? == total && total > 0 && cached <= input && reasoning <= output)
        .then_some([input, output, cached, write, reasoning, total])
}

fn confirmed_call(info: &Value, previous: Option<&Value>) -> Option<[u64; 6]> {
    let total = sample(&info["total_token_usage"])?;
    let last = sample(&info["last_token_usage"])?;
    if info["last_usage_includes_reasoning"] != true {
        return None;
    }
    let matches = match previous {
        None => total == last,
        Some(prior) => sample(prior)?
            .into_iter()
            .zip(last)
            .zip(total)
            .all(|((old, increment), next)| old.checked_add(increment) == Some(next)),
    };
    matches.then_some(last)
}

fn native_call(state: &mut Normalizer, info: &Value, enabled: bool) -> Result<Vec<Draft>> {
    let total = &info["total_token_usage"];
    if sample(total)
        .is_some_and(|values| state.last_cumulative.as_ref().and_then(sample) == Some(values))
    {
        return Ok(vec![]);
    }
    if enabled
        && !state.history_replay
        && state.reparse.is_none()
        && state.source.generation == 1
        && !state.context_gap
        && !state.mixed_models
        && let Some(model) = state.model.as_ref()
        && let Some([input, output, cached, write, reasoning, _]) =
            confirmed_call(info, state.last_cumulative.as_ref())
    {
        // A strictly increasing native endpoint is stable across retransmits,
        // restarts and AQ attempt IDs. Never identify calls by the delta alone.
        let endpoint = serde_json::json!([state.source.native_session_key, total["total_tokens"]]);
        let id = format!("codex-call:{}", value_digest(&endpoint)?.as_str());
        let counters = Counters {
            input: Counter::Known { value: input },
            output: Counter::Known { value: output },
            cache_read: Counter::Known { value: cached },
            cache_write: Counter::Known { value: write },
            reasoning: Counter::Known { value: reasoning },
        };
        let usage = usage(
            &state.source,
            Some(model.as_str()),
            &id,
            CounterBasis::PerCall,
            counters,
        )?;
        state.last_cumulative = Some(total.clone());
        return Ok(vec![usage_draft(id, usage)]);
    }
    state.native_put(CALL_CHAIN.into(), Value::Bool(false))?;
    Ok(vec![gap(
        GapReason::ReplayUnavailable,
        format!("codex-call-unverified:{}", value_digest(info)?.as_str()),
    )])
}

pub(crate) fn normalize(
    state: &mut Normalizer,
    value: &Value,
    raw_digest: &Digest,
) -> Result<Vec<Draft>> {
    let kind = text(&value["type"])?;
    let p = &value["payload"];
    if kind == "session_meta" {
        identity(p["id"].as_str() == Some(state.source.native_session_key.as_str()))?;
        if !state.observed_native_identity
            && p["cli_version"] == aq_harness_catalog::CODEX_CLI_VERSION
        {
            // Forks may copy the complete prefix under a new native ID.
            let fresh = p["forked_from_id"].is_null()
                && p["forked_from"].is_null()
                && !state.history_replay
                && state.reparse.is_none()
                && state.source.generation == 1
                && state.last_cumulative.is_none();
            state.native_put(CALL_CHAIN.into(), Value::Bool(fresh))?;
        }
        state.observed_native_identity = true;
        return Ok(vec![]);
    }
    identity(state.observed_native_identity)?;
    // Codex writes these top-level records without a payload subtype.
    // Only event_msg/token_count supplies usage observations.
    if matches!(kind, "world_state" | "token_usage_record") {
        ensure!(p.is_object(), "auxiliary rollout payload absent");
        return Ok(vec![]);
    }
    if kind == "turn_context" {
        if let Some(model) = p["model"].as_str() {
            let model = Text::new(model)?;
            state.mixed_models |= state.model.as_ref().is_some_and(|old| old != &model);
            state.model = Some(model);
            // Explicit model context restores attribution after a source gap.
            state.context_gap = false;
        }
        return Ok(vec![]);
    }
    let subtype = p["type"].as_str().context("rollout payload type absent")?;
    let turn = p["turn_id"].as_str();
    if kind == "event_msg" {
        match subtype {
            "item_completed" => {
                let item = &p["item"];
                let role = match item["type"].as_str() {
                    Some("UserMessage") => TextRole::User,
                    Some("AgentMessage") => TextRole::Assistant,
                    _ => return Ok(vec![]),
                };
                let id = text(&item["id"])?;
                let content = item["content"]
                    .as_array()
                    .context("completed message content absent")?;
                let mut drafts = vec![];
                for (index, part) in content.iter().enumerate() {
                    if matches!(part["type"].as_str(), Some("text" | "Text")) {
                        ensure!(part["text"].is_string(), "completed message text absent");
                        drafts.push(content_draft(
                            format!("visible-item:{id}:{index}"),
                            role.clone(),
                            &part["text"],
                        )?);
                    }
                }
                Ok(drafts)
            }
            "token_count" => {
                let info = &p["info"];
                if info.is_null() {
                    return Ok(vec![]);
                }
                if let Some(enabled) = state.native_get(CALL_CHAIN)? {
                    return native_call(state, info, enabled == true);
                }
                let total = info
                    .get("total_token_usage")
                    .context("native cumulative totals absent")?;
                ensure!(total.is_object(), "native cumulative object absent");
                let counters = Counters {
                    input: count(total.get("input_tokens"))?,
                    output: count(total.get("output_tokens"))?,
                    cache_read: count(total.get("cached_input_tokens"))?,
                    cache_write: count(total.get("cache_write_input_tokens"))?,
                    reasoning: count(total.get("reasoning_output_tokens"))?,
                };
                if let Some(reparse) = &state.reparse {
                    let digest = value_digest(total)?;
                    let known = reparse
                        .known
                        .iter()
                        .find(|(key, fact)| {
                            key.starts_with("codex-total:")
                                && key.ends_with(digest.as_str())
                                && fact.selected_record_digest == *raw_digest
                        })
                        .map(|(key, _)| key.clone());
                    let Some(key) = known else {
                        return Ok(vec![gap(
                            GapReason::ReplayUnavailable,
                            format!("unknown-reparse-cumulative:{}", digest.as_str()),
                        )]);
                    };
                    let generation = key
                        .rsplit(':')
                        .nth(1)
                        .and_then(|v| v.parse::<u64>().ok())
                        .context("known cumulative generation absent")?;
                    state.counter_generation = generation;
                    state.last_cumulative = Some(total.clone());
                    let counter_id =
                        format!("codex-total:{}", state.source.native_session_key.as_str());
                    let model = if state.context_gap {
                        Some("unattributed:source-gap")
                    } else if state.mixed_models {
                        Some("unattributed:mixed-model-cumulative")
                    } else {
                        state.model.as_ref().map(Text::as_str)
                    };
                    let usage = usage(
                        &state.source,
                        model,
                        &counter_id,
                        CounterBasis::Cumulative {
                            counter_id: Text::new(counter_id.as_str())?,
                            counter_generation: generation,
                        },
                        counters,
                    )?;
                    return Ok(vec![usage_draft(key, usage)]);
                }
                if state.last_cumulative.as_ref() == Some(total) {
                    return Ok(vec![]);
                }
                let incoming_digest = value_digest(total)?;
                let snapshot_known = state.snapshot_known(&incoming_digest)?;
                if snapshot_known {
                    return Ok(if state.history_replay {
                        vec![]
                    } else {
                        vec![gap(
                            GapReason::ReplayUnavailable,
                            format!("ambiguous-old-cumulative:{}", incoming_digest.as_str()),
                        )]
                    });
                }
                if state.history_replay {
                    return Ok(vec![gap(
                        GapReason::ReplayUnavailable,
                        format!(
                            "historical-cumulative-unresolved:{}",
                            incoming_digest.as_str()
                        ),
                    )]);
                }
                let reset = state.last_cumulative.as_ref().is_some_and(|old| {
                    [
                        "input_tokens",
                        "output_tokens",
                        "cached_input_tokens",
                        "cache_write_input_tokens",
                        "reasoning_output_tokens",
                    ]
                    .iter()
                    .any(
                        |k| matches!((old[*k].as_u64(),total[*k].as_u64()),(Some(a),Some(b))if b<a),
                    )
                });
                let mut drafts = vec![];
                if state.mixed_models {
                    drafts.push(gap(
                        GapReason::ReplayUnavailable,
                        format!("mixed-model-cumulative:{}", incoming_digest.as_str()),
                    ));
                }
                if reset {
                    state.counter_generation = state
                        .counter_generation
                        .checked_add(1)
                        .context("counter generation exhausted")?;
                    drafts.push(gap(
                        GapReason::ReplayUnavailable,
                        format!("counter-reset:{}", state.counter_generation),
                    ));
                }
                state.last_cumulative = Some(total.clone());
                let counter_id =
                    format!("codex-total:{}", state.source.native_session_key.as_str());
                let model = if state.context_gap {
                    Some("unattributed:source-gap")
                } else if state.mixed_models {
                    Some("unattributed:mixed-model-cumulative")
                } else {
                    state.model.as_ref().map(Text::as_str)
                };
                let usage = usage(
                    &state.source,
                    model,
                    &counter_id,
                    CounterBasis::Cumulative {
                        counter_id: Text::new(&counter_id)?,
                        counter_generation: state.counter_generation,
                    },
                    counters,
                )?;
                let total_digest = value_digest(total)?;
                drafts.push(usage_draft(
                    format!(
                        "{counter_id}:{}:{}",
                        state.counter_generation,
                        total_digest.as_str()
                    ),
                    usage,
                ));
                Ok(drafts)
            }
            "task_started" | "task_complete" => {
                let turn = turn.context("native turn id absent")?;
                let in_turn = subtype == "task_started";
                state.active_turn = if in_turn {
                    Some(Text::new(turn)?)
                } else {
                    None
                };
                Ok(vec![Draft {
                    key: format!("turn:{turn}:{subtype}"),
                    kind: ObservationKind::TurnBoundary { in_turn },
                }])
            }
            "agent_message" | "user_message" => {
                let content = p.get("message").context("message content absent")?;
                ensure!(content.is_string(), "native text absent");
                let mut drafts = vec![content_draft(
                    format!(
                        "visible:{}:{}:{}",
                        subtype,
                        state
                            .active_turn
                            .as_ref()
                            .map(Text::as_str)
                            .unwrap_or("unattributed-turn"),
                        value_digest(value)?.as_str()
                    ),
                    if subtype == "agent_message" {
                        TextRole::Assistant
                    } else {
                        TextRole::User
                    },
                    content,
                )?];
                if let Some(questions) = p.get("questions").filter(|v| !v.is_null()) {
                    let questions = questions
                        .as_array()
                        .context("native questions array absent")?;
                    ensure!(questions.len() <= 8, "native question bound");
                    for (index, question) in questions.iter().enumerate() {
                        ensure!(
                            question["title"].as_str().is_some_and(|s| s.len() <= 4096)
                                && question["options"].as_array().is_none_or(|options| options
                                    .len()
                                    <= 16
                                    && options
                                        .iter()
                                        .all(|v| v.as_str().is_some_and(|s| s.len() <= 512))),
                            "native question shape/bound"
                        );
                        let id =
                            format!("source-question:{}:{index}", value_digest(value)?.as_str());
                        drafts.push(Draft {
                            key: id.clone(),
                            kind: ObservationKind::Question {
                                question_id: Text::new(id)?,
                                content: content_ref(question)?,
                            },
                        });
                    }
                }
                Ok(drafts)
            }
            "error" => Ok(vec![Draft {
                key: format!("error:{}", value_digest(p)?.as_str()),
                kind: ObservationKind::ProviderError {
                    code: Text::new("native_codex_error")?,
                    retryable: false,
                },
            }]),
            "agent_reasoning" | "agent_reasoning_raw_content" => Ok(vec![]),
            // Auxiliary event messages do not replace model context or usage.
            _ => Ok(vec![]),
        }
    } else if kind == "response_item" {
        match subtype {
            "function_call" | "custom_tool_call" => {
                let call = text(&p["call_id"])?;
                Ok(vec![Draft {
                    key: format!("tool-start:{call}"),
                    kind: ObservationKind::ToolStarted {
                        call_id: Text::new(call)?,
                        tool_name: Text::new(text(&p["name"])?)?,
                    },
                }])
            }
            "function_call_output" | "custom_tool_call_output" => {
                let call = text(&p["call_id"])?;
                Ok(vec![Draft {
                    key: format!("tool-result:{call}"),
                    kind: ObservationKind::ToolResult {
                        call_id: Text::new(call)?,
                        content: content_ref(&p["output"])?,
                    },
                }])
            }
            "message" | "reasoning" => Ok(vec![]),
            _ => Ok(vec![]),
        }
    } else {
        Ok(vec![gap(
            GapReason::UnsupportedFormat,
            format!("unsupported-codex:{}", value_digest(value)?.as_str()),
        )])
    }
}
