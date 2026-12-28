# Streaming sandbox workspace transfers

Worker-owned workspace uploads, stopped-sandbox downloads and running workspace
checkpoints use private disk staging and 64 KiB payload chunks. A single file,
Home, a writable sibling or their combined contents can exceed the former
workspace ceiling. File contents and HTTP archives are never accumulated in RAM
on this path. Paths, modes and SHA-256 content identities remain in memory, so
metadata memory still scales with entry count. Temporary files use mode 0600
and close their descriptors between operations; large dependency trees do not
require one open descriptor per file.

`max_workspace_bytes` is a legacy configuration field, accepted for upgrades
but ignored by worker workspace transfers. Zero is also accepted. Upgrading
requires no larger setting. Streaming workers report `u64::MAX` in the existing
`aq-sandbox-copy-bound` inventory capacity field; absence keeps its established
meaning of no sandbox executor. This is wire compatibility for the streaming
implementation, not a larger configured buffering allowance. Independently authorized artifact, source pool,
build-cache, transcript, result and resource limits retain their existing contracts.
No files are excluded to meet a byte allowance. Generated files such as
`target/` outputs and Git-ignored regular files are retained by worker copy-back;
existing validation of unsafe install links is unchanged. Archive decoding and
checkout writes run off the async runtime so large returns do not block its
heartbeats.

Read-only projects and history are staged as input-only snapshots. Their bytes
are counted at staging, never charged to writable return transfers. Read-only
children returned below Home or a writable sibling are checked against the
trusted snapshot and removed from the parent result. Their original checkouts
are never updated by copy-back. Source pins, mount permissions and container
identity checks remain required. Build-cache content identities and file mtimes
also apply to disk-backed inputs.

Downloads must contain a complete archive with two zero terminator blocks.
Every returned tree is staged and checked before checkout writes: path and link
checks, existing ignored-link proofs, credential checks and source identity
checks remain in force. A refused entry late in an archive or a truncated
response cannot apply earlier entries. Login secrets split between chunks are
still refused. Baseline credential allowances use digests of complete credential
strings, including strings longer than a transfer chunk.

Allow temporary disk space for launch snapshots, the encoded archive and decoded
return staging, plus files being atomically replaced in a checkout. Disk usage
can be several times payload size. Storage or transport errors preserve the
sandbox and retained result for recovery and log the actionable underlying cause.
Malformed content holds recovery; temporary I/O/storage failures remain retryable.
An interrupted copy-back can leave completed edits/deletions, but its stopped
sandbox remains authoritative; retry compares hashes and skips unchanged files.
The existing worker-access permission bits are retained; comparison uses the
installed modes so a read-only-mode file or directory also skips writes on retry.
Recovery preserves submission custody and replays the same pending submission;
it does not start another agent. Normal error, refusal and cancellation paths
remove their temporary files. Abrupt process/host termination can leave temporary
files for the host's normal temporary-directory cleanup.

## Reproducing checks and memory measurements

Use disposable local fixtures; no provider credentials, live tasks or Docker
service are needed for these checks:

```sh
export CARGO_HOME=/tmp/aq-cargo CARGO_TARGET_DIR=/tmp/aq-target
cargo test -p aq-sandbox-archive --locked --offline --all-features --lib
cargo test -p aq-worker --locked --offline --all-features --test docker_local_backend
cargo test -p aq-worker --locked --offline --all-features --lib streamed_large_recovery
```

The archive suite includes a local Unix HTTP daemon that streams both sides of
the upload/download. Its explicit memory probe creates one large file and eight
files totaling the same size, verifies all content digests, copies back and
retries with zero additional writes. Ordinary 2 KiB payloads run in the default
suite. Run the ignored probe in separate processes, excluding compiler RSS:

```sh
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-<hash> 8388608
python3 scripts/measure-workspace-transfer.py /tmp/aq-target/debug/deps/aq_sandbox_archive-<hash> 134217728
```

Use the executable path printed by the archive test command. Both runs use the
same 64 KiB transfer settings and ten entries. The script prints fixture sizes,
peak RSS in KiB (Linux), the command and exit status. Recorded results are in
[the change evidence](../implementation/workspace-streaming-evidence.md).
