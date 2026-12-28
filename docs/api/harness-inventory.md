# Harness model capabilities

Machine control schema 3's `harnesses` entries retain name, version, installed,
waiting and bundle_digest. Two optional fields describe the **verified installed**
CLI using that node's compiled catalog:

- `runnable_models`: an exhaustive array for harnesses with a fixed model list.
  An empty list means none; omission means provider-selected, unless capabilities
  are unknown (see below).
- `unsupported_models`: known exact model IDs whose minimum CLI version is unmet.
  Present even when empty on a newly reporting installed harness. Omitted for
  uninstalled bundles and legacy workers: capability is then unknown.

Catalog `model_constraints.minimum_cli_versions` is an optional model-to-version
map. Floors compare numeric stable major/minor/patch triples, never strings;
malformed/prerelease installed versions fail a known floor. Unlisted models have
no known floor. `allowed_models`, when present, still bounds the exhaustive list.
Provider-selected model availability and account access remain provider decisions.

Servers must first require installed status and a matching archive digest, skip
models listed in `unsupported_models`, and require membership when
`runnable_models` is present. Missing legacy capability reports must not imply
support for a model with a catalog minimum: gate those candidates conservatively.
Do not infer support from a desired bundle that has not installed. The worker
recomputes capabilities after verified installation and on restart. Server routing
implementation belongs to subtask `e234817b-efc1-4334-b5fe-82ceffbb7607`.

The machine protocol fixture includes exhaustive, provider-selected, unmet-floor
and legacy entries. Version-free profile/recipe IDs replace old launch IDs with
no compatibility aliases; deploy server Definitions and workers as one cutover.
