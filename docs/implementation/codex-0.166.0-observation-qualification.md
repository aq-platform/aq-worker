# Codex 0.166.0 observation replay

The selected worker release fails model attribution on an original Codex
0.166.0 rollout. The corrected engine passes replay of those same bytes.
Release authorization and fresh AQ observation acceptance remain pending.

## Release and CLI identity

| Worker source | Revision | Codex parser SHA-256 |
| --- | --- | --- |
| Hosted worker identified by Server PR #496 | `2052f6f5c7879e31f047e654eb40e72ec945f199` | `cc88934723d19e09123b50bb5325f2b2cdb5bfbdd2cb8c306273e0292d066de3` |
| Hosted worker identified by Server PR #496 | `661f58e750e6ea4a6b2f1479581409d4eae722b7` | same |
| Server's pinned 0.5.1 candidate | `e192de5cb5cfb46a35ae2fdf7c6b0f16bb4f945c` | same |
| Worker main supplied to the sandbox | `21c4bb88b42fd3bcd9efb139409e0406cdf90d30` | same |
| Corrected working tree based on that main | Unpublished | `e7aefe7420fc6e01370f89a09265dccce80b59bca09a9c932f5e0dc006937f1d` |

Compared the hosted and main revision archives from the worker repository
with the worker archive vendored by Server PR #496 at
`94bd6fe52125fabba0cbef8db2abfa0d6502244f`. Its archive matched the manifest
SHA-256 `84bcc2560aa5d0aed074942a64e791d9260d347345f6373ebd818973c83c10ec`.
All four archives contained identical bytes for the five inputs, listed
below in concatenation order relative to `crates/aq-observation-engine/src`.
The Server check independently recomputed the candidate parser reference
`codex-rollout-67f0994`, version `0.0.1-engine`, from the manifest-pinned archive.
[Server PR #496](https://github.com/aq-platform/aq-server/pull/496)

| File | SHA-256 before correction |
| --- | --- |
| `formats/codex.rs` | `4a24347cbb2e316acfa39518225c3304ba0330ab6bd3a8d59f198c379734e0db` |
| `normalize.rs` | `ca44cbeb6044c8fc1d0c4370efbca693910be88bd294a1f20033390f4aa99939` |
| `framing.rs` | `c6667a91fa185ff626e5ae243ffe318843e208585e726ae9ab2af308e6ff336c` |
| `json.rs` | `b9d23c2c4ee86f26870350227f50fe24291a856005d27c9bf7f7337029f8a166` |
| `rows.rs` | `ff25645938249e1b5d370de672bc68fea74a44c4e1f268afee4de48a72c8c228` |

The installed executable reported `codex-cli 0.166.0`. Its SHA-256 was
`b8a11fedf24b2dfb59a70c9e52b030f9a508dcd49cd2dd0d41956f4c785156b8`,
matching the worker's sandbox pin. On 2026-12-07, two successful turns in a
disposable session produced a rollout whose `session_meta.cli_version`
was `0.166.0`. The exact JSONL SHA-256 was
`d762c45b33ef9e1bf28c71dac1908e9843cebe6e14c97cf7049adc13a255eb21`.
The raw rollout and CLI output stayed on the capture host.
[Sandbox pins](../../packaging/sandbox/pins.json)

## Replay evidence

The replay used the archived candidate's engine in an optimized build, with
only the replay example added to drive its normal framing and normalization
APIs. An independent JSONL reader matched cumulative generation 1 observations
to the byte offsets of the native `event_msg/token_count` records. The
differences between consecutive totals matched the native `last_token_usage`
for all five counters. The two native turn contexts both named `gpt-6.1-sol`.

| Snapshot offset | Measure | Input | Output | Cache read | Cache write | Reasoning |
| ---: | --- | ---: | ---: | ---: | ---: | ---: |
| 103819 | Cumulative and first delta | 14191 | 5 | 12288 | 0 | 0 |
| 110363 | Cumulative | 28405 | 10 | 26368 | 0 | 0 |
| 110363 | Delta | 14214 | 5 | 14080 | 0 | 0 |

The released parser emitted `malformed` gaps at offsets 94619
(`world_state`), 102958 and 109501 (both `token_usage_record`). These are
top-level records with object payloads and no `payload.type`. The gaps
cleared attribution, so both usage events named `unattributed:source-gap`.
The runner exited 1 and wrote no qualification. The regression test
`codex_0_166_auxiliary_rollout_rows_preserve_model_attribution` failed against
the released parser with the same attribution error.

The fix recognizes those two auxiliary record types after verifying native
session identity. It preserves model context and continues to take usage
from `event_msg/token_count`. The same runner exited 0 against the corrected
tree, with two `gpt-6.1-sol` usage events and zero gaps. The native capture
contained zero duplicate snapshots and all five fields. Separate replay
probes derived from the first native snapshot suppressed a repeat with
changed last usage, preserved an absent cache-write field and null reasoning
field as `unknown/not_reported`, and emitted a gap with no usage for a
negative count. Both engines refused a foreign native session and a
mismatched persisted parser.

The Server PR's nine validator tests passed. Using the PR's example
accounting catalog populated with the selected harness versions, `check`
exited 1 with Codex `parser_drift` and Claude `authorized`. The same
validator's `authorize` command exited 1 for each of these probes using the
private real transcript as input where applicable.

- Release record with model attribution unverified
- Legacy parser or corrected worktree parser paired with the pinned release
- Different worker revision or CLI version
- Transcript SHA-256 mismatch

The corrected digest needs a published worker revision and manifest before
Server authorization can succeed. The sandbox provided no authority to change
the effective Server catalog or deploy that worker. No post-qualification
attempt, accepted observation, or production usage verification took place.
No Server catalog or historical refusal records were modified.

## Sandbox checks

The replay commands used the private copy under `/tmp/aq-codex-qualification`.
The failed release replay exited 1 with no record. The corrected replay
exited 0 with every diagnostic check true.

```sh
base=/tmp/aq-codex-qualification
python3 scripts/qualify-codex-observation.py --codex /opt/aq/bin/codex \
  --rollout "$base/capture/rollout.jsonl" \
  --replay /tmp/aq-target/codex-release/release/examples/codex_qualification_replay \
  --parser-digest cc88934723d19e09123b50bb5325f2b2cdb5bfbdd2cb8c306273e0292d066de3 \
  --source-revision e192de5cb5cfb46a35ae2fdf7c6b0f16bb4f945c \
  --qualified-by 'AQ worker qualification' --qualification "$base/capture/release-qualification.json"
python3 scripts/qualify-codex-observation.py --codex /opt/aq/bin/codex \
  --rollout /tmp/aq-codex-qualification/capture/rollout.jsonl \
  --replay /tmp/aq-target/codex-work/release/examples/codex_qualification_replay \
  --parser-digest e7aefe7420fc6e01370f89a09265dccce80b59bca09a9c932f5e0dc006937f1d
```

| Command | Outcome |
| --- | --- |
| `cargo test --locked -p aq-observation-engine --test normalizers codex_0_166_auxiliary_rollout_rows_preserve_model_attribution` before the fix | Exit 101 with incorrect attribution |
| `cargo test --locked -p aq-observation-engine --target-dir /tmp/aq-target/codex-work` after the fix | Exit 0, 25 tests passed |
| `cargo clippy --locked -p aq-observation-engine --example codex_qualification_replay --target-dir /tmp/aq-target/codex-work -- -D warnings` | Exit 0 |
| `python3 /tmp/aq-codex-qualification/server/scripts/test-observation-parsers.py` | Exit 0, 9 tests passed |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0 against runner baseline `21c4bb88b42fd3bcd9efb139409e0406cdf90d30` |

## Reproduce on the authorized capture host

Use an authenticated Codex 0.166.0 installation, a host-private directory,
and a disposable prompt. Set `CODEX_HOME` to the authorized Codex home and
`codex_bin` to the pinned binary's absolute path before running these commands.

```sh
umask 077
capture=$(mktemp -d)
mkdir "$capture/work"
cd "$capture/work"
"$codex_bin" exec --ignore-user-config --ignore-rules --skip-git-repo-check \
  --sandbox read-only -m gpt-6.1-sol --json 'Reply with alpha. Do not use tools.' \
  </dev/null >"$capture/first.jsonl" 2>"$capture/first.stderr"
thread=$(python3 -c 'import json,sys,uuid; print(uuid.UUID(json.loads(open(sys.argv[1]).readline())["thread_id"]))' "$capture/first.jsonl")
"$codex_bin" exec resume --ignore-user-config --ignore-rules --skip-git-repo-check \
  -c 'sandbox_mode="read-only"' -m gpt-6.1-sol --json "$thread" \
  'Reply with beta. Do not use tools.' </dev/null >"$capture/second.jsonl" 2>"$capture/second.stderr"
rollout=$(find "$CODEX_HOME/sessions" -name "rollout-*-$thread.jsonl" -type f)
```

Verify the chosen release archive against the Server manifest. In its
extracted source tree, copy only
`crates/aq-observation-engine/examples/codex_qualification_replay.rs` from
this checkout into the same relative path. Set `worker_checkout` to the
absolute path of this checkout and use the parser digest and revision from
the release. Invoke the Server validator with the same manifest.

```sh
export CARGO_TARGET_DIR=/tmp/aq-target
cargo build --release --locked -p aq-observation-engine \
  --example codex_qualification_replay --target-dir /tmp/aq-target/codex-release
python3 "$worker_checkout/scripts/qualify-codex-observation.py" \
  --codex "$codex_bin" --rollout "$rollout" \
  --replay /tmp/aq-target/codex-release/release/examples/codex_qualification_replay \
  --parser-digest "$parser_digest" --source-revision "$worker_revision" \
  --qualified-by "$operator" --qualification "$capture/qualification.json"
python3 "$server_checkout/scripts/check-observation-parsers.py" \
  --manifest "$manifest" --config "$effective_config" authorize \
  --qualification "$capture/qualification.json"
```

For a diagnostic worktree replay, omit `--source-revision`,
`--qualified-by` and `--qualification`. After authorization and an operator
rollout, follow the Server `verify-fresh` procedure with a fresh attempt
and verify that the source enrolled and its accepted usage model matches
the new rollout. [Server verification procedure](https://github.com/aq-platform/aq-server/blob/94bd6fe52125fabba0cbef8db2abfa0d6502244f/docs/operations/observation-parser-drift.md)
