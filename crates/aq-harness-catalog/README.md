# aq-harness-catalog

`harness-catalog.json` is the shared source for the four executor harnesses.
The crate depends only on serde and serde_json and builds independently of the
worker workspace. Its build script derives all four harness CLI version constants from the catalog,
shared by mappers and admission policies. Model minimums and release feeds also live here. `catalog()` exposes typed
records and harness, route and observation lookups. Gemini has no executor and is deliberately absent.

`python3 scripts/package-admission.py` publishes a deterministic companion
archive and hash manifest under `protocol/releases/aq-harness-catalog-0.1.6.*`.
Keep published versions immutable; future catalog changes need a new package
version, matching admission dependency and publication-script entry.

To vendor into aq-server, run `python3 scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.6`, then install the resulting complete crate into
`vendor/aq-harness-catalog-0.1.6`, then use a version-pinned path dependency (or
crates.io patch), as for aq-admission. Keep the JSON in the vendored copy: it is
embedded by `include_str!`. No workspace-inherited manifest fields or worker
crates are needed. Server catalog/compiled-recipe checks belong in aq-server.
Update the vendored copy with each worker catalog release.

For a CLI update, follow the [runbook](../../docs/operations/harness-cli-update.md)
and edit the catalog and sandbox pins together. CI's
`runtime_bundle` test verifies every harness pin field against the catalog;
`native_cli` tests verify compiled versions, adapter ids, profiles and recipe
references for all four harnesses. Without `provider_records` the compiled
recipes are `recipe` (version 1). With that off-by-default feature (spec 0022
section 3) a node launches each harness from its installed bundle: the
bundle is mounted read-only at `/opt/aq/harnesses/<name>` and its executable is
checked against `binary_sha256` in the sandbox. That runner change gives each
harness a new recipe, `bundle_recipe` (version 2, the version 1 body plus
`harness_bundle`). The same tests check the compiled recipes against it.

Bundle sizes are exact extracted executable lengths from the pinned archives,
not download sizes. Runtime dependencies are null: none needs Node. Routes are
metadata, not an assertion that every node enables them. `none` denotes the
credential-free OpenCode Ollama endpoint (`http://<machine-host>:<port>/v1`),
whose host and port remain machine configuration. Transport names describe the
existing subscription, proxy and restricted login-egress mechanisms.
Antigravity has exhaustive `routes[].allowed_models` for each credential kind.
The API-key list retains the recorded 1.5.25 output in
`docs/implementation/evidence/antigravity-cli-1.5.25/`; the signed-in list uses
the owner's 1.5.27 observation recorded in
`docs/implementation/evidence/antigravity-cli-1.5.27-signed-in/`.
The executable pin remains 1.5.25; the sandbox did not independently run the
signed-in catalog or qualify a new executable. `model_constraints.allowed_models`
is the union for credential-independent node advertisements. Admission must use
`supports_model_on_route` / `runnable_models_on_route` with the selected provider
and credential kind. Model names never select the provider: Claude through
Antigravity uses `google`, `antigravity_oauth_token` and `google_login_egress`.
`model_constraints.quota_pools` maps every Antigravity model to its provider pool:
`Gemini Models` or `Claude and GPT models`, each with weekly and five-hour windows.
Server admission must select that pool before checking its windows.

This release also publishes aq-admission 0.3.6 with the catalog 0.1.2 dependency.
The active legacy admission vendor's catalog dependency is advanced to 0.1.2
so workspace consumers share the new catalog. Other model lists are provider
selected. Observation sources use aq-observation's serialized Format and exact
parser artifact reference; update these pins when those parser sources change.

Catalog 0.1.3 and admission 0.3.7 add an explicit Antigravity bundle
recipe at version 3. Only the exact native_terminal_recipe reference selects
the interactive CLI, on either Google credential route. It uses the existing
owner-controlled tmux channel. The finite execution policy still disables
terminal input. Versions 1 and 2 keep their original headless behavior.
Installing the new worker alone does not select the new recipe. The deployment
must also install its adapter and advertise the matching qualification.

Catalog 0.1.5 and admission 0.3.10 pin Codex 0.180.0 on top of catalog 0.1.4 and
admission 0.3.9 (Claude Code 2.1.357). Only the Codex bundle pins
and the recipe digests derived from its version change; IDs, routes, models and
the `gpt-6.3-astra` 0.177.3 floor are unchanged. Earlier publications remain
byte-identical. Deploy the matching server catalog and worker together.

Catalog 0.1.6 and admission 0.3.11 pin OpenCode 1.19.6 on top of catalog 0.1.5 and
admission 0.3.10 (Codex 0.180.0, Claude Code 2.1.357). Only the OpenCode bundle pins
and the recipe digests derived from its version change; IDs, routes and models are
unchanged. Earlier publications remain byte-identical. Deploy the matching server
catalog and worker together.
