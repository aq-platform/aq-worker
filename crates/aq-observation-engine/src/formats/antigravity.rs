//! Antigravity CLI `--output-format stream-json`: the attempt's stdout
//! NDJSON (docs/implementation/antigravity-cli-qualification.md, sections 7 and
//! 9). The native transcript under `brain/` holds raw prompt text and is never
//! read. Retained state keeps only the session model, digests and counters:
//! streamed `text_delta` chunks are folded into a digest chain, never stored.
use crate::{lifecycle::*, normalize::*};
use anyhow::{Context as _, Result, ensure};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Every model call of this format goes to the Gemini API.
const PROVIDER: &str = "google";
const SESSION: &str = "agy:session";
const SUMS: [&str; 4] = [
    "input_tokens",
    "output_tokens",
    "thinking_tokens",
    "cache_read_tokens",
];

/// The machine-readable `AGY_ERROR: {...}` stderr line of a failed run. Only
/// the status and the retry hint are kept, never the error message.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AgyError {
    pub status: Text,
    pub retryable: bool,
}
impl AgyError {
    /// Reads the last `AGY_ERROR:` line of the attempt's stderr. A reader sets
    /// the result as `agy_error` before it applies the terminal `result`
    /// record; without it the provider error falls back to `error`.
    pub fn from_stderr(stderr: &[u8]) -> Option<Self> {
        let line = stderr
            .split(|b| *b == b'\n')
            .rev()
            .find(|line| line.starts_with(b"AGY_ERROR:"))?;
        let body = line.strip_prefix(b"AGY_ERROR:")?.trim_ascii();
        let value = crate::json::parse(body).ok()?;
        Self::from_status_record(&value)
    }

    fn from_status_record(value: &Value) -> Option<Self> {
        let status = value["status"].as_str().filter(|s| {
            !s.is_empty()
                && s.len() <= 64
                && s.bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })?;
        Some(Self {
            status: Text::new(status).ok()?,
            retryable: value["retryable"].as_bool().unwrap_or(false),
        })
    }
}

/// Process outcome of one `agy` run (section 9, "Process exit"). Interrupts
/// and the print timeout are process outcomes, never provider errors.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AntigravityExit {
    Completed,
    Cancelled,
    TimedOut,
    Failed,
}
impl AntigravityExit {
    /// `finished_reason` comes from the run's terminal `result` record.
    pub fn of(exit_code: Option<i32>, finished_reason: Option<&str>) -> Self {
        match (exit_code, finished_reason) {
            (Some(0), _) => Self::Completed,
            (Some(1), Some("interrupted")) => Self::Cancelled,
            (Some(3), Some("print_timeout")) => Self::TimedOut,
            _ => Self::Failed,
        }
    }
}

/// Per-session facts: the `init.model` a call is attributed to unless its step names another, the
/// current turn's `user_input` step and the per-step usage sums that
/// cross-check the cumulative `result.usage`.
#[derive(Default, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Session {
    model: Option<String>,
    turn: Option<u64>,
    turn_sum: [u64; 4],
    session_sum: [u64; 4],
}
/// A digest chain over one step's streamed text: `d1 = sha256(c1)`,
/// `dn = sha256(hex(dn-1) || cn)`. A single chunk is the plain text digest.
#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Chain {
    digest: Digest,
    bytes: u64,
}

fn load<T: for<'de> Deserialize<'de>>(state: &mut Normalizer, key: &str) -> Result<Option<T>> {
    state
        .native_get(key)?
        .map(|v| serde_json::from_value(v).context("retained antigravity state"))
        .transpose()
}
fn store<T: Serialize>(state: &mut Normalizer, key: &str, value: &T) -> Result<()> {
    state.native_put(key.into(), serde_json::to_value(value)?)
}
fn forget(state: &mut Normalizer, key: &str) -> Result<()> {
    state.native_remove(key)
}

pub(crate) fn normalize(state: &mut Normalizer, value: &Value) -> Result<Vec<Draft>> {
    match text(&value["event"])? {
        "init" => init(state, value),
        "step_update" => step(state, &value["step_update"]),
        "result" => {
            if let Some(error) = AgyError::from_status_record(&value["aq_agy_error"]) {
                state.agy_error = Some(error);
            }
            result(state, &value["result"])
        }
        _ => {
            identity(state.observed_native_identity)?;
            Ok(vec![gap(
                GapReason::UnsupportedFormat,
                format!("agy-event:{}", value_digest(value)?.as_str()),
            )])
        }
    }
}

fn conversation<'a>(state: &Normalizer, value: &'a Value) -> Result<&'a str> {
    let id = text(&value["conversation_id"])?;
    identity(id == state.source.native_session_key.as_str())?;
    Ok(id)
}

fn init(state: &mut Normalizer, value: &Value) -> Result<Vec<Draft>> {
    conversation(state, value)?;
    let init = &value["init"];
    ensure!(init.is_object(), "init object absent");
    let model = match init.get("model") {
        None | Some(Value::Null) => None,
        Some(model) => Some(Text::new(text(model)?)?.as_str().to_owned()),
    };
    state.observed_native_identity = true;
    let mut session: Session = load(state, SESSION)?.unwrap_or_default();
    session.model = model;
    store(state, SESSION, &session)?;
    Ok(vec![])
}

fn step(state: &mut Normalizer, step: &Value) -> Result<Vec<Draft>> {
    ensure!(step.is_object(), "step_update object absent");
    let conversation = conversation(state, step)?;
    let index = step["step_index"].as_u64().context("step index absent")?;
    let call = format!("{conversation}/{index}");
    let status = text(&step["state"])?;
    ensure!(
        matches!(status, "ACTIVE" | "DONE" | "ERROR"),
        "native step state"
    );
    let done = status != "ACTIVE";
    match text(&step["step_type"])? {
        "user_input" if done => {
            let mut session: Session = load(state, SESSION)?.unwrap_or_default();
            session.turn = Some(index);
            session.turn_sum = [0; 4];
            store(state, SESSION, &session)?;
            Ok(vec![Draft {
                key: format!("agy-turn-start:{call}"),
                kind: ObservationKind::TurnBoundary { in_turn: true },
            }])
        }
        "user_input" => Ok(vec![]),
        "agent_response" => response(state, step, &call, done, true),
        "checkpoint" => response(state, step, &call, done, false),
        "tool" => tool(step, &call, status),
        // One payload-less record per failed model attempt (F15).
        "error_message" => Ok(vec![]),
        // `unknown` (e.g. `ask_question`, F11), `subagent_info` and anything
        // a later version adds.
        _ => Ok(vec![gap(
            GapReason::UnsupportedFormat,
            format!("agy-step:{call}"),
        )]),
    }
}

fn response(
    state: &mut Normalizer,
    step: &Value,
    call: &str,
    done: bool,
    with_text: bool,
) -> Result<Vec<Draft>> {
    let mut drafts = vec![];
    if with_text {
        let key = format!("agy:text:{call}");
        let mut chain: Option<Chain> = load(state, &key)?;
        if let Some(delta) = step.get("text_delta").filter(|v| !v.is_null()) {
            let delta = delta.as_str().context("text delta not a string")?;
            if !delta.is_empty() {
                chain = Some(match chain {
                    None => Chain {
                        digest: Digest::of(delta.as_bytes()),
                        bytes: delta.len() as u64,
                    },
                    Some(old) => Chain {
                        digest: Digest::of(
                            &[old.digest.as_str().as_bytes(), delta.as_bytes()].concat(),
                        ),
                        bytes: old
                            .bytes
                            .checked_add(delta.len() as u64)
                            .context("text byte count")?,
                    },
                });
            }
        }
        match (done, chain) {
            (false, Some(chain)) => store(state, &key, &chain)?,
            (false, None) => {}
            (true, chain) => {
                forget(state, &key)?;
                if let Some(chain) = chain {
                    drafts.push(Draft {
                        key: format!("agy-text:{call}"),
                        kind: ObservationKind::TextReference {
                            role: TextRole::Assistant,
                            content: ArtifactRef {
                                id: Text::new(format!("agy-text-chain:{}", chain.digest.as_str()))?,
                                version: Text::new("1")?,
                                digest: chain.digest,
                            },
                            utf8_bytes: chain.bytes,
                        },
                    });
                }
            }
        }
    }
    if let Some(reported) = step.get("usage").filter(|v| !v.is_null() && done) {
        drafts.extend(usage_drafts(state, call, reported, step["model"].as_str())?);
    }
    Ok(drafts)
}

/// `model`: the model a step reports when it is not the session's (`init.model`).
fn usage_drafts(
    state: &mut Normalizer,
    call: &str,
    reported: &Value,
    model: Option<&str>,
) -> Result<Vec<Draft>> {
    ensure!(reported.is_object(), "usage object absent");
    let counters = Counters {
        input: count(reported.get("input_tokens"))?,
        output: count(reported.get("output_tokens"))?,
        cache_read: count(reported.get("cache_read_tokens"))?,
        cache_write: unsupported(),
        // thinking_tokens is contained in output_tokens (F23): MayOverlap.
        reasoning: count(reported.get("thinking_tokens"))?,
    };
    let mut session: Session = load(state, SESSION)?.unwrap_or_default();
    let mut call_usage = usage(
        &state.source,
        model.or(session.model.as_deref()),
        &format!("agy-step:{call}"),
        CounterBasis::PerCall,
        counters,
    )?;
    call_usage.call.provider = Text::new(PROVIDER)?;
    let mut drafts = vec![];
    if state.source.provider.as_str() != PROVIDER {
        call_usage.call.account_reference = Text::new("unattributed:account")?;
        drafts.push(gap(
            GapReason::ReplayUnavailable,
            format!("agy-provider-attribution:{call}"),
        ));
    }
    let step = sums(reported)?;
    for sum in [&mut session.turn_sum, &mut session.session_sum] {
        for (total, part) in sum.iter_mut().zip(step) {
            *total = total.checked_add(part).context("usage sum overflow")?;
        }
    }
    store(state, SESSION, &session)?;
    drafts.push(usage_draft(format!("agy-usage:{call}"), call_usage));
    Ok(drafts)
}

fn sums(reported: &Value) -> Result<[u64; 4]> {
    let mut out = [0; 4];
    for (slot, key) in out.iter_mut().zip(SUMS) {
        if let Some(n) = reported.get(key).filter(|v| !v.is_null()) {
            *slot = n.as_u64().context("native token count")?;
        }
    }
    Ok(out)
}

fn tool(step: &Value, call: &str, status: &str) -> Result<Vec<Draft>> {
    let name = text(&step["tool_name"]).or_else(|_| text(&step["tool_info"]["name"]))?;
    // DONE repeats the start fact: when ACTIVE was seen the normalizer drops
    // the identical repeat, otherwise this synthesizes the missing start.
    let mut drafts = vec![Draft {
        key: format!("agy-tool-start:{call}"),
        kind: ObservationKind::ToolStarted {
            call_id: Text::new(call)?,
            tool_name: Text::new(name)?,
        },
    }];
    if status != "ACTIVE" {
        let info = &step["tool_info"];
        let order = if status == "ERROR" {
            ["error", "output"]
        } else {
            ["output", "error"]
        };
        let content = order
            .iter()
            .find_map(|key| info.get(*key).filter(|v| !v.is_null()))
            .unwrap_or(&Value::Null);
        drafts.push(Draft {
            key: format!("agy-tool-result:{call}"),
            kind: ObservationKind::ToolResult {
                call_id: Text::new(call)?,
                content: content_ref(content)?,
            },
        });
    }
    Ok(drafts)
}

fn result(state: &mut Normalizer, result: &Value) -> Result<Vec<Draft>> {
    ensure!(result.is_object(), "result object absent");
    let conversation = result["conversation_id"]
        .as_str()
        .context("result conversation absent")?;
    let session: Session = load(state, SESSION)?.unwrap_or_default();
    // A run that fails before a session exists (unknown model, auth, empty
    // prompt: F16, F17, F25) reports an empty conversation and no init.
    let scope = if conversation.is_empty() && !state.observed_native_identity {
        "pre-session".to_owned()
    } else {
        identity(conversation == state.source.native_session_key.as_str())?;
        match session.turn {
            Some(turn) => format!("{conversation}/{turn}"),
            None => format!("{conversation}/no-turn"),
        }
    };
    let status = text(&result["status"])?;
    let reason = result
        .get("finished_reason")
        .filter(|v| !v.is_null())
        .map(|v| v.as_str().context("finished reason not a string"))
        .transpose()?;
    let mut drafts = vec![Draft {
        key: format!("agy-turn-end:{scope}"),
        kind: ObservationKind::TurnBoundary { in_turn: false },
    }];
    // `interrupted` and `print_timeout` are process outcomes (AntigravityExit).
    if status == "ERROR" && reason.unwrap_or("error") == "error" {
        let (code, retryable) = match state.agy_error.take() {
            Some(error) => (error.status, error.retryable),
            None => (Text::new("error")?, false),
        };
        drafts.push(Draft {
            key: format!("agy-error:{scope}"),
            kind: ObservationKind::ProviderError { code, retryable },
        });
    }
    // result.usage is cumulative: it only cross-checks the per-step usage
    // already emitted and is never counted again.
    if let Some(total) = result.get("usage").filter(|v| !v.is_null()) {
        let total = sums(total)?;
        if total != session.turn_sum && total != session.session_sum {
            drafts.push(gap(
                GapReason::Truncated,
                format!("agy-usage-cross-check:{scope}"),
            ));
        }
    }
    Ok(drafts)
}
