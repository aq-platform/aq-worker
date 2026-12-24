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

Validation commands and results are recorded in the task result. Hosted Worker
CI and the eventual merged main revision remain delivery evidence for AQ.
