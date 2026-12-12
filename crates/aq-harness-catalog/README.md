# aq-harness-catalog

`harness-catalog.json` is the shared source for the four executor harnesses.
The crate depends only on serde and serde_json and builds independently of the
worker workspace. Its build script derives all four harness CLI version constants from the catalog,
shared by mappers and admission policies. Model minimums and release feeds also live here. `catalog()` exposes typed
records and harness, route and observation lookups. Gemini has no executor and is deliberately absent.

`python3 scripts/package-admission.py` publishes a deterministic companion
archive and hash manifest under `protocol/releases/aq-harness-catalog-0.1.1.*`.
Keep published versions immutable; future catalog changes need a new package
version, matching admission dependency and publication-script entry.

To vendor into aq-server, run `python3 scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.1`, then install the resulting complete crate into
`vendor/aq-harness-catalog-0.1.1`, then use a version-pinned path dependency (or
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
Antigravity's fixed model list comes from the recorded 1.5.25 API-key-route
`agy models` output in `docs/implementation/evidence/antigravity-cli-1.5.25/`;
the signed-in model catalog remains unqualified. Other model lists are provider
selected. Observation sources use aq-observation's serialized Format and exact
parser artifact reference; update these pins when those parser sources change.
