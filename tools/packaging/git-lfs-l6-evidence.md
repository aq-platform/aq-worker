# L6 local verification

Retained patch SHA-256 `55e8755a6db01530ed89293f5be67e7433e7dff87dda029b680e3b483ea40a11`
was verified after base64 decoding. `git apply --reverse --check /tmp/retained.patch`
exited 0: its changes were already present, so it was not applied again.
Reviewed source differences against the supplied main snapshot,
`be62f417e562639aee84b75afe19b2f3e43842bd`, including the retained helpers.

Runtime: Git 2.56.0 and official Git LFS 3.8.1 (a662a6db). The public LFS archive
was downloaded under `/tmp` and its SHA-256 matched the repository pin:
`e72cf723a4a660438862282e8aecf3885fc8123e88bfcad534cf6b941a354b75`.
The disposable prefix also provides Git's HTTP helpers. No host installation,
production credentials, workspace commits, publication pushes, Docker socket or
sibling checkout was used. Fixture repositories commit and push only to local peers.

Commands use `CARGO_TARGET_DIR=/tmp/aq-target CARGO_HOME=/tmp/aq-cargo`.

| Command | Outcome |
| --- | --- |
| `AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime cargo test -p aq-node-git --locked --lib lfs -- --nocapture` | 17 passed, 0 failed, 0 ignored |
| `AQ_TEST_GIT_RUNTIME=/tmp/aq-lfs-runtime cargo test -p aq-node-git --locked --lib workspaces::tests::hydration -- --nocapture` | 3 passed, 0 failed, 0 ignored; real client enabled |
| `cargo test -p aq-worker --locked --lib lfs_capacity -- --nocapture` | 1 passed, 0 failed, 0 ignored |
| `cargo test -p aq-worker --locked --lib actual_native_pipeline` | 1 passed, 0 failed |
| `cargo test -p aq-worker --locked --lib extended_workspace_journal_restart` | 1 passed, 0 failed |
| `cargo fmt --all -- --check` | Passed |
| `cargo clippy -p aq-node-git -p aq-worker -p aq-sandbox-archive --all-targets --locked -- -D warnings` | Passed, including final incremental recheck; warnings denied |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Passed; full comparison, 105 test binaries, limit 105 |

The real-client fixture's independent `sha256sum` matches the 1,048,576-byte
payload, `bytes(range(256)) * 4096`:
`fbbab289f7f94b25736c58be46a994c441fd02552cc6022352e3d86d2fab7c83`.
It observed 1,048,576 bytes each for unique cache, working files, sandbox
expansion and allocated working disk; process VmRSS and VmHWM were both
18,288 KiB. The primary-plus-read-only-sibling fixture charges 2,097,152 bytes
for each category across the two independent repository stores.

The executable peer fixture exercises authenticated cold/warm reads, only-missing
transfers, corrupt warm manifests, revocation, disk reservation before transfer,
retained edits, checkpoint-bound raw uploads and a mismatched covering receipt.
The cache fixtures exercise concurrent requests, authorization isolation, short,
excess, wrong and interrupted data, allocation failure, restart and eviction pins.
The existing CI workspace test job supplies the pinned client and runs these tests.

Earlier checks exposed and corrected a borrowed callback lifetime, a missing HTTP
helper in the disposable runtime, and an attempt to mutate the signed reservation.
The latter now has a separate durable supplemental source charge. The broader
`cargo test -p aq-worker --locked --lib hydration_scenarios` run before that fix
had 74 passes, 1 failure (the new capacity test), and 31 existing ignored physical
host tests. A subsequent targeted assertion was corrected to compare with the full
accepted reservation rather than the smaller source-only bound. The corrected
capacity test and both ordinary/grant regression tests passed in the final tree.
One earlier
native filter matched zero tests and is not counted as validation.

Full container launches, the ignored pinned-host scenarios and a real central
multi-service peer were not run in this sandbox. The source extension's peer
contract and executable examples are documented in `git-lfs-source-exchange.md`;
feature advertisement remains unchanged pending coordinated peer rollout.
