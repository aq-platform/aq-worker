# Staged slim sandbox runtime

Provider records 11 implements owner option B: opt in to a separate runtime;
the default image, default build and fleet remain unchanged. Contract: aq-server
`docs/specs/0022-provider-records-and-harness-bundles.md` at
`ec2f4a7e854379950d935d76fd1daf8e896ed8a2`.

The reviewed `worker-image` workflow validates the slim variant on pull requests
and publishes `ghcr.io/aq-platform/aq-sandbox-runtime:slim-sha-<worker commit>`
only on main. It never moves the default tag. The scratch transport carries AQ
tools (`aq` is AQ's command client, not a model harness), worker and session host;
project templates supply the OS, git, tmux and project tools. It contains no
Claude, Codex, OpenCode, Antigravity, Gemini or Node. Legacy pins remain in
`pins.json` for the default; `package-sandbox.py --variant slim` emits pins and
checksums containing only git, tmux, aq-git and aqv2.

## Add a provider and import its login

Use a server and node built with `provider_records`. In Settings → Providers,
choose Add provider, provider/account, credential kind and machines, then follow
the displayed sign-in/import instructions. The login is created by the provider's
CLI on the owner's machine, never inside the image. For Google:

```sh
aq provider login import google --file ~/.gemini/antigravity-cli/antigravity-oauth-token
```

The CLI alternative is `aq provider add`. Use `aq provider add --help` for the
server's registered argument schema: supply operation_id (reuse it for retries),
provider `google`, credential_kind `antigravity_oauth_token`, account_reference,
endpoint_reference and machines (`all` or selected node UUIDs). For example,
replace the account/endpoint references with your own stable names:

```sh
aq provider add --operation-id "$(uuidgen)" --provider google \
  --credential-kind antigravity_oauth_token --account-reference owner-google \
  --endpoint-reference google-subscription --param 'machines="all"'
```

Import the login with `--record-id` when several accounts share the provider. Local Ollama uses
credential kind `none` and machine-local host/port entries instead of a login.
After adding, select models in Intelligence. Check Settings for installed bundle
status on each chosen machine; catalog disagreement or download failure must be
resolved before admission. Adding a provider needs no worker restart or image
rebuild. The node needs internet access to the catalog's pinned vendor URLs.

## Opt in and roll back

After the reviewed workflow publishes, retain the current template digest and
its allowlist/native configuration for rollback. Read the slim tag's immutable
digest from the job summary. In the template builder configuration, set
`runtime_image` to `ghcr.io/aq-platform/aq-sandbox-runtime@sha256:<that digest>`.
Build/finalize a new template name/version with the existing template tooling
(see `packaging/sandbox/templates.md`), leaving the default template intact.
The slim manifest has `runtime_variant: slim`, no Node and an empty harness list.
Its finalized allowlist and provenance omit `harness_versions`; versions come
from installed node bundles.

Stage the new template with the installer's existing `--template NAME@VERSION`,
`--template-allowlist FILE` and `--template-image IMAGE@sha256:DIGEST` arguments.
Use a provider-records worker and server on a selected validation machine only.
No `template-harnesses.json`, OpenCode/Antigravity template flags or
`template_harness_qualifications` are needed. Stale template opt-in files are
ignored for bundle-only allowlists. Do not copy legacy native opt-in fields into
a slim profile. Confirm bundle inventory before launching each harness, including
hand-started sessions, and retain attempt IDs and results.

To roll back, finish/drain the validation machine's active sessions and restore
the saved default template digest and matching native/allowlist configuration
through the same installer update path. Keep installed bundles available while
sessions reference them. This ticket makes no fleet or default cutover.

The existing default still needs its pinned agent/Node/Gemini inputs and retains
the template opt-in support described in `template-rollout.md` and
`opencode-node.md` for older workers/servers. Those compatibility instructions
apply to the default, not this slim path.

## Repeatable validation and remaining evidence

Local source checks:

```sh
python3 -B -m unittest scripts.tests.test_package_sandbox -q
PYTHONPATH=scripts/tests python3 -B -m unittest test_template_tool.BuildTests.test_slim_reviewed_entry_omits_template_harness_versions -q
python3 -m pytest -q packaging/service/tests/test_install.py -k 'slim_template or hosted_installer_and_receiver_apply'
CARGO_TARGET_DIR=/tmp/aq-target cargo test --locked -p aq-node-service --features provider_records --lib harness_bundles::tests
```

CI builds the OS and slim runtime, composes them, verifies no agent CLI is
installed, fetches all four catalog bundles with archive and executable digest
checks, mounts each read-only and runs its actual `--version` without networking
or credentials. Repeat with `python3 -B scripts/slim-sandbox.py check /tmp/slim-bundles
--image COMPOSED_IMAGE`. These are real executable smoke launches, not authenticated
provider attempts. The Rust tests separately exercise launch guards and refusal
of changed bundles before credential access using executable fixtures.

The workflow enforces at most 150,000,000 compressed bytes for the runtime's
OCI layers before publishing and records registry layer sizes and the immutable
digest afterward. After merge, inspect the `slim-runtime` job summary; repeat:

```sh
docker buildx imagetools inspect --raw "$SLIM_IMAGE@$DIGEST" > /tmp/slim-registry.json
python3 -B scripts/slim-sandbox.py size /tmp/slim-registry.json
```

No registry measurement or real container launch has been obtained in the AQ
sandbox (Docker/Podman unavailable). Publication is deferred to reviewed CI.
Authenticated attempts and hand-started sessions on a selected machine remain
staged operational verification; record each of Claude, Codex, OpenCode and
Antigravity separately before considering any later cutover.

### Sandbox evidence (2026-12-16)

- `python3 -B -m unittest scripts.tests.test_package_sandbox -q`: 20 passed,
  including slim input exclusion, slim manifest validation and the compressed
  size boundary (150,000,000 accepted; 150,000,001 refused).
- `AQ_TEMPLATE_BINARY=/opt/aq/bin/aq-worker PYTHONPATH=scripts/tests python3 -B -m unittest test_template_tool test_boat_materialize -q`:
  35 passed. The embedded-tools smoke test uses the sandbox-provided worker;
  Python source tests exercise this checkout's changes.
- `PYTHONPATH=/tmp/aq-python python3 -B -m pytest -q -o cache_dir=/tmp/aq-pytest-cache packaging/service/tests/test_install.py -k 'slim_template or hosted_installer_and_receiver_apply'`:
  10 passed, 202 deselected; covers ignoring a stale opt-in on slim, replacing
  a template without baked versions, and preserving default opt-in behavior.
- `export CARGO_TARGET_DIR=/tmp/aq-target; cargo test --locked -p aq-node-service --features provider_records --lib harness_bundles::tests -- --nocapture`:
  15 passed, including all four executable fixture launches and changed-bundle
  refusal before credential access. Actual vendor/container launches remain
  unrun here for all four harnesses.
- `python3 scripts/build-budget.py --base-dir /aq/main`: passed, 105 integration
  binaries and 65,243 aq-worker library lines. Baseline is runner-provided main
  `426b209549aba75b9d62dcc9f8b67e622647b008` at `/aq/main`.
- Workflow YAML parsed with PyYAML, every `run` step passed `bash -n`, and changed
  Python entry points passed `ast.parse`.

The broader installer selection including `restage_replaces_the_template`
returned 10 passed and one failure: this sandbox's Python tarfile lacks
`extractall(filter="data")`. Running that existing test in `/aq/main` reproduced
the same failure. No unrelated compatibility fix was made. Python test tools
were downloaded under `/tmp/aq-python`; build outputs are under `/tmp/aq-target`.
Registry digest/size, vendor container smoke launches, authenticated attempts
and manual sessions await the reviewed workflow and staged validation described
above. No registry push, default tag update or production change ran here.

The failing baseline reproduction command was
`PYTHONPATH=/tmp/aq-python python3 -B -m pytest -q -o cache_dir=/tmp/aq-pytest-main /aq/main/packaging/service/tests/test_install.py -k restage_replaces_the_template`
(one failed, 209 deselected). The initial broader worktree command was
`PYTHONPATH=/tmp/aq-python python3 -B -m pytest -q packaging/service/tests/test_install.py -k 'slim_template or hosted_installer_and_receiver_apply or restage_replaces_the_template'`
(10 passed, one failed, 201 deselected).
