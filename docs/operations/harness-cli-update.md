# Updating a harness CLI

The accepted Codex version comes from the `codex` entry in
`crates/aq-harness-catalog/harness-catalog.json`. The catalog build script
exports `CODEX_CLI_VERSION`; the mapper and admission policies use that constant.
Do not rename profile or recipe IDs when changing a CLI version. Stored server
records still use the historical IDs, including `codex-0.166-*`.

1. Download the release archive into `/tmp`, verify its SHA-256, extract with
   `tar --no-same-owner`, then compute the executable SHA-256 and exact length
   (`sha256sum`, `stat -c %s`). Run `--version` and check `--help` for every
   mapper flag, including `--no-daemon`, `--sandbox`, `-m`, `--cd`, `--config`.
   Record the URL, member, both hashes, size, version output and command.
2. Edit the catalog's version and bundle fields and the matching
   `packaging/sandbox/pins.json` fields together. For a catalog that has already
   been published, bump its package version, exact admission dependencies and
   the catalog publication entry before generating a new archive; never rewrite
   an existing publication. Extract the matching Linux
   musl npm platform package (the npm alias resolves to
   `@openai/codex@<version>-linux-x64`). Hash and measure its `bin/codex`,
   `bin/codex-code-mode-host`, `codex-path/rg`, `codex-resources/bwrap`;
   update all four entries in `packaging/native-runtime/pins.json`. Confirm
   the npm executable matches the release executable. The sandbox runner
   refuses a CLI whose digest differs from its helper bundle's CLI pin.
3. Recompute the canonical docker-local recipe digests: the version appears
   in `aq_codex_mapper::docker_local::recipe_body()`. Get the exact bodies and
   digests with `aq-worker ms1-definitions`, once without and once with
   `provider_records`. Update catalog `recipe` / `bundle_recipe` digests and
   the Codex image recipe digest in vendored admission's docker-local table.
   Keep IDs and recipe versions unchanged. If the shared admission policy or
   its manifest changes, bump its crate version, every exact workspace pin, and
   `VERSION` in `scripts/package-admission.py` (this update uses 0.3.4). Keep
   all prior releases byte-identical. Generate the new admission archive and
   companion catalog archive/hash manifests with `python3 scripts/package-admission.py`.
   The published admission depends on the catalog by version only; the worker
   resolves it through its root `[patch.crates-io]`. CI
   compares those publication bytes against the source; changing only the source
   leaves the publication stale. The fixed native/interactive
   recipe artifacts contain stable IDs rather than independent CLI pins;
   update their descriptions if needed, preserving the IDs.
4. Run a real session through the worker's docker-local path, using the new
   image and `gpt-6.3-astra`. Record the worker command, CLI version, result
   and first rollout rows with content removed. If Astra is unavailable,
   repeat with an available OpenAI model and report the limitation. Compare
   the full JSONL with `aq-observation-engine` and commit a sanitized real
   fixture plus focused parser coverage. Remove content, paths, account and
   quota details; retain record types, model, usage counters and shape.
   Recheck auxiliary rows, message records, turn boundaries and cumulative
   usage deduplication. Keep historical fixtures as historical evidence.
   Regenerate parser capabilities and normalized goldens using
   `cargo run -p aq-observation-engine --locked --example export`; keep their
   synthetic fixture provenance unchanged.
5. Run these checks from the workspace, keeping build output outside it:

   ```sh
   export CARGO_TARGET_DIR=/tmp/aq-target
   cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli
   cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli
   cargo test -p aq-observation-engine --locked --test normalizers --test artifacts
   cargo test -p aq-codex-mapper -p aq-harness-catalog --locked --lib
   cargo test --workspace --locked --all-features
   python3 scripts/package-admission.py --check
   cargo fmt --all -- --check
   cargo clippy --workspace --all-targets --all-features --locked -- -D warnings
   python3 scripts/build-budget.py --base-dir /aq/main
   ```

   `runtime_bundle` rejects independent production Codex version literals and
   drift between sandbox/native pins and the catalog. `native_cli` compares
   compiled recipe hashes, adapter/profile IDs and catalog entries in both
   feature modes. Record exact outcomes and any unavailable live checks.
   Historical E0 qualification scripts read their immutable E0 receipt pins;
   they do not qualify the replacement CLI or image.
6. In **aq-server**, re-vendor the complete `crates/aq-harness-catalog`
   archive from `protocol/releases/aq-harness-catalog-0.1.0.tar.gz` into its
   `vendor/aq-harness-catalog` dependency (the catalog
   README calls the versioned directory `vendor/aq-harness-catalog-0.1.0`).
   Include `build.rs`, `Cargo.toml`, sources and JSON. Refresh the server's
   compiled recipe/adapter Definitions and admission metadata from the same
   worker revision; advance Definition revisions where bodies changed.
   Re-vendor `protocol/releases/aq-admission-0.3.4.tar.gz` as well. Preserve
   both extracted packages byte-for-byte. In the server root manifest, resolve
   `aq-harness-catalog = "=0.1.0"` via `[patch.crates-io]` to its vendor
   directory; use the same root-level patch for existing lifecycle/session
   protocol dependencies. Never edit paths inside the extracted admission
   manifest. Verify a standalone consumer with only sibling vendor packages
   using `cargo check --manifest-path /tmp/aq-admission-standalone/Cargo.toml`
   (see the qualification checks for the exact temporary consumer setup).
   Run the server's catalog/compiled-recipe checks before deployment.
7. An **operator** must build/publish the replacement sandbox runtime and
   template by immutable digest, scan and allowlist the template with the new
   Codex version, and stage a worker installation carrying the rebuilt worker,
   updated Definitions, template digest and matching helper bundle. Follow
   [template-rollout.md](template-rollout.md) and
   [install-service.md](install-service.md); a worker-only restage retains
   the previous template and therefore does not upgrade its embedded CLI.
   Install/update the selected node and restart its worker service. Update
   both queued executor and `manual.codex.runtime_bundle` helper paths where
   configured. With `provider_records`, deploy the same catalog on server
   and node, select the new desired Codex bundle and wait for its verified
   installation before scheduling. Check the advertised version and a fresh
   worker-launched session on each upgraded node. Retain the prior image and
   bundle for rollback; do not rewrite stored profile/recipe IDs.

The evidence for this update is in
[the qualification record](../implementation/evidence/codex-cli-0.177.3/session.md).
It distinguishes direct sandbox/worker-argv probes from the full worker Docker
launch that could not be run in the development sandbox.
