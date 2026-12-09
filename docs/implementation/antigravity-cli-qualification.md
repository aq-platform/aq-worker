# Antigravity CLI qualification for unattended sandbox runs

Task `d299c22a-ee0a-4af9-bfa9-0b705635e7ef`, a slice of owner task `385fa29d-c8bd-4bd1-9360-525ef58d21ce` (Antigravity CLI harness support). main at `087445596d59` has no Antigravity adapter, observation format or launch path. This document records the research, so that the follow-up slices (recipe, private home, bundle pin, reader, catalog) can be built without repeating it. It follows the I2 (Gemini) and I3 (OpenCode) qualifications.

Evidence: [`evidence/antigravity-cli-1.5.25/`](evidence/antigravity-cli-1.5.25/README.md). Fixture numbers below (`F04`) refer to `streams/NN-*` there; `streams/index.json` gives each fixture's exact argv and exit code.

## Verdict

| Question | Answer |
| --- | --- |
| Qualified for **container** confinement | **Yes**, on the Gemini API-key route through AQ's existing loopback proxy, with the recipe below. |
| Qualified for **native** confinement | **No.** `agy --sandbox` uses Linux namespaces, and inside the AQ container every sandboxed command fails with `fork/exec …: operation not permitted` (F13). `auto` mode, which needs that sandbox, is unavailable and falls back to default mode (F28, same result as F10). |
| Auth route AQ can lease | **Gemini API key through `GeminiApiProxy` (SBX7).** The agent sees only the attempt-local `aq-gemini-<64 hex>` capability in `GEMINI_API_KEY`, and `GOOGLE_GEMINI_BASE_URL` is the proxy origin. No credential file is written to the home or the workspace. The Google login (subscription) and ADC routes are **not qualified**; see Authentication. |
| Headless | Yes: `--input-format stream-json --output-format stream-json` with the prompt on stdin (F24), or `-p <prompt>`. The NDJSON event stream carries messages, tool calls, per-step usage, errors and a terminal `result` event. |
| Not met / open | No live run against Google: no key or login was used in this sandbox, and every model turn came from a scripted stub. Subscription and ADC auth, subagent/swarm/schedule tools, workspace MCP servers and the managed admin settings file are not qualified. See Limits. |

## 1. Version, distribution, offline behaviour

| Item | Value | Evidence |
| --- | --- | --- |
| Pinned version | **1.5.25** (`agy --version`) | `distribution/digests.txt` |
| Distribution | Google's installer `https://antigravity.google/cli/install.sh` reads a per-platform manifest from `https://antigravity-cli-auto-updater-974169037036.us-central1.run.app/manifests/<platform>.json` (`version`, `url`, `sha512`), downloads the tarball and checks its SHA-512. AQ should not run the installer: it also runs `agy install`, which edits shell profiles. Pin the archive URL and digests directly, as for Codex in `packaging/sandbox/pins.json`. | `distribution/manifest-*.json` |
| Archive | `https://storage.googleapis.com/antigravity-public/antigravity-cli/1.5.25-4542227695927296/linux-x64/cli_linux_x64.tar.gz`, sha256 `1b46028b579c9e14ddff352caa5d921a4e9c6bd81cdfa936ab4c48ec5c217210` (sha512 `b14aeb6b…f85e0a`, which matches the manifest), 108,905,425 bytes, single member `antigravity` | `distribution/digests.txt` |
| Binary | `antigravity`, sha256 `f3eb9b40b736feb411c086e41f2bb314af91470c60d4fe1973125482f983e449`, 318,768,104 bytes. A Go 1.28 binary (`go1.28-20261102-RC01`, boringcrypto) dynamically linked against glibc only (`libc`, `libm`, `libpthread`, `libdl`, `librt`, `libresolv`); it runs on the bookworm base. The model client is `google-genai-sdk/1.80.0`. | `ldd`, `distribution/digests.txt` |
| Auto-update | **On by default.** Every run spawns a background update process (`auto_updater.go: Spawned background update process`) that queries the manifest service. **`AGY_CLI_DISABLE_AUTO_UPDATE=true` turns it off** (`Auto-update disabled via environment variable AGY_CLI_DISABLE_AUTO_UPDATE`). Installing the binary read-only under `/opt/aq/harnesses` also prevents replacement. | `runtime/egress.txt` §A, §C; docs `cli/troubleshooting` |
| Offline | With auto-update off, the only egress apart from the model endpoint is telemetry: `POST https://play.googleapis.com/log` (two CONNECTs through a refusing proxy; one DNS lookup plus one Google address with no proxy). When it is refused the run still succeeds with exit 0, and the CLI logs `Failed to shutdown telemetry client … Forbidden`. No setting or variable turns it off in print mode: the docs say telemetry "is saved with your account", and an API-key session has no account. Only the ACP server (`agy acp`) lists a `--disable-telemetry` flag (`distribution/help.txt`; not exercised). The container egress policy must refuse it. | `runtime/egress.txt` §A, §B |

The public changelog lags the binary: it lists v1.5.16 (2026-11-24) as the latest CLI release, while the manifest serves 1.5.25, built 2026-12-05. The docs were read on 2026-12-07 from the `.md` mirrors listed in `https://antigravity.google/llms.txt`: `docs/cli/headless`, `docs/install`, `docs/settings`, `docs/cli/reference`, `docs/permissions`, `docs/sandbox`, `docs/hooks`, `docs/rules`, `docs/skills`, `docs/cli/troubleshooting` and `docs/changelog`.

## 2. Headless mode

**Prompt supply.**
- `-p/--print/--prompt <text>` runs one turn and exits. An empty `-p ""` with the prompt on stdin is refused with `empty prompt`, exit 1 (F25).
- `--input-format stream-json` (requires `--output-format stream-json`) reads one `{"event":"user","message":{"content":"…"}}` per stdin line. It runs a turn for each line and exits 0 after stdin closes and the turn finishes (F24).
- **The recipe uses the stdin form.** It keeps the prompt out of argv (`/proc/<pid>/cmdline`, `MAX_ARG_STRLEN`) and matches how the Gemini recipe delivers its prompt.
- Slash commands in the input end the session with exit 2, unless `--disable-slash-commands` is passed; with it, the text goes to the model (F27).

**Event stream** (`--output-format stream-json`, NDJSON on stdout; diagnostics go to stderr):

| Event | Payload |
| --- | --- |
| `init` (once) | `conversation_id`; `init.cwd`, `init.tools` (60 names, `runtime/init-tools.json`), `init.permission_mode` (`request-review`; `always-proceed` with `--dangerously-skip-permissions` per the docs), and `init.model` **only when `--model` is passed** (F02 vs F01) |
| `step_update` | `step_index`, `state` (`ACTIVE`/`DONE`/`ERROR`), `step_type`. Observed types: `user_input`, `agent_response` (with `text_delta`, `duration_seconds`, `usage`), `tool` (with `tool_name`, `tool_info.{name,parameters,output,error{type,message}}`), `error_message` (no payload; one per failed model attempt, F15), and `unknown` (the `ask_question` tool, F11). `checkpoint` and `subagent_info` are documented but were not observed. |
| `result` (once per turn) | `status` (`SUCCESS`/`ERROR`; `CANCELED`/`INTERRUPTED`/`INVALID`/`WAITING`/`RUNNING` are documented), `response`, `error`, `finished_reason` (`error`, `interrupted`, `print_timeout`), `duration_seconds`, `num_turns`, cumulative `usage`, and `denied_actions[{action,display_name}]` when headless mode soft-denied a tool (F05, F06, F10) |

**Usage semantics** (F23, where the stub reported prompt 1300, cached 1024, candidates 6, thoughts 50):
- `input_tokens` = prompt − cached = 276;
- `cache_read_tokens` = 1024;
- `output_tokens` = candidates + thoughts = 56;
- `thinking_tokens` = 50, **contained in** `output_tokens`;
- `total_tokens` = input + output.

The per-step `usage` on an `agent_response` `DONE` is one model call. `result.usage` is the cumulative sum and must not be counted again.

**Model attribution.**
- The stream names the model only in `init.model`, and only when `--model` is passed (F02).
- `--model` takes an `agy models` slug that encodes the effort. `gemini-3.8-flash-medium` becomes `POST /v1beta/models/gemini-3.8-flash:streamGenerateContent?alt=sse` with `thinkingLevel: MEDIUM`. The default with no `--model` is `gemini-3.1-pro-low`, which becomes `gemini-3.1-pro-preview` with `thinkingBudget: 1024` (`requests.jsonl` of F01, F02).
- The native transcript records the slug per step (`runtime/native-transcript.jsonl`).
- An unknown slug fails before any request, with exit 1 (F16).

**Exit codes** (observed unless marked):

| Exit | When |
| --- | --- |
| 0 | `SUCCESS`, including runs whose tools were soft-denied (`denied_actions`) |
| 1 | Not authenticated: it waits **60 s** for a pasted OAuth code even with stdin at EOF, then fails (F17). Also: unknown `--model` (F16); `modelProvider: gemini` without `GEMINI_API_KEY` (immediate, stdout empty, F26); empty `-p` (F25); SIGTERM/SIGINT (`finished_reason: interrupted`, F18–F20) |
| 2 | Slash command or `control_request` in stream-json input (F27; `control_request` per docs only) |
| 3 | Provider error after retries: a 400 fails at once (F14); a 429 is retried with backoff, 9 requests over 131 s (F15); `--print-timeout` expiry (F21) |

stderr carries a machine-readable `AGY_ERROR: {"short_error","status","error_code","code_kind","retryable","error_id"|"reason"}` line for provider errors and timeouts (F14, F15, F21).

## 3. Configuration isolation

| What | Where | Relocated by |
| --- | --- | --- |
| Settings | `$HOME/.gemini/antigravity-cli/settings.json`. The CLI rewrites it at startup (normalises it and drops defaults). | **`--settings <file>`**: the docs say "Settings for this session only, never saved". It replaced the home file's permission rules entirely: a home `allow write_file(*)` had no effect (F22). The `--settings` file was never rewritten across five runs. |
| State, conversations, logs, native transcripts, extracted builtin skills/plugins, `bin/agentapi` shim, installation id, update lock | `$HOME/.gemini/antigravity-cli/` and `$HOME/.gemini/config/` (about 1.7 MB per fresh run) | `HOME` |
| Plugin secrets | `$HOME/.config/antigravity/plugin-secrets.json` (file storage, used when no D-Bus is present) | `HOME` |
| Hooks, MCP servers, rules, skills, plugins (global) | `$HOME/.gemini/config/{hooks.json,mcp_config.json,plugins/,rules/}`, `$HOME/.gemini/{AGENTS.md,GEMINI.md}`, `$HOME/.gemini/{antigravity-cli/,}skills/`, `~/.agents/skills` | `HOME` (fresh, empty) |
| Workspace customisations | `<ws>/.agents/{hooks.json,mcp_config.json,plugins/,skills/,rules/}`, `AGENTS.md`/`GEMINI.md` in the workspace and every parent folder up to the repository root | **Not relocatable.** A repository `.agents/hooks.json` `SessionStart` hook **ran unprompted** in headless mode, with its cwd in `.agents/` (`runtime/workspace-hook.txt`). |
| Managed policy | `/etc/antigravity/admin_settings.json` (a string in the binary; the changelog mentions `pluginControls`, and keys such as `mcpControls`, `browserControls` and `authControls` appear in the binary) | Not qualified: a `pluginControls.pluginsDisabled` file produced no log evidence of being read. |

All writes landed under `HOME` and the workspace. A `find / -xdev -newer <marker>` after a run showed nothing else (`runtime/home-state-tree.txt`). `HOME` must be disjoint from the workspace and not under `/tmp`: `/tmp` is implicitly writable for file tools (F07).

**Proposed `FORBIDDEN_ENVIRONMENT`.** The recipe sets only `HOME`, `PATH`, `AGY_CLI_DISABLE_AUTO_UPDATE`, `GEMINI_API_KEY` and `GOOGLE_GEMINI_BASE_URL`, and refuses every name below if the caller supplies it. Sources: (d) documented, (b) a variable name in the binary's strings, not individually exercised.
- Credential and endpoint selection:
  - `GEMINI_API_KEY`, `GOOGLE_GEMINI_BASE_URL` (recipe-owned) (d);
  - `GOOGLE_API_KEY` (d: ignored by the CLI, refused anyway);
  - `GOOGLE_VERTEX_BASE_URL`, `GOOGLE_GENAI_USE_VERTEXAI`, `GOOGLE_GENAI_USE_ENTERPRISE`, `GOOGLE_CLOUD_PROJECT`, `GOOGLE_CLOUD_LOCATION`, `GOOGLE_CLOUD_QUOTA_PROJECT` (d), `GOOGLE_APPLICATION_CREDENTIALS`;
  - `AGY_ADC_AUTH` (d), `AGY_ACCOUNT` (b), `AGY_CLI_FORCE_FILE_TOKEN_STORAGE` (b), `CLOUD_CODE_URL` (b);
  - `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`.
- State and config relocation that would bypass the private home or the `--settings` file: `ANTIGRAVITY_APP_DATA_DIR`, `ANTIGRAVITY_GEMINI_DIR`, `ANTIGRAVITY_CONFIG_REL_DIR`, `ANTIGRAVITY_EXECUTABLE_DATA_DIR`, `ANTIGRAVITY_SIDECAR_APP_DATA_DIR`, `ANTIGRAVITY_PLUGIN_SHIM_DIR`, `JETSKI_APP_DATA_DIR`, `XDG_CONFIG_HOME` (b).
- Control-plane injection: `ANTIGRAVITY_LS_ADDRESS`, `ANTIGRAVITY_CSRF_TOKEN`, `ANTIGRAVITY_PROJECT_ID`, `ANTIGRAVITY_CONVERSATION_ID`, `AGY_DEV_UI_URL`, `AGY_CLI_DISABLE_SAFETY_FILTERING` (b).
- Telemetry export: `ANTIGRAVITY_OTEL_*` and `OTEL_EXPORTER_OTLP_*` (b).

## 4. Authentication

| Route | Format and refresh | Leasable without a credential in the workspace? |
| --- | --- | --- |
| **Gemini API key** (`modelProvider: "gemini"` + `GEMINI_API_KEY`; `GOOGLE_GEMINI_BASE_URL` documented "to send model requests to a different Gemini-compatible endpoint") | No session and no file. The key is read from the environment on each run. With no key, startup fails at once (F26). Requests are `x-goog-api-key`-authenticated `POST /v1beta/models/<m>:streamGenerateContent?alt=sse`, plus `:generateContent` for `search_web` (F12). Across all recorded runs the CLI sent only `POST …:streamGenerateContent?alt=sse` (64 requests) and `POST …:generateContent` (1, the search). | **Yes. Chosen.** The existing `GeminiApiProxy` path policy (`streamGenerateContent`, `generateContent`, `countTokens`, optional `?alt=sse`) already admits exactly these requests. The capability never reached the home or the workspace: `recorder/run.sh` greps both for it after every run and found 0 files each time. |
| Google login (personal or business OAuth) | `agy` tries the OS keyring, and falls back to file storage when there is no D-Bus (or when `AGY_CLI_FORCE_FILE_TOKEN_STORAGE` is set). The token file's name, format and refresh behaviour could **not be observed**: no Google account is enrolled in this sandbox, and the binary only shows an `authstore` encoder. An unauthenticated headless run blocks for 60 s on an OAuth URL and a code prompt (F17). | Not qualified. It needs a real enrollment to find the file, its encryption and when it is refreshed in place. |
| ADC (`AGY_ADC_AUTH=true` + gcloud `application_default_credentials.json`) | A refreshable gcloud user credential or service-account file under the home | Not chosen: it puts a long-lived Google credential file into the agent home. |
| Proxy endpoint | `GOOGLE_GEMINI_BASE_URL` (Gemini API); `sandboxProxy` covers only sandboxed terminal commands | Used for the chosen route |

## 5. Permissions and approvals

The model sees 15 function declarations (`runtime/declared-model-tools.json`): `read_file`, `write_file`, `edit_file`, `run_command`, `manage_task`, `update_steps`, `send_message`, `schedule`, `invoke_subagent`, `define_subagent`, `manage_subagents`, `search_web`, `run_workflow`, `swarm`, `ask_question`. Rules take the form `action(target)` under `permissions.{allow,ask,deny}`, with precedence deny > ask > allow. In headless mode an action that resolves to "ask" is **soft-denied**: the step ends, the turn ends without another model call, the result is `SUCCESS` with `denied_actions`, and stderr says `jetski: … auto-denied` (F05, F06, F10).

| Need | Observed behaviour | Recipe |
| --- | --- | --- |
| Edit the workspace | Default mode asks for workspace writes, so headless denies them (F10). `--mode accept-edits` allows them (F03); so does an explicit `write_file(<ws>)` allow rule. | `--mode accept-edits` |
| Not leave the workspace (file tools) | With `accept-edits`, outside writes are soft-denied (F06), and outside reads such as `/etc/hostname` are soft-denied (F29, default mode; such reads are "ask" outside `auto` mode). The CLI's own `settings.json` is a "hardcoded system protection boundary" (F09). **`/tmp` is implicitly writable** (F07); `deny write_file(/tmp)` blocks it (F08). | `deny: ["write_file(/tmp)"]`; the workspace must not be under `/tmp` |
| Run build and test commands | Commands are "ask" by default and soft-denied (F05). `allow command(*)` runs them (F04). | `allow: ["command(*)"]` |
| No operator questions | `ask_question` returns `"A1: User Skipped"` to the model at once; there is no wait (F11, `requests.jsonl`). Permission prompts never block (soft deny). The only blocking prompt is the unauthenticated OAuth code wait (60 s), which the API-key route avoids. | `--disable-slash-commands`; API-key route |
| No unproxied web | `read_url`/`execute_url`/`mcp` are denied by rule. **`search_web` is not a `read_url` action:** it issues `POST /v1beta/models/gemini-3.1-flash-lite-preview:generateContent` with `tools: [{googleSearch: {}}]` through the same base URL, and the `read_url(*)` deny did not stop it (F12). The search runs at Google, not from the sandbox. Container egress stays limited to the proxy. | `deny: ["read_url(*)","execute_url(*)","mcp(*)"]`. Follow-up: have the proxy refuse bodies with `googleSearch`/`urlContext` tools if web search must be denied. |
| Repository hooks | `.agents/hooks.json` runs commands with no approval (`runtime/workspace-hook.txt`) | Contained only by the container, the same as `command(*)` |

`--dangerously-skip-permissions` (`always-proceed`) is not needed and is not used. Because `command(*)` is allowed, a shell command can write anywhere the agent uid can. File-tool rules are therefore advisory, and the **container is the boundary**, as with Gemini's `yolo`.

## 6. Confinement

- **Own OS sandbox.** `--sandbox`, `enableTerminalSandbox` and `auto` mode use Linux namespaces (macOS Seatbelt, Windows AppContainer). Inside the AQ container (NoNewPrivs, seccomp, no `CAP_SYS_ADMIN`; unprivileged `uid_map` writes fail) a sandboxed `run_command` fails with `fork/exec <agy>: operation not permitted` (F13). Native mode is refused, and the recipe never passes `--sandbox`.
- **Container mode: qualified** with the recipe below.
  - Writable paths are the private home, the workspace and `/tmp`. `/tmp` is denied to file tools.
  - The binary is read-only under `/opt/aq/harnesses`.
  - The only network peer is the loopback proxy; telemetry and auto-update are refused or disabled.
  - The CLI starts a "language server" inside the same process (it logs the `agy` pid as its own) on two random ports bound to `localhost` (`Language server listening on random port … for HTTPS (gRPC)` and `… for HTTP`).

## 7. Cancellation

| Signal | Result |
| --- | --- |
| SIGTERM to the `agy` pid during a tool call | Exits in 0.6 s with exit 1. It writes `result` `{status: ERROR, error: "interrupted", finished_reason: "interrupted"}` with the usage accumulated so far (F18). |
| SIGINT to the pid | Same, in 0.2 s (F19) |
| SIGTERM to the `agy` process group | Same, in 0.2 s (F20) |
| `--print-timeout 3s` | Exit 3, `finished_reason: print_timeout`, `AGY_ERROR … DEADLINE_EXCEEDED` (F21) |

**Child processes outlive `agy`.** `run_command` starts each command in its **own process group** (`sleep 300` had pgid = its own pid). After SIGTERM or SIGINT to `agy`, or to `agy`'s process group, the command was reparented to pid 1 and **kept running** (`*.ps-after.txt` for F18–F20). Stopping an attempt must therefore kill the whole container or cgroup. Signalling `agy` alone is only a graceful first step, used to obtain the final `result` event. The docker-local `stop` → `destroy` path satisfies this; a tmux or host-process launcher would not.

## 8. Proposed recipe (container, API-key proxy)

```rust
// crates/aq-worker/src/native/adapter/antigravity.rs (follow-up)
pub const ANTIGRAVITY_CLI_VERSION: &str = "1.5.25";
executable = "/opt/aq/harnesses/antigravity/agy"      // the pinned `antigravity` member, root-owned 0755
arguments  = [
    "--input-format", "stream-json", "--output-format", "stream-json",
    "--mode", "accept-edits",
    "--disable-slash-commands",
    "--model", <model.model>,                          // an `agy models` slug, e.g. gemini-3.8-flash-medium
    "--settings", "<settings_dir>/settings.json",
]
working_directory = <workspace>
environment = {
    "HOME": <private_home>,                            // 0700, disjoint from the workspace, not under /tmp
    "PATH": "/usr/local/bin:/usr/bin:/bin",
    "AGY_CLI_DISABLE_AUTO_UPDATE": "true",
    "GOOGLE_GEMINI_BASE_URL": <GeminiApiProxy origin, http://127.0.0.1:<port>>,
    "GEMINI_API_KEY": <GeminiApiProxy local capability, aq-gemini-<64 hex>>,
}
stdin  = one line {"event":"user","message":{"content":<prompt>}} then EOF
stdout = NDJSON event stream (observation source); stderr = diagnostics + AGY_ERROR lines
```

`<settings_dir>/settings.json` holds the bytes below. The runner writes it outside the home and the workspace, root-owned 0644 in a 0755 directory (for example `/run/aq/antigravity/<attempt>/`). `agy` reads it for the session and never writes it. Only keys exercised in the fixtures are included.

```json
{"modelProvider":"gemini","permissions":{"allow":["command(*)"],"deny":["write_file(/tmp)","read_url(*)","execute_url(*)","mcp(*)"]}}
```

Further rules:
- **Credential location.** The provider key stays in the runner's `GeminiApiProxy` memory (SBX7). The sandbox sees only the capability, in the environment. No auth file exists in the home.
- **Validation** (mirroring `gemini.rs`):
  - harness `antigravity`, `cli_version` `1.5.25`, provider `google`;
  - `reasoning == "default"`, because the effort is part of the slug;
  - no spending budget;
  - the model id is `[A-Za-z0-9._-]+`;
  - `Container` confinement declared and `Native` not declared;
  - absolute, normalised paths, with the home disjoint from the workspace and the settings directory disjoint from both;
  - the proxy origin is numeric loopback;
  - the capability matches `is_capability`;
  - `FORBIDDEN_ENVIRONMENT` (§3) is refused.
- **Optional:** `--print-timeout <attempt budget>` gives a clean `print_timeout` result before the controller kills the container.

## 9. Proposed observation mapping (stream-json → `ObservationKind`)

Proposed format id: `antigravity-stream-json-1.5.25`. The source is the attempt's stdout (NDJSON); the native transcript under `brain/` holds raw prompt text and is not read. The call key is `<conversation_id>/<step_index>`. Content goes to `ArtifactRef`s; the reader keeps no raw text, as the Gemini reader does.

| agy event | AQ observation |
| --- | --- |
| `init` | Source metadata: `conversation_id` → native session key; `init.model` → model for every `ProviderCall` (always present, because the recipe passes `--model`). No observation. |
| `step_update` `user_input` `DONE` | `TurnBoundary { in_turn: true }` |
| `step_update` `agent_response` `ACTIVE` | Accumulate `text_delta` for that `step_index` |
| `step_update` `agent_response` `DONE` | `TextReference { role: Assistant, content: <accumulated + final text_delta>, utf8_bytes }` when the text is non-empty. If `usage` is present, also `Usage` with `ProviderCall { provider: "google", account_reference, model: init.model, native_call_id: "agy-step:<conversation_id>/<step_index>" }`, `basis: PerCall`, `counters { input: input_tokens, output: output_tokens, cache_read: cache_read_tokens, cache_write: unsupported, reasoning: thinking_tokens }`, `category_semantics: MayOverlap` (reasoning ⊂ output; F23) |
| `step_update` `checkpoint` with `usage` (documented) | `Usage` as above, no text |
| `step_update` `tool` `ACTIVE` | `ToolStarted { call_id: "<conversation_id>/<step_index>", tool_name: tool_name }` |
| `step_update` `tool` `DONE` / `ERROR` | `ToolResult { call_id, content: tool_info.output or tool_info.error }`. Emit `ToolStarted` first when no `ACTIVE` was seen. |
| `step_update` `error_message` | No observation of its own: it has no payload, and there is one per retried attempt (F15) |
| `step_update` `unknown` (e.g. `ask_question`, F11) or `subagent_info` | `Gap { reason: UnsupportedFormat }` until a later version names them. Headless questions never wait, so there is no `Question` to emit. |
| `result` | `TurnBoundary { in_turn: false }`. When `status` is `ERROR` and `finished_reason` is `error`: `ProviderError { code: AGY_ERROR.status (e.g. RESOURCE_EXHAUSTED, INVALID_ARGUMENT), retryable: AGY_ERROR.retryable }`, read from stderr, falling back to `code: "error", retryable: false`. `interrupted` and `print_timeout` are process outcomes (cancelled, timed out), not provider errors. `result.usage` is cumulative and only cross-checks the per-step sum. `denied_actions` are attempt diagnostics with no `ObservationKind`. |
| Process exit | 0 → completed; 1 with `interrupted` → cancelled; 3 with `print_timeout` → timed out; any other non-zero → failed |

## 10. Catalog and routing changes (aq-server and aq-worker follow-ups)

- **Harness** `antigravity`, CLI version `1.5.25`. Template pin entry, shaped like Codex:
  - `url`: the archive above;
  - `archive_sha256` `1b46028b…217210`;
  - `archive_member` `antigravity`;
  - `sha256` `f3eb9b40…e449`.
  - Installed at `/opt/aq/harnesses/antigravity/agy`, with `agy --version` = `1.5.25` checked at build.
- **Provider** `google`: the same provider and API-key lease as the Gemini harness's API-key route. Model ids are `agy models` slugs; the 25 listed on the API-key route are in `runtime/models-api-key-route.txt` (`gemini-4-*`, `gemini-3.8/3.7/3.6-flash-*`, `gemini-3.1-pro-{high,low}`).
- **Capabilities**: `aq.harness.container-confinement` only. Not `aq.harness.confined-worktree` (native). Usage observation requires the reader above.
- **Routing**: an `antigravity` attempt needs a leased Google API key and a running `GeminiApiProxy`. No subscription login kind is needed for this route.
- **aq-worker**:
  - adapter recipe and `AntigravityAgentHome` (0700 home, root-owned settings directory);
  - bundle pin and credential-scan constants;
  - observation reader (format above);
  - optional proxy body policy refusing `googleSearch`/`urlContext` tools;
  - cancellation that kills the container or cgroup (§7).

## Verification

**Environment:** the AQ docker-local task sandbox (Linux 6.18.58.1-microsoft-standard-WSL2, Debian bookworm, uid 0, `CapEff 0`, `NoNewPrivs 1`, seccomp 2), with network access to Google's distribution endpoints. The runner's main checkout is `/aq/main` at `087445596d59e172e1df66781ba0a90a80863997`.

| Exact command | Result |
| --- | --- |
| `curl -fsSL …/manifests/linux_amd64.json`, then `curl` of the archive URL, `sha512sum` / `sha256sum` | sha512 matches the manifest; digests as in §1 |
| `HOME=<empty> agy --version` / `agy --help` | `1.5.25`; help in `distribution/help.txt` |
| `recorder/run.sh <name> <stub-mode> <prompt> [agy args]`, once per fixture (argv in `streams/index.json`) | 29 fixtures (F01–F29) with the exits listed there. Most came from `run.sh`; F17 and F24–F27 are direct `agy` invocations (argv in the index), and F18–F20 come from `cancel.sh`. 0 capability hits in the home or workspace after each `run.sh` run |
| `recorder/cancel.sh cancel-term TERM`, `cancel-int INT`, and `cancel-pgrp TERM` (process-group kill) | Exit 1, `interrupted` result; the `sleep 300` child survived each time (killed by hand afterwards) |
| `recorder/egress.py` as `HTTPS_PROXY`; `recorder/connwatch.py` sampling `/proc/net` | `runtime/egress.txt` |
| `python3 scripts/build-budget.py --base-dir /aq/main` (re-run against main `4e6818953bd5`) | `OK (full comparison; checkout /aq/main)`, exit 0 (105 test binaries; aq-worker lib 67341 lines, unchanged from main) |
| `python3 scripts/package-admission.py --check` | exit 0 |
| `diff -rq /aq/main /aq/work` | Only this document and `evidence/antigravity-cli-1.5.25/` are added |
| Credential scan of this document and the evidence (regular expressions for the proxy capability shape, JWT-like tokens, Anthropic/AQ/Google API-key prefixes, OAuth access and refresh tokens, PEM private-key headers) | No matches |

This change is documentation only, so no Rust code changed. After a CI `tests` failure in the `hibernation` binary on an earlier delivery, `cargo test -p aq-worker --locked --all-features --test hibernation` was run on this tree (identical to main `4e6818953bd5` apart from this document and its evidence): 17 passed, 0 failed.

## Limits

- **No live provider run.** Every model turn came from a scripted stub in this sandbox, which has no Google key or login. A live run with a real key, through `GeminiApiProxy` to `generativelanguage.googleapis.com`, is still needed. The request shapes (paths, `alt=sse`, `x-goog-api-key`) match the proxy's policy.
- The subscription (Google login) token file format and refresh behaviour, and ADC, were not observed (no account).
- Not exercised: `invoke_subagent`, `swarm`, `schedule`, `run_workflow`, `define_subagent` and `send_message`, which have no `action(...)` permission class; workspace `.agents/mcp_config.json` servers (whether they start despite `mcp(*)`); `/etc/antigravity/admin_settings.json`; `/var/tmp` writes. No documented setting that removes tools from the declared set was found.
- The native-sandbox failure was observed in this sandbox's seccomp/NoNewPrivs profile. A different container profile might allow namespaces, but native mode is still not proposed.
- Telemetry has no off switch, and relies on egress refusal.
- The docs and the binary are moving quickly (1.5.16 → 1.5.25 in under two weeks, and auto-update is on by default). Every version bump needs these fixtures re-recorded with `recorder/`.
