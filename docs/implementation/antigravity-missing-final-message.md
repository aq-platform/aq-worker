# Antigravity exit 0 without a final message

Task: 3689d2d9-1eb0-4628-bf3b-bd7b04c8d4b7. Harness: Antigravity CLI
1.5.25, Google `gemini-4-carbon-medium`.

## Root cause in the adapter

`aq-antigravity-mapper/src/docker_local.rs::run_cli` previously trusted the
CLI process exit status even when its stream did not supply a final response.
It saved the last `event: result` separately from the other stdout events, then
only wrote `/aq/out/stop.json` if that event existed. For `status: SUCCESS`
without a string `response`, it explicitly returned the CLI exit code without
writing the marker. Blank string responses also passed this branch. Thus exit 0
could escape with no usable final message. Intermediate `agent_response` text
is not proof of a completed turn and must not be promoted to a final answer.

The driver reads the final message from the stop marker, not from the raw
Antigravity transcript. Without it, there is no final-message evidence to post.
The result formatter also defaults the claimed `Changes` to `unknown` when
there is no final `Changes:` line; copied file evidence is recorded separately.
This explains the adapter's silent clean exit and unknown claimed changes; the
supplied probe summaries do not establish why the CLI omitted a usable response. In particular, they do not
prove whether the terminal event or only its response was absent.

The runner now emits a normalized error result with subtype
`error_missing_final_message` when CLI exit 0 supplies no nonblank successful
final response. It converts CLI exit 0 to adapter exit 1 in that case. Unsuccessful
terminal results retain their diagnostic or receive an explicit fallback and
also cannot return adapter exit 0. Marker writes remain atomic. Successful
assistant text still requires successful transcript publication; private error
markers still pass through the driver's credential redaction. Workspace
copy-back remains independent of whether the final message proves success.

## Regression coverage

The existing `docker_local_backend` test binary contains
`antigravity_runner_reports_typed_failure_for_exit_zero_without_final_message`.
Its real subprocess fixture exits 0 after writing a workspace file, with either
no terminal event, a successful result lacking `response`, or a blank response.
Each case runs with both API-key routing and a refreshed login. The test checks
adapter exit 1, the normalized failure subtype and text, rejection by
`proven_success` even with CLI exit 0, transcript publication, and the workspace
file's contents. Existing Antigravity tests cover normal final messages,
structured/stderr errors, cancellation, login refresh, redaction and copy-back.

## Retained probe evidence and deployment verification

The assignment supplies these references; this change does not modify them:

- Probe `20d1cc22-813a-483b-a649-774c30692ecd`, desktop `863c386e`, boot
  `f2d264ed`, worker release `0.5.1+a90cc889`.
- Generation 1 attempt `faea9a4f`, slot 5: result `d8fdd73d`, revision
  `e7fb2887`; exit 0, no final message, changes unknown.
- Generation 2 attempt `e81354f3`, slot 8, stopped at 07:53:51Z: report
  `dc85a6b6`, revision `a2ef49c3`; same symptoms.
- Probe comment `473e7522` holds the evidence. Both attempts are quiescent with
  retained Git custody and must be preserved.

Owner comment `5809e398-bf9c-455e-921d-5c6ea26f76aa` places the live rerun after
deployment of the fixed worker release. After deployment, reuse the same probe
and verify a final message and a known change set. This sandbox change neither
deploys the release nor reruns the desktop probe.
