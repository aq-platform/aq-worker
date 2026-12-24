# Terminal layout state-root lock audit

Audited main: `4a312c5b19633df1bbda4943e127ca324868517b` (the runner's
fetched main and supplied base). References below describe that revision unless
identified as the changed implementation. This is not the eventual merge revision;
AQ must record that revision and the required Worker PR checks at delivery.

## Acquisition sites and concurrency

`rg -n 'lock_state|flock' crates/aq-node-service/src/layout/terminal.rs` finds
two production state-root acquisitions, both through its private `lock_state`
helper (main lines 189–200). The other raw flock is `lock_git` (main lines
202–222), which locks `git/owner.lock`, not the state-root directory inode.
It remains exclusive and unchanged.

1. `Layout::detach_terminal`, `layout/terminal.rs:92`, locks the slot's
   `current` directory. Its only production caller is
   `supervisor.rs:909`, in `Shared::settle_journal`. The supervisor awaits
   backend recovery (`supervisor.rs:828`), including stopping aq-git
   (`supervisor.rs:962–975`), before spawning and awaiting detach
   (`supervisor.rs:906–913`). It does not overlap its own recovery or next
   attempt for that slot: `spawn_slot` deduplicates slot loops
   (`supervisor.rs:546–556`), and `supervisor/slots.rs:119–176` awaits
   settlement before attempting work. **Independent owner acquisition can
   contend**, however: `service/recover_checkout.rs:80` acquires
   `lock_recovery_scope`, which locks this same directory through
   `native/runner/recovery.rs:113–115`. There is no cross-process supervisor
   gate around that operator command; exclusive rejection is intentional.
   **Read-only inspections can also contend**: per-node reporting runs
   independently (`service/supervision.rs:206–218`), enriches held identity
   (`service/machine_reporting.rs:61–66,92–107`), and acquires a shared lock
   on `current` (`service/recover_checkout/diagnose/identity.rs:43`). The
   explicit diagnostic command also inspects it (`diagnose.rs:188`). A held
   marker can remain present during settlement, until `supervisor.rs:821`.
   The old raw nonblocking exclusive lock could therefore refuse terminal
   settlement merely because a report was inspecting it.
2. `Layout::resume_terminal_detach`, `layout/terminal.rs:122`, locks
   `.terminal-moving`. Its only production caller is `Shared::settle`,
   `supervisor.rs:802`, before inspecting `current` or invoking recovery.
   This is the same state-root inode renamed by `StagedCheckout::prepare`
   (`layout/terminal.rs:170–185`), and it stays exclusively owned through
   `finish_staged`. Ordinary slot recovery and report inspection address
   `current`, not this staging path; `require_absent(current)` at line 124
   fences resumed movement. Thus the normal supervisor does **not** run
   recovery against this staging path concurrently. A process that already
   opened the pre-rename inode, or explicitly attempts to own that state
   root, can still contend on the inode. It must be refused as a competing
   owner. Sharing the owner implementation also ensures consistent release
   semantics at this acquisition site.

The remaining direct helper calls on main are in
`terminal_detach_resumes_a_staged_managed_checkout` (`terminal.rs:332`);
other detach/resume callers are tests (`terminal.rs:323,336,345,350–351`
and `layout.rs:695,708`). No production machine-report or terminal-upload
path calls the terminal layout helper as a read-only operation.
`retained_checkout` (`terminal.rs:152`) only reads the retained checkout
marker; it does not take this lock. Conversation upload runs independently
(`service/supervision.rs:219–223`) but reads the separate conversation
outbox (`service.rs:574–615`), not the slot state-root lock.

## Change and invariants

The changed `lock_state` delegates to `session::own_state_root`. Terminal
layout changes custody names, wipes materials, and rewrites Git alternates,
so converting its hold into a shared inspection would be incorrect. It now
uses the existing exclusive owner path, which waits only for shared inspections
and immediately rejects an exclusive competitor (`session.rs:342–374`).
This does not make independent competing recovery owners run concurrently or
wait for terminal mutation: they still receive `WouldBlock` until it ends.

`own_state_root` (`session.rs:388–390`) retains the validated owner guard.
`open_state_root` (`session.rs:329–335`) preserves `O_DIRECTORY` and
`O_NOFOLLOW` and explicitly sets `O_CLOEXEC`. `check_state_root`
(`session.rs:460–474`) still checks directory type, descriptor/path device
and inode identity, effective UID, and exactly mode 0700. The staged path
is revalidated before finishing (`terminal.rs:139`). Git owner locking,
destination checks, fsync, rename ordering, and recovery fencing stay intact.

The owner guard explicitly unlocks in the acquiring process on drop
(`owner_lock.rs:33–39`). This matters when another thread forks while the
brief terminal operation holds its file: close-on-exec does not close a
fork child's inherited descriptor before exec. A raw `File` can leave that
flock held after the terminal operation returns. `OwnerLock` releases it
without waiting for the unrelated descriptor to close.

## Deterministic regression

`layout::terminal::tests::recovery_obtains_the_slot_after_the_terminal_layout_owner_releases_it`
exercises the actual terminal helper on both `current` and the renamed staging
inode. It checks rejection of recovery and inspection while the terminal
owner holds the root, keeps a cloned file description open, drops the terminal
guard, then requires recovery to acquire it immediately. Closing the stale
descriptor must not release the successor's lock. It uses no sleeps, threads,
network, or scheduler assumptions. The cloned descriptor models an inherited
open file description; the existing `owner_lock` fork test checks the PID guard.

The existing `session::recovery_obtains_the_slot_after_a_brief_inspection_releases_it`
injects retry steps deterministically, verifies waiting only for shared holders,
rejects competing owners without a wait, bounds inspection retries, and checks
permissions and symlink rejection. Terminal acquisition now uses that same path.

With `CARGO_TARGET_DIR=/tmp/aq-target` and `CARGO_HOME=/tmp/aq-cargo`:

- `cargo test -p aq-node-service --locked --all-features --lib recovery_obtains_the_slot_after_the_terminal_layout_owner_releases_it`:
  passed (1 test). Temporarily restoring only main's original `lock_state`
  helper makes this same command fail (exit 101) when recovery tries to acquire
  the slot after the terminal hold ends: `Resource temporarily unavailable
  (os error 11)`. The fixed helper was restored before running the full suite.
- `cargo test -p aq-node-service --locked --all-features`: passed (177 tests,
  1 existing ignored test; doc-tests passed).
- `cargo test -p aq-worker --locked --all-features --doc`: passed (2 tests).
- `cargo fmt --all --check`: passed.
- `cargo clippy --workspace --all-targets --all-features --locked -- -D warnings`:
  passed (exit 0).
- `python3 scripts/build-budget.py --base-dir /aq/main`: passed, full comparison
  with checkout `/aq/main` at the audited revision; 105 integration binaries,
  limit and ceiling 105.

The initial `cargo test -p aq-worker --locked --all-features` attempt failed
to compile `tests/execution.rs:194,212,234`: `CARGO_BIN_EXE_aq-fixture-agent`
was absent. This sandbox's `/opt/rust/bin/rustc` is a shell wrapper; a probe
confirmed `/bin/sh` drops hyphenated environment names. Cargo metadata lists
the binary correctly. Further worker validation puts the actual SDK binaries
first with `PATH=/opt/aq-rust/sdk/opt/rust/bin:$PATH`, preserving Cargo's
environment without a repository change.

That run passed the worker library (438 passed, 33 ignored) and reached the
worker binary (113 passed, 2 ignored), where the host terminal test failed with
`host home absent`: this sandbox omits `HOME`. Running
`cargo test -p aq-worker --locked --all-features --bin aq-worker real_host_shell_survives_detach_resizes_and_ends_only_its_own_socket`
with the subprocess's missing `HOME` initialized from
`pwd.getpwuid(os.getuid()).pw_dir` passed. This restores the current account's
actual home; Cargo caches and build outputs remain under `/tmp`.

The full worker rerun with that environment still exited 101: library 438 passed,
33 ignored; worker binary 114 passed, 2 ignored; the preceding integration suites
passed. `docker_local_backend` then had 115 passed, 9 ignored, and one failure:
`refuses_socket_not_owned_by_current_user`, at `tests/docker_local/admission.rs:35`,
requires an existing root-owned socket in `/run/dbus/system_bus_socket`,
`/run/systemd/private`, `/run/systemd/notify`, or `/run/udev/control`. None exists
here, and this sandbox runs as UID 0. The test source is identical to the supplied
main (`cmp /aq/main/crates/aq-worker/tests/docker_local/admission.rs
crates/aq-worker/tests/docker_local/admission.rs`, exit 0). No test or system socket
was changed to bypass it. **The full worker-suite acceptance check is not met
in this sandbox**; it needs the normal CI environment. The remaining 28 integration
suites were selected explicitly with `--no-fail-fast` so that this failure would
not hide their results.

That remaining-suite command exited 101: 27 suites passed; `sandbox_security`
had 12 passed and one failure, `agent_user_cannot_read_permit_or_proxy_key`
(`tests/sandbox_security.rs:201`), because `scripts/test-b6b-root.sh` requires
`docker`, which is not installed in this sandbox. This second host prerequisite
also needs CI. No Docker fixture or unrelated source was changed.

The exact remaining-suite command, with the same SDK and account-home environment:

```sh
cargo test -p aq-worker --locked --all-features --no-fail-fast \
  --test driver --test execution --test foundation_fixtures \
  --test foundation_lifecycle --test gemini_live --test guardian \
  --test hibernation --test journal_migration --test native_cli \
  --test native_control --test native_http --test native_materials \
  --test native_phase_history --test native_phase_terminal \
  --test native_preparation_v2 --test native_probe_live --test native_source \
  --test native_startup --test opencode_live --test permit_fixture_conformance \
  --test runtime_bundle --test sandbox_mail --test sandbox_observed_startup \
  --test sandbox_runner --test sandbox_security --test source \
  --test templates --test transfer_client
```

AQ's main fetch returned the same audited revision; the supplied task head
already contains it (`git -c safe.directory=/aq/git-source
--git-dir=/aq/git-source merge-base --is-ancestor main head`, exit 0).
There was no incoming merge or prepared conflict list to resolve.

The requested `aq playbook run start --param playbook_id=checks --param
'input={"task":"032f60a9-378b-4c4e-a990-ace16e9ae083"}'` failed with HTTP 400
without a run ID. Looking up its operation
`7195dddd-073d-44c2-b310-cb0db428ff63` returned HTTP 404. Hosted Worker
CI and the eventual merged main revision remain delivery evidence for AQ.
