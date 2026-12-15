//! Replay original JSONL bytes and emit only usage and gap metadata.
//! With --claude, read a dedicated native Claude Code session instead.
#[allow(dead_code)]
#[path = "../tests/support/mod.rs"]
mod support;

use anyhow::{Context as _, Result, ensure};
use aq_observation_engine::{Context, Format, Source, framing::*, lifecycle::*, normalize};
use serde_json::{Value, json};
use std::io::{self, Read};
use support::Memory;
use uuid::Uuid;

fn source(native_key: &str, claude: bool) -> Result<Source> {
    Ok(Source {
        binding: Binding {
            project_id: Uuid::from_u128(1),
            task_id: Uuid::from_u128(2),
            lineage_id: Uuid::from_u128(3),
            attempt_id: Uuid::from_u128(4),
            attempt_generation: 1,
            session: SessionIdentity::Remote {
                node_id: Uuid::from_u128(5),
                boot_id: Uuid::from_u128(6),
                session_id: Uuid::from_u128(7),
                attempt_id: Uuid::from_u128(4),
                assignment_generation: 1,
            },
        },
        source_id: Uuid::from_u128(8),
        generation: 1,
        native_session_key: Text::new(native_key)?,
        format: if claude {
            Format::ClaudeV1Jsonl9a9b8e8
        } else {
            Format::CodexRollout67f0994
        },
        provider: Text::new(if claude { "anthropic" } else { "openai" })?,
        account_reference: Text::new("qualification-account")?,
        registered_session_key: Some(Text::new("aq.attempt/qualification/1")?),
    })
}

fn refusals(context: &Context, meta: &Frame) -> Result<Value> {
    let memory = Memory::default();
    let mut wrong_source = context.clone();
    wrong_source.source.native_session_key = Text::new("wrong-session")?;
    let mut wrong_parser = context.clone();
    wrong_parser.parser.digest = Digest::of(b"different parser");
    let mut reasons = Vec::new();
    for (state, reason) in [
        (
            wrong_source,
            "native source does not match admitted session",
        ),
        (
            wrong_parser,
            "parser changed; explicit reconciliation required",
        ),
    ] {
        let error = normalize(&state, &memory, meta, 1)
            .err()
            .context("expected engine refusal")?;
        ensure!(error.to_string() == reason, "unexpected engine refusal");
        reasons.push(reason);
    }
    Ok(json!(reasons))
}

fn main() -> Result<()> {
    let claude = match std::env::args().skip(1).collect::<Vec<_>>().as_slice() {
        [] => false,
        [flag] if flag == "--claude" => true,
        _ => anyhow::bail!("usage: codex_qualification_replay [--claude] < native.jsonl"),
    };
    const MAX_BYTES: u64 = 32 << 20;
    let mut bytes = Vec::new();
    io::stdin().take(MAX_BYTES + 1).read_to_end(&mut bytes)?;
    ensure!(
        bytes.len() as u64 <= MAX_BYTES,
        "rollout exceeds size bound"
    );
    let initial = frame(&bytes[..bytes.len().min(MAX_READ_BYTES)], 0, false)?;
    let meta = initial.records.first().context("rollout has no records")?;
    ensure!(!meta.oversized, "oversized session metadata");
    let row: Value = serde_json::from_slice(&meta.bytes)?;
    let native_key = if claude {
        &row["sessionId"]
    } else {
        ensure!(
            row["type"] == "session_meta",
            "first row is not session metadata"
        );
        &row["payload"]["id"]
    }
    .as_str()
    .context("missing session ID")?;
    let mut context = Context::new(source(native_key, claude)?, 4096)?;
    let refused = refusals(&context, meta)?;
    let mut memory = Memory::default();
    let mut usage_rows = Vec::new();
    let mut gaps = Vec::new();
    let mut offset = 0;
    let mut discarding = false;
    while offset < bytes.len() {
        let batch = if claude {
            let end = (offset + MAX_READ_BYTES).min(bytes.len());
            frame(&bytes[offset..end], offset as u64, discarding)?
        } else {
            // Match the admitted file reader's single complete Codex record limit.
            let end =
                (offset + aq_observation_engine::MAX_CODEX_TOOL_RECORD_BYTES).min(bytes.len());
            let len = bytes[offset..end]
                .iter()
                .position(|b| *b == b'\n')
                .context("Codex record incomplete or over the tool record limit")?
                + 1;
            Framed {
                records: vec![Frame {
                    start: offset as u64,
                    bytes: bytes[offset..offset + len].to_vec(),
                    oversized: false,
                }],
                consumed: len,
                partial: false,
                discarding_oversized: false,
            }
        };
        ensure!(batch.consumed > 0, "rollout has an incomplete final record");
        for record in batch.records {
            let delta = normalize(&context, &memory, &record, 1)?;
            for event in delta.events {
                event.validate()?;
                let provenance = event.body.provenance;
                ensure!(
                    provenance.parser == context.parser
                        && provenance.native_session_key
                            == *context.source.provenance_session_key()
                        && provenance.cursor
                            == (SourceCursor::Bytes {
                                start: record.start,
                                end: record.end()?,
                            }),
                    "incorrect event provenance"
                );
                match event.body.kind {
                    ObservationKind::Usage { usage } => {
                        let basis = match &usage.basis {
                            CounterBasis::Cumulative {
                                counter_id,
                                counter_generation,
                            } => {
                                ensure!(
                                    counter_id.as_str() == format!("codex-total:{native_key}"),
                                    "incorrect cumulative counter identity"
                                );
                                json!({"kind":"cumulative", "counter_generation": counter_generation})
                            }
                            CounterBasis::PerCall => json!({"kind":"per_call"}),
                        };
                        usage_rows.push(json!({
                            "offset": record.start,
                            "model": usage.call.model,
                            "basis": basis,
                            "counters": usage.counters,
                        }));
                    }
                    ObservationKind::Gap { reason, .. } => {
                        gaps.push(json!({"offset": record.start, "reason": reason}));
                    }
                    _ => {}
                }
            }
            memory.commit(&delta.rows);
            context = delta.context;
        }
        offset += batch.consumed;
        discarding = batch.discarding_oversized;
    }
    ensure!(!discarding, "rollout ends within an oversized record");
    println!(
        "{}",
        json!({
            "parser": context.parser,
            "usage": usage_rows,
            "gaps": gaps,
            "refusals": refused,
        })
    );
    Ok(())
}
