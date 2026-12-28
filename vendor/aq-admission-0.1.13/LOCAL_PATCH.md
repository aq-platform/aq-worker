# Local interactive-session patch

This is the next source package for the explicit one-hour interactive policy. Previous vendor directories and archives remain unchanged. No archive/extracted-closure qualification is claimed here. The paired agent-q source supplies the admission policy implementation and focused test; terminal-protocol changes only its dependency/package version, preserving existing wire schemas. Policy2 and the default host permit remain capped at120000ms. Policy3 is selected only for the actual interactive factory and is bounded at3600000ms.


## 0.1.12 (MS1, aq-worker ms1/demo)

Mirror of aq-server `crates/aq-admission` 0.1.12: the long (schema 3) phase
policy also admits the docker-local Claude manifest (Claude 2.1.318,
`aq.claude-result-local-adapter`, terminal input off, container confinement
declared and native not declared). Everything else is byte-identical to 0.1.11.


## 0.1.13 (spec 0015, a worker node runs several agents)

Mirror of aq-server `crates/aq-admission` 0.1.13: adds `src/node_slots.rs` (the
`aq-node-slot` and `aq-node-slots` request headers, their format bound and
parsers) beside the pinned transport documents. No wire document, schema or
fixture changed; everything else is byte-identical to this repository's 0.1.12
mirror. The contract is aq-server `docs/specs/0015-multi-agent-nodes.md`;
`docs/operations/multi-agent-nodes.md` here lists the worker-facing fields.


## 0.1.13 (W1, Codex in the docker-local sandbox)

Mirror of aq-server `crates/aq-admission` 0.1.13 after W1s: adds
`src/docker_local.rs` (`DOCKER_LOCAL_PROFILES`, the exact docker-local
executors with their pinned recipe digests), and the long (schema 3) phase
policy in `src/preparation_shared.rs` admits each row of that table instead of
Claude alone. Both files are byte-identical to the server's; `src/lib.rs`
gains only the module and its export. The server's `never_started` and
`delivery_clock_interactive` modules are not mirrored: the worker does not use
them.


## 0.1.13 observation source (aq-server PR #180)

Adds `src/observation_source.rs`, byte-identical to aq-server
`crates/aq-admission/src/observation_source.rs` at c157c835, and its
`pub mod observation_source;` line in `src/lib.rs`: the observation catalog
entry a launch delivers in `manifest.modules`, and the source ID and session key
both sides derive from it. No wire document, schema or fixture changed.


## 0.1.13, no execution-lease ceiling in the contract

Mirror of aq-server `crates/aq-admission` (branch
`feat/no-admission-execution-ceiling`): `MAX_INTERACTIVE_EXECUTION_MS` is
removed. A schema-3 phase policy accepts any positive
`maximum_execution_lease_ms`, and the long schema declares that field and
`DeliveryClock.valid_for_ms` as integers with `minimum` 1 and no `maximum`. The
lease length is the owner's Setting, carried in the offer; this crate only
refuses zero.

- `src/preparation_shared.rs`: the same hunks as the server file, including
  the manifest label `scope`, now `explicit-interactive-lease` (it named a
  duration before).
- `src/transport.rs`: `validate_interactive_session` has no upper bound and
  the deadline projection refuses an overflow instead of wrapping. The server
  keeps this code in `src/delivery_clock_interactive.rs` beside its byte-frozen
  `transport.rs`; the behaviour is the same.
- `tests/preparation_refresh.rs`: the policy test follows the server's.

The contract ids are unchanged and the digests of both long contracts change,
because the long schema and the manifest label changed. No earlier digest is accepted:

| Contract id | Version | Digest |
| --- | --- | --- |
| `aq.admission.preparation-registry-refresh-v1-contract.interactive-long-v1` | 1 | `4c4ab2ae711614db55b4b8077ce9ff5ad0200aa62d9d7bd298231da632d851bf` |
| `aq.admission.preparation-v2-contract.interactive-long-v1` | 1 | `809aeb50727556e43cf4b4a50612e875682b2d4aa994599c0b99707fcc08663b` |

Recompute with
`cargo test -p aq-worker --locked --all-features --test native_phase_terminal e0_qual -- --nocapture`.
A node's `negotiation.contract` in `native.json` must carry the first row.

## 0.1.13, Antigravity docker-local launch

The worker's long-phase admission table admits the pinned Antigravity 1.5.25
result adapter with terminal input disabled and container confinement declared.
The wire schema and transport contracts keep their existing digests.

## 0.1.13, OpenCode docker-local result adapter

The worker's long-phase admission table admits OpenCode 1.18.35 under
`aq.opencode-result-local-adapter` without terminal input and with container
confinement. The row pins the public recipe from `aq-worker ms1-definitions`.
Server result startup needs the same row for the OpenCode subscription route.
The wire schema and transport contracts keep their existing digests.

## Catalog 0.1.2 dependency

Advance the active legacy vendor's exact aq-harness-catalog dependency from
0.1.1 to 0.1.2 so it resolves with the workspace catalog release. No admission
source, CLI pin, wire schema or contract digest changes. The catalog adds
route-specific Antigravity model lists and per-model quota pools.

## 0.1.13, optional local provider inventory

Mirror the InventoryV2 additions and scoped inventory schema from aq-server
2b7b3ee9d2d15a59488d682c2b36a9eede2cd3e6. Both optional fields are
omitted when empty, preserving the request digest on existing nodes.

Mirror aq-server's endpoint-only OpenCode grant validation. An Ollama launch
has an empty credential list and a single local-endpoint lease bound to the
provider record, the length and digest of the public empty JSON store. It
cannot carry login material. Other providers retain credential matching.

## 0.1.13, agent turns on the stopped and result reports

`stopped::Request` and `transport::ResultReport` gain an optional
`agent_turns` (u32): the completed model responses the worker counted in the
launch's harness transcript. Absent means unknown; an absent field is not
serialized, so every earlier request, report and digest is unchanged. The field
is `#[schemars(skip)]`: the published schemas, and with them the negotiated
phase-terminal contract digest, stay as they are. aq-server's
`crates/aq-admission` must carry the same two fields with the same attributes.

## 0.1.13 provider limit and started head (self-repair R11, R12)

Mirror of aq-server `crates/aq-admission` after sr2/s7: `ResultReport` gains two
optional members outside its schema, like `agent_turns`: `provider_limit`
(`ProviderLimit { reset_at_ms }`, the typed provider-limit stop) and
`started_head` (the head the agent started from after the worker's own merge
of main). `result_record::validate_report` requires `started_head` to be a
commit id. A report without them is byte-identical to before.

## Claude Code 2.1.357 and catalog 0.1.4

Advance the active legacy vendor's exact catalog dependency to 0.1.4 and
refresh Claude's image recipe digest to match the worker's compiled Definition.
The catalog supplies the CLI version. Server admission and Definitions must
use the same release. Wire schemas and transport contract digests are unchanged.

## Codex 0.180.0 and catalog 0.1.5

Advance the active legacy vendor's exact catalog dependency to 0.1.5 and
refresh Codex's image recipe digest to match the worker's compiled Definition.
Catalog 0.1.5 keeps catalog 0.1.4's Claude Code 2.1.357 pins. Server admission
and Definitions must use the same release. Wire schemas and transport contract
digests are unchanged.

## OpenCode 1.19.6 and catalog 0.1.6

Advance the active legacy vendor's exact catalog dependency to 0.1.6 and
its OpenCode docker-local image recipe digest to the compiled 1.19.6 recipe.
Catalog 0.1.6 keeps catalog 0.1.5's Codex 0.180.0 and Claude Code 2.1.357 pins.
Keep the version-free profile, adapter and recipe IDs. The standalone sandbox
admission publication is 0.3.11; prior published archives remain unchanged.
