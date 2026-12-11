# aq-harness-catalog

`harness-catalog.json` is the shared source for the four executor harnesses.
The crate depends only on serde and serde_json and builds independently of the
worker workspace. `catalog()` exposes typed records and harness, route and
observation lookups. Gemini has no executor and is deliberately absent.

To vendor into aq-server, copy this complete crate directory into
`vendor/aq-harness-catalog-0.1.0`, then use a version-pinned path dependency (or
crates.io patch), as for aq-admission. Keep the JSON in the vendored copy: it is
embedded by `include_str!`. No workspace-inherited manifest fields or worker
crates are needed. Server catalog/compiled-recipe checks belong in aq-server.
Update the vendored copy with each worker catalog release.

For a CLI update, edit the catalog and sandbox pins together. CI's
`runtime_bundle` test verifies every harness pin field against the catalog;
`native_cli` tests verify compiled versions, adapter ids, profiles and recipe
references for all four harnesses. These checks run without `provider_records`;
that off-by-default feature reserves the later runtime cutover. This slice
changes no runtime path or definition bytes.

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
