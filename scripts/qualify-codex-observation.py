#!/usr/bin/env python3
"""Compare a release-engine replay with a host-private Codex rollout."""

import argparse
import hashlib
import json
import os
import re
import subprocess
import sys
from datetime import datetime, timezone
from pathlib import Path

CLI_VERSION = next(h["cli_version"] for h in json.loads(
    (Path(__file__).resolve().parents[1] / "crates/aq-harness-catalog/harness-catalog.json").read_text()
)["harnesses"] if h["name"] == "codex")
MAX_TRANSCRIPT = 32 << 20
FIELDS = {
    "input": "input_tokens",
    "output": "output_tokens",
    "cache_read": "cached_input_tokens",
    "cache_write": "cache_write_input_tokens",
    "reasoning": "reasoning_output_tokens",
}
REFUSALS = [
    "native source does not match admitted session",
    "parser changed; explicit reconciliation required",
]


def replay(program, data):
    run = subprocess.run([program], input=data, capture_output=True, check=False)
    if run.returncode:
        # Child diagnostics stay off the qualification output.
        raise ValueError(f"engine replay exited {run.returncode}")
    return json.loads(run.stdout)


def native_rows(data):
    offset = 0
    for line in data.splitlines(keepends=True):
        yield offset, json.loads(line)
        offset += len(line)


def encode_row(row):
    return json.dumps(row).encode() + b"\n"


def expected_usage(data):
    model, previous_total = None, None
    models, versions = set(), set()
    usage, deltas, sample = [], [], None
    duplicates = 0
    for offset, row in native_rows(data):
        kind, payload = row["type"], row["payload"]
        if kind == "session_meta":
            versions.add(payload["cli_version"])
        if kind == "turn_context" and payload.get("model"):
            model = payload["model"]
            models.add(model)
        if kind != "event_msg" or payload["type"] != "token_count" or payload["info"] is None:
            continue
        info = payload["info"]
        total, last = info["total_token_usage"], info["last_token_usage"]
        if total == previous_total:
            duplicates += 1
            continue
        if model is None:
            raise ValueError(f"native usage at offset {offset} has no turn model")
        if info.get("last_usage_includes_reasoning") is not True:
            raise ValueError(f"unverified reasoning semantics at offset {offset}")
        counters, delta = {}, {}
        for field in [*FIELDS.values(), "total_tokens"]:
            value, increment = total[field], last[field]
            if any(type(v) is not int or v < 0 for v in (value, increment)):
                raise ValueError(f"missing or invalid native {field} at offset {offset}")
            expected = increment if previous_total is None else previous_total[field] + increment
            if expected != value:
                raise ValueError(f"native {field} at offset {offset} disagrees with last usage")
        if not last["total_tokens"] or last["total_tokens"] != last["input_tokens"] + last["output_tokens"]:
            raise ValueError(f"inconsistent native total at offset {offset}")
        for counter, field in FIELDS.items():
            counters[counter] = {"kind": "known", "value": last[field]}
            delta[counter] = last[field]
        usage.append({
            "offset": offset, "model": model, "counters": counters,
            "basis": {"kind": "per_call"},
        })
        deltas.append(delta)
        previous_total = total
        if sample is None:
            sample = offset, row
    if versions != {CLI_VERSION} or len(models) != 1 or len(usage) < 2:
        raise ValueError(f"expected a single-model CLI {CLI_VERSION} rollout with at least two distinct totals")
    return sorted(models), usage, deltas, duplicates, sample


def probes(program, data, sample):
    offset, row = sample
    end = data.index(b"\n", offset) + 1
    row["payload"]["info"]["last_token_usage"]["input_tokens"] += 1
    repeated = replay(program, data[:end] + encode_row(row))
    row["payload"]["info"]["last_token_usage"]["input_tokens"] -= 1
    total = row["payload"]["info"]["total_token_usage"]
    saved = total.copy()
    total.pop("cache_write_input_tokens", None)
    total["reasoning_output_tokens"] = None
    missing = replay(program, data[:offset] + encode_row(row))
    total.update(saved)
    total["input_tokens"] = -1
    malformed = replay(program, data[:offset] + encode_row(row))
    return {
        "changed_last_usage_duplicate_suppressed": (
            len(repeated["usage"]) == 1 and not any(gap["offset"] >= end for gap in repeated["gaps"])
        ),
        "absent_and_null_counters_gap_without_usage": (
            not missing["usage"] and any(gap["offset"] == offset for gap in missing["gaps"])
        ),
        "negative_counter_yields_gap_without_usage": (
            not malformed["usage"] and any(gap["offset"] == offset for gap in malformed["gaps"])
        ),
    }


def qualify(args):
    cli_version = subprocess.check_output([args.codex, "--version"], text=True).strip()
    if cli_version != f"codex-cli {CLI_VERSION}":
        raise ValueError(f"installed CLI must report codex-cli {CLI_VERSION}")
    with args.codex.open("rb") as binary:
        cli_sha = hashlib.file_digest(binary, "sha256").hexdigest()
    with args.rollout.open("rb") as file:
        data = file.read(MAX_TRANSCRIPT + 1)
    if len(data) > MAX_TRANSCRIPT:
        raise ValueError("rollout exceeds size bound")
    models, usage, deltas, duplicates, sample = expected_usage(data)
    actual = replay(args.replay, data)
    parser = {"id": "codex-rollout-67f0994", "version": "0.0.1-engine", "digest": args.parser_digest}
    observed = actual["usage"]
    checks = probes(args.replay, data, sample) | {
        "parser_matches_pin": actual["parser"] == parser,
        "source_and_parser_refusals": actual["refusals"] == REFUSALS,
        "no_source_gaps": not actual["gaps"],
        "native_models_match": [(row["offset"], row["model"]) for row in observed]
        == [(row["offset"], row["model"]) for row in usage],
        "native_calls_and_cumulative_changes_match": [
            (row["offset"], row["basis"], row["counters"]) for row in observed
        ] == [(row["offset"], row["basis"], row["counters"]) for row in usage],
    }
    record = {
        "schema_version": 1, "harness": "codex", "parser": parser,
        "worker_source_revision": args.source_revision,
        "cli": {"name": "codex", "version": CLI_VERSION, "sha256": cli_sha},
        "transcript": {"sha256": hashlib.sha256(data).hexdigest()},
        "model_attribution": {"models": models, "verified": True},
        "counter_semantics": {"counter_basis": "native_message_call", "verified": True},
        "missing_values": {"absent_fields": "unknown_never_zero", "verified": True},
        "qualified_by": args.qualified_by,
        "qualified_at": datetime.now(timezone.utc).isoformat(),
    }
    print(json.dumps({
        "worker_source_revision": args.source_revision, "parser": actual["parser"],
        "cli": record["cli"], "transcript_sha256": record["transcript"]["sha256"],
        "checks": checks, "gaps": actual["gaps"], "refusals": actual["refusals"],
        "expected_usage": usage, "verified_native_deltas": deltas, "native_duplicates": duplicates,
        "replayed_usage": actual["usage"],
    }, indent=2))
    if not all(checks.values()):
        return 1
    if args.qualification is None:
        return 0
    record["transcript"]["path"] = str(args.rollout.resolve())
    fd = os.open(args.qualification, os.O_CREAT | os.O_EXCL | os.O_WRONLY, 0o600)
    with os.fdopen(fd, "w") as file:
        json.dump(record, file, indent=2)
        file.write("\n")
    return 0


def main():
    command = argparse.ArgumentParser(description=__doc__)
    for name in ("codex", "rollout", "replay"):
        command.add_argument(f"--{name}", type=Path, required=True)
    command.add_argument("--parser-digest", required=True)
    command.add_argument("--source-revision")
    command.add_argument("--qualified-by")
    command.add_argument("--qualification", type=Path, help="write a private Server record after passing")
    args = command.parse_args()
    if not re.fullmatch(r"[0-9a-f]{64}", args.parser_digest):
        command.error("expected a full parser digest")
    if args.source_revision and not re.fullmatch(r"[0-9a-f]{40}", args.source_revision):
        command.error("expected a full source revision")
    if args.qualification and not (args.source_revision and (args.qualified_by or "").strip()):
        command.error("a qualification record requires the release revision and qualifier")
    try:
        return qualify(args)
    except (OSError, ValueError, KeyError, TypeError, subprocess.SubprocessError) as error:
        print(f"qualification input or replay failed ({type(error).__name__})", file=sys.stderr)
        return 2


if __name__ == "__main__":
    sys.exit(main())
