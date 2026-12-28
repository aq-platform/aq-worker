# Antigravity CLI 1.5.25 qualification evidence

Recorded on 2026-12-07 in the AQ docker-local task sandbox. The sandbox runs Linux 6.18.58.1-microsoft-standard-WSL2 x86_64 on Debian bookworm (glibc 2.36), as uid 0 with `CapEff 0`, `NoNewPrivs 1` and seccomp mode 2. The findings are in
[`../../antigravity-cli-qualification.md`](../../antigravity-cli-qualification.md).

## How the streams were recorded

No Google login or real API key was used. Every run used the documented Gemini API-key route:

- `modelProvider: "gemini"` in the settings;
- `GEMINI_API_KEY` set to a random `aq-gemini-<64 hex>` value generated at run time, the same shape as AQ's proxy capability;
- `GOOGLE_GEMINI_BASE_URL` pointing at `recorder/stub.py`, a scripted loopback Gemini API stub.

The stub logs the shape of each request (path, query, header names, body keys, declared tool names, `generationConfig`), never the key. It answers with a function call (`STUB_CALL`) for prompts that contain `STUB_TOOL`, and with a fixed text reply otherwise. With `STUB_MODE=error` it answers an HTTP error, and with `STUB_HANG_AFTER_TOOL` it hangs. All model content in the fixtures is stub text, so there are no private transcripts. `agy` ran under `env -i` with only `PATH`, `HOME` (a fresh private directory), `AGY_CLI_DISABLE_AUTO_UPDATE=true`, `GEMINI_API_KEY` and `GOOGLE_GEMINI_BASE_URL`. A few early runs also set `TERM=dumb` and `LANG=C.UTF-8`; see `recorder/run.sh` and `recorder/cancel.sh`.

Redaction (`recorder/export.py`):

- run directories become `/work/ws` (the workspace, the process cwd) and `/work/home` (the private `HOME`);
- the binary path becomes `<agy>`;
- the `--settings` directory becomes `/etc/aq-agy`;
- loopback ports become `<port>`;
- OAuth `state` and `code_challenge` values become `<redacted>`.

A scan of this directory for the proxy capability shape, JWT-like strings, Anthropic, AQ and Google API-key prefixes, OAuth access and refresh tokens and private-key headers finds nothing (the classes are listed in the qualification document's Verification section).

`POLICY` in `streams/index.json` is `runtime/policy-home-settings.json`. The `--settings` file used by fixtures 21, 22 and 24–27 is `runtime/policy-settings.json`.

## Files

| Path | Content |
| --- | --- |
| `distribution/digests.txt` | Installer, manifest and archive URLs; archive sha512/sha256; binary sha256; `--version`; Go toolchain |
| `distribution/manifest-*.json` | Release manifests for linux_amd64, linux_amd64_musl and linux_arm64, as served on 2026-12-07 |
| `distribution/help.txt` | `agy --help` and `agy help acp\|install\|models\|usage\|conversations\|update` |
| `streams/index.json` | For every fixture: exact argv, settings source and exit code |
| `streams/NN-*.stream.jsonl` | stdout of `--output-format stream-json`, one event per line |
| `streams/NN-*.stderr.txt` | stderr, when non-empty |
| `streams/NN-*.requests.jsonl` | The stub's log of the requests `agy` sent to the model endpoint |
| `streams/18..20-*.ps-*.txt` | Process tree before and after the signal |
| `streams/24-*.stdin.jsonl`, `streams/27-*.txt` | The stdin used by fixture 24; fixture 27's two runs, summarised |
| `runtime/declared-model-tools.json` | The 15 function declarations sent to the model (name, parameter types, required) |
| `runtime/init-tools.json` | The 60 tool names listed by the `init` event |
| `runtime/native-transcript*.jsonl` | The CLI's own per-conversation transcript (`brain/<id>/.system_generated/logs/`) for fixture 04's settings |
| `runtime/home-state-tree.txt` | Every file `agy` wrote under the private `HOME` |
| `runtime/egress.txt` | Network egress apart from the model endpoint |
| `runtime/models-api-key-route.txt` | `agy models` on the API-key route |
| `runtime/policy-*.json` | The settings bytes used by the fixtures |
| `runtime/workspace-hook.txt` | A repository `.agents/hooks.json` running unprompted |
| `recorder/` | The stub, the run drivers and the exporter used for all of the above |

## Event coverage required by the task

| Required | Fixtures |
| --- | --- |
| Assistant message | 01, 02 (`agent_response` `ACTIVE` deltas then `DONE`), 24 (stdin input) |
| Tool call | 03, 04 (`tool` `ACTIVE`/`DONE` with `tool_info.output`), 08 and 09 (`ERROR` with `tool_info.error`), 05, 06, 10 and 29 (soft-denied, `denied_actions`), 11 (`ask_question` as `unknown`), 12 (`search_web`) |
| Usage / model attribution | 02 and 23 (`init.model`, per-step `usage`, `thinking_tokens`), the `requests.jsonl` model path, `runtime/native-transcript.jsonl` `model` |
| Error | 14 (400, exit 3), 15 (429 retried, exit 3), 16 (unknown model, exit 1), 17 (no auth, exit 1), 21 (print timeout, exit 3), 25 (empty `-p`), 26 (no key), 27 (slash command, exit 2) |
| Completion | Every `result` event: `SUCCESS` in 01–13, 22–24 and 28–29; `ERROR` with `finished_reason` `error`, `interrupted` (18–20) or `print_timeout` (21) |
