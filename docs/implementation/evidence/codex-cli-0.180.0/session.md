# Codex CLI 0.180.0 update qualification, 2026-12-24

Task: `harness-cli-bump:codex:0.180.0` (pinned 0.177.3 → stable 0.180.0).
Runner main: `c6dc09e0d0296757ec06e6434a408e6044aeec07`.

## Release pins

`python3 -B scripts/harness-release-check.py` reported
`codex: pinned=0.177.3 latest=0.180.0` with the same URL, archive SHA-256,
executable SHA-256 and length as the ticket. Independent download:

```sh
curl -sSL -o codex.tgz https://github.com/openai/codex/releases/download/rust-v0.180.0/codex-x86_64-unknown-linux-musl.tar.gz
tar xzf codex.tgz --no-same-owner
sha256sum codex.tgz codex-x86_64-unknown-linux-musl; stat -c %s codex-x86_64-unknown-linux-musl
```

| Item | Observed |
| --- | --- |
| Archive SHA-256 | `5e71d014a798f154f0bf569f7b3b580b6506ddc3981fadbe8c7947c9bb8ea008` |
| Single member | `codex-x86_64-unknown-linux-musl` |
| Executable SHA-256 | `046cfe6da4cb02263537141873d63f8a7b457062aabc4a47d99a08c37ccec51b` |
| Executable length | `317412152` |
| `--version` | `codex-cli 0.180.0` |

`codex --help` lists `--no-daemon`, `-s/--sandbox`, `-m/--model`, `-C/--cd` and
`-c/--config`; `codex exec --help` lists `--sandbox`, `-m`, `--cd`, `--config`,
`--skip-git-repo-check` and `--json`. `-c/--config` is now labelled
"Deprecated" but is accepted. Setting `model_reasoning_effort` through
`--config` prints `Warning: -c/--config for model_reasoning_effort is
deprecated. Use --effort <LEVEL>.` and still applies the effort (the rollout's
`turn_context.effort` is `low`). The mapper argv is unchanged in this update;
moving to `--effort` is a follow-up.

## Companion helpers

npm platform archive
`https://registry.npmjs.org/@openai/codex/-/codex-0.180.0-linux-x64.tgz`
(registry shasum `6cf6c52cc644e4757d864ab707af1da9932b9393` verified; SHA-256
`237ce4730665925c4d49d870daf3a26605a24fdc60987abc939c47085ab44571`).
`vendor/x86_64-unknown-linux-musl/codex-package.json`: layoutVersion 1, version
0.180.0, entrypoint `bin/codex`, `codex-resources`, `codex-path`. Its `bin/codex`
is byte-identical to the release executable.

| Path | Bytes | SHA-256 |
| --- | --- | --- |
| `bin/codex-code-mode-host` | 58960408 | `9bfdaf2e6b076332cef23bc463e7546688400a5cb2ea9ccce45d31c0be907012` |
| `codex-path/rg` | 5220648 | `a60f4ad2206cb0234c077d9789231fd8a0f9895ff2e2dbbb3d2c944dc14b2613` (unchanged) |
| `codex-resources/bwrap` | 492984 | `91a245ea678a7ae642f383a22576c3c476d0d6d3e2321a553f3ed8d4d487ed74` |

## Recipes

`aq-worker ms1-definitions` (default and `provider_records` builds) gives the
Codex recipe body with `cli_version` 0.180.0 and otherwise unchanged fields:

| Recipe | Version | Digest |
| --- | --- | --- |
| `aq.codex-docker-local-result-local-recipe` | 1 | `6c899d207145f8e9ac8e7bf795f55258efe9d2d66a7e6cbd1e3a968535e6dfdd` |
| `aq.codex-docker-local-result-local-recipe` | 2 | `ee863b7ad5fa0beb8c09d69615f0e067ddc1d35408c0e1a1ab281d52ab20559a` |

Other harness recipe digests matched the catalog unchanged. IDs are unchanged.

## Offline CLI session (no provider)

No Codex login was available in this sandbox, so **no real provider call was
made**. The actual 0.180.0 npm layout (`bin/codex` with its adjacent
companions) ran against a scripted local Responses endpoint on 127.0.0.1 with a
fresh `CODEX_HOME`, the worker-shaped argv and an obviously fake API key built
at runtime:

```sh
codex --no-daemon exec --sandbox danger-full-access --skip-git-repo-check -m gpt-6.3-astra \
  --cd <work> --config 'approval_policy="never"' --config project_doc_max_bytes=0 \
  --config 'model_reasoning_effort="low"' --config 'openai_base_url="http://127.0.0.1:<port>/v1"' \
  --config features.code_mode=true --config features.code_mode_host=true --json '<prompt>'
```

Exit 0, two provider requests. Call 1 returned a code-mode `exec` tool call
that ran a shell command through the code-mode host; call 2 returned a message.
The command wrote the marker file and its output reached the second request. The
scripted usage was 100/10 cached/7/1 reasoning, then 200/20/14/2.

The rollout's record types match the 0.177.3 session's (`session_meta`,
`task_started`, `world_state`, `turn_context`, `thread_settings_applied`,
`item_completed`, `token_usage_record`, `token_count`, `task_complete`), plus the
tool-call rows. `last_usage_includes_reasoning` is `true` for
`gpt-6.3-astra`. With `gpt-5.1-codex` it is `false` on both 0.180.0 and 0.177.3
against the same scripted provider, so the flag follows model metadata, not
the CLI version.

`python3 -B scripts/qualify-codex-observation.py --codex <0.180.0 executable> --rollout <private rollout> --replay /tmp/aq-target/debug/examples/codex_qualification_replay --parser-digest 09923750e9bc84e1e636a12fbfb55909041f420c9951ae12aa510d5646931240`
exited 0 with all eight checks true (parser pin, refusals, no gaps, models,
per-call and cumulative changes, three probes). The private rollout SHA-256 is
`69ece5cfbd23009d4e83f83923ee3e1e8e029a305e73aa7bb5989c259e35234a`.

The sanitized copy `crates/aq-worker/tests/fixtures/codex-offline-0.180.0.jsonl`
keeps all 23 records in order. It keeps usage, model and identity fields.
Message content, tool input and output, tool schemas, settings detail and paths
are removed. It is a real CLI rollout against an offline endpoint, not a
provider session, and replaces the 0.177.3 provider fixture as the
selected-version replay in `aq-observation-engine/tests/normalizers.rs`.

## Not done here

- A real provider session and a fresh worker-launched session on an upgraded
  node. Both need operator credentials and a rollout.
- aq-server vendoring of `aq-harness-catalog-0.1.5` and admission 0.3.10, its
  Definitions refresh and its catalog/routing checks. These belong to the
  separate aq-server repository.
- Sandbox image/template build, digest publication, allowlisting, and helper
  bundle staging.
