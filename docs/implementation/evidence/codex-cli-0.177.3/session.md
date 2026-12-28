# Codex CLI upgrade qualification, 2026-12-12

Release URL:
`https://github.com/openai/codex/releases/download/rust-v0.177.3/codex-x86_64-unknown-linux-musl.tar.gz`

Commands run in the supplied docker-local sandbox image:

```sh
curl -fL --silent --show-error https://github.com/openai/codex/releases/download/rust-v0.177.3/codex-x86_64-unknown-linux-musl.tar.gz -o /tmp/aq-codex-update/codex.tar.gz
tar --no-same-owner -xzf /tmp/aq-codex-update/codex.tar.gz -C /tmp/aq-codex-update
sha256sum /tmp/aq-codex-update/codex.tar.gz /tmp/aq-codex-update/codex-x86_64-unknown-linux-musl
stat -c %s /tmp/aq-codex-update/codex-x86_64-unknown-linux-musl
/tmp/aq-codex-update/codex-x86_64-unknown-linux-musl --version
```

Observed archive SHA-256: `bd983f2a0525cef736287e86eccc741b51867252eea891ecc2967ad6c83e191a`.
Binary SHA-256: `09896056e5ecc23fa753f5bc300cdde6bf0226f5d09aa2fe9f3e7271bfc72d5e`.
Exact length: `300445368`. Version line: `codex-cli 0.177.3`.
`python3 /tmp/aq-codex-update/verify-pins-and-ids.py` passed archive/binary pins,
all five worker flags in `--help`, all helper pins, and unchanged IDs against
runner main `0342db018a654e005098aaa7bbf5714f969b56f8` at `/aq/main`.

The npm platform archive was downloaded from
`https://registry.npmjs.org/@openai/codex/-/codex-0.177.3-linux-x64.tgz`
(SHA-256 `1f073be2c74e5e2377e7e0590ba428b1638f38e22939bc1796f8d9040187c008`).
Its `vendor/x86_64-unknown-linux-musl/codex-package.json` has layoutVersion 1;
its executable matches the release executable. The measured helper sizes and
hashes are recorded in `packaging/native-runtime/pins.json`.

## Real provider call

A private temporary home received the sandbox's already-provisioned login.
Authentication bytes and account/quota data are absent from this evidence.
With `CODEX_HOME=/tmp/aq-codex-update/session-home`, the exact subprocess argv was:

```sh
/tmp/aq-codex-update/package/vendor/x86_64-unknown-linux-musl/bin/codex --no-daemon exec --sandbox danger-full-access --skip-git-repo-check -m gpt-6.3-astra --cd /tmp/aq-codex-update --config 'approval_policy="never"' --config project_doc_max_bytes=0 --config 'forced_login_method="chatgpt"' --config 'model_reasoning_effort="low"' --json 'Reply with exactly AQ_CODEX_QUALIFIED. Do not read files or run tools.'
```

Exit status: **0**. Provider result: **AQ_CODEX_QUALIFIED**.
The CLI emitted `thread.started`, `turn.started`, `item.completed` and
`turn.completed`, with 11,484 input, 9,472 cached input and 10 output tokens.
Astra was reachable, so no substitute model was used.

Original private rollout SHA-256: `23c268b612901377ad5343ec4707874163b7cac2f74cc9d86b362b87dc4cf299`.
The retained fixture `crates/aq-worker/tests/fixtures/codex-real-0.177.3.jsonl` retains all 18 records in order, including
ordinals, public usage and model fields. Message content, tool schemas, private
runtime settings, paths, account and quota details were removed. It is a real
session excerpt with sanitization, not a synthetic version relabeling.
First rollout records (content removed):

```jsonl
{"timestamp":"2026-12-12T06:27:00.659Z","ordinal":0,"type":"session_meta","payload":{"id":"01a268ee-f159-71b0-bb8a-df653d916770","timestamp":"2026-12-12T06:27:00.543Z","cli_version":"0.177.3","model_provider":"openai","source":"exec"}}
{"timestamp":"2026-12-12T06:27:00.659Z","ordinal":1,"type":"event_msg","payload":{"type":"task_started","turn_id":"01a268ee-f5a7-7261-90de-8f8cbb83a4f0","model_context_window":258400,"collaboration_mode_kind":"default"}}
{"timestamp":"2026-12-12T06:27:08.159Z","ordinal":2,"type":"response_item","payload":{"type":"additional_tools","id":"at_01a268ef-12ff-7de3-8398-597e8edb53ed","role":"developer","tools":[]},"metadata":{"history_sequence":1,"sampled_through_sequence":0,"client_authored":false}}
```

The parser now recognizes `event_msg/item_completed` messages with nested
`UserMessage`/`AgentMessage` items and their `text`/`Text` parts. As before,
`world_state` and `token_usage_record` are auxiliary; `token_count` is the
single cumulative usage authority. The real-fixture normalizer test checks
both visible roles, both turn boundaries, model/counters and absence of gaps.
The older recorded fixture and its cumulative deduplication tests remain.

## Worker TUI arguments and notification

`python3 /tmp/aq-codex-update/tui-session.py` replayed the current sandbox's
worker-generated `/aq/in/args` in a PTY, replacing the model with
`gpt-6.3-astra`, selecting the new npm package's executable and redirecting
workspace, home and notification paths into `/tmp/aq-codex-update`.
The prompt was `Reply with exactly AQ_CODEX_TUI_QUALIFIED. Do not read files or run tools.`
The original recipe flags and configuration were retained, including
`--no-daemon --sandbox danger-full-access -m gpt-6.3-astra --cd ... --config ... --`.
The script answered terminal capability queries; it terminated the idle TUI
with SIGTERM only after the completed-turn notification appeared.
Observed output:

```json
{"notify_type":"agent-turn-complete","last_assistant_message":"AQ_CODEX_TUI_QUALIFIED"}
```

The TUI displayed `OpenAI Codex (v0.177.3)` and GPT-6.3-Astra. Its real rollout
contained the same record families, with 7,724 input and 12 output tokens.
The launcher script exited 0; the idle TUI's intentional post-result SIGTERM
was reported as process status -15.

This is a direct replay inside the supplied sandbox image, **not a complete
worker-to-Docker qualification**. `command -v docker` found no executable and
neither `/var/run/docker.sock` nor `/run/docker.sock` exists. No image was built
or published, no node restarted, and no full worker-launched replacement-image
session was verified. An operator must complete runbook step 4 on an upgraded
node. Tool execution was not exercised by these one-message provider probes.

## Original rollout replay

Both original private JSONL streams were also passed through the compiled
`codex_qualification_replay` example. Each produced one cumulative Astra usage
record and **zero gaps**. The parser artifact was
`codex-rollout-67f0994@0.0.1-engine`, digest
`91b8cd31117a8b00afe6de4ca0d42a600243b0986721d726f737fa2e64bcbab3`.
The replay also confirmed refusal of a wrong native session ID and a changed
parser digest. Only usage/provenance metadata was printed; no original content
was copied to the workspace. Exact replay commands and focused check outcomes
are in [checks.md](checks.md).
