# Updating a harness CLI

The sole accepted CLI version for each harness is its entry in
`crates/aq-harness-catalog/harness-catalog.json`. Generated constants serve Rust
consumers; `packaging/sandbox/catalog_pins.py` materializes packaging references
from that same revision's catalog. The service installer reads accepted versions
from the shipping worker's `ms1-definitions` recipe bodies. Profile and recipe IDs
are version-free.
This release makes a clean cut: deploy the matching aq-server Definitions and
worker together; there are no aliases for the former version-bearing IDs.
Historical stored records and release archives remain historical evidence.

1. Run `python3 -B scripts/harness-release-check.py`. It prints pinned versus
   latest stable versions and downloads changed releases into temporary storage
   to print URL, archive SHA-256, executable SHA-256 and installed byte length.
   Codex uses GitHub releases, Claude Code and OpenCode use their platform npm
   packages' stable dist-tags. Antigravity has no qualified public stable feed;
   the check explicitly reports it unavailable. Obtain and verify its release
   manually until a public feed is qualified. The default never edits catalog
   files; `--write` explicitly applies computed updates. Offline tests use the
   reduced release-listing snapshot in `scripts/tests/fixtures/harness-releases.json`.
2. Paste the pins into that harness's catalog entry (preserve its archive member,
   platform and version-free IDs). Independently check `--version` and `--help`
   for mapper flags. For Codex verify `--no-daemon`, `--sandbox`, `-m`, `--cd`,
   `--config`. Verify companion helper binaries from the matching platform npm
   package and update their hashes/sizes in `packaging/native-runtime/pins.json`;
   their versions are catalog references. Packaging materializes sandbox pins;
   do not reintroduce independent version or download pins. Add model minimums
   only with evidence. `gpt-6.3-astra`'s Codex floor is the version qualified in
   [the preceding update](../implementation/evidence/codex-cli-0.177.3/session.md):
   this is a CLI floor, not a promise that an account can access the model.
   Model IDs are exact, not wildcard families.
3. Run these focused tests, with outputs outside the checkout:

   ```sh
   export CARGO_TARGET_DIR=/tmp/aq-target
   cargo test -p aq-harness-catalog --locked --lib
   cargo test -p aq-worker --locked --no-default-features --test runtime_bundle --test native_cli
   cargo test -p aq-worker --locked --no-default-features --features provider_records --test runtime_bundle --test native_cli
   cargo test -p aq-node-service --locked --features provider_records --lib harness_bundles
   cargo test -p aq-protocol --locked --lib
   python3 -B -m unittest discover -s scripts/tests -p test_harness_tools.py -v
   python3 -B -m unittest discover -s scripts/tests -p test_package_sandbox.py -v
   cargo fmt --all -- --check
   python3 scripts/package-admission.py --check
   python3 scripts/build-budget.py --base-dir /aq/main
   ```

   Recompute compiled recipe digests if a recipe body changes: use
   `aq-worker ms1-definitions` in both feature modes and update catalog image
   and bundle recipe hashes and the admission docker-local table. Do not change
   IDs for a CLI bump. Qualify a real worker-launched session for new models,
   compare rollout rows against the observation parser, and retain sanitized
   evidence/fixtures. Parser source changes also require parser artifact hashes
   and normalized fixture checks. Keep prior releases byte-identical: bump the
   catalog package and sandbox admission versions and exact dependencies, update
   `scripts/package-admission.py`, then generate the new publications with
   `python3 scripts/package-admission.py` before its `--check`.
4. Run `python3 -B scripts/vendor-harness-catalog.py --output /tmp/aq-server-vendor/aq-harness-catalog-0.1.1`
   (use the catalog package version for future updates). This produces the complete
   standalone crate: manifest, build script, sources, README and embedded JSON,
   with bytes identical to the companion release archive. It refuses to overwrite
   a directory. Have aq-server replace its `vendor/aq-harness-catalog-0.1.0`
   dependency with this output and pin the matching catalog version/root patch.
   Re-vendor the matching sandbox admission publication and refresh compiled
   recipe/adapter Definitions from the same worker revision. Run server catalog
   and routing checks. Coordinate the ID cutover through subtask
   `e234817b-efc1-4334-b5fe-82ceffbb7607`. Scheduled release monitoring is specified
   by aq-playbooks subtask `3b9e961d-5a05-4846-b74d-8f832a018bdf`.
5. Roll out matching server and worker catalog versions. Build and publish the
   sandbox image/template by immutable digest, scan and allowlist it, stage the
   worker with updated Definitions and matching helper bundle. Regenerate
   `native.json` executor configurations and installed adapter Definitions with
   the version-free IDs; earlier executor/profile IDs are refused. Install on
   the selected node and restart its service. A worker-only restage retains the old
   template and does not upgrade embedded CLIs. Follow [template-rollout.md](template-rollout.md)
   and [install-service.md](install-service.md). Update queued and manual runtime
   helper paths. With `provider_records`, select the desired catalog bundle and
   wait for verified installation. Inspect inventory's installed version, digest,
   `runnable_models` and `unsupported_models` before routing; see
   [the inventory contract](../api/harness-inventory.md). Verify a fresh
   worker-launched session on the upgraded node. Retain the prior immutable image
   and bundle for rollback.

To restore a damaged node bundle, drain attempts using it, then run from the
matching worker source release as the worker service account:

```sh
python3 -B packaging/worker/restore-harness.py --state-root /path/to/worker-state antigravity
```

The command uses the release catalog and verified archive/member installer; it
refuses active holds and verifies the download before replacing the bundle.
Use `claude`, `codex`, or `opencode` for the other bundled CLIs. Restart the
worker after restoration. Startup logs report writable entries. Files and
directories have no write permission bits; mutable holds are under
`harnesses/.holds`, outside the bundle. The installed entry point applies the
CLI's update suppression even when invoked directly on the host. `.payload`
files are internal implementation files; invoke the named entry point.
The Codex sandbox runner uses the verified payload when staging its native
helpers and disables startup update checks in its launch configuration.
Owners and privileged administrators can change Unix permissions for repair.
