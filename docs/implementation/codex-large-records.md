# Codex tool observations above 64 KiB

Codex 0.177.3 can emit a single large JSONL row for a completed command or a tool result. Treating each 64 KiB chunk as malformed discarded the current model and caused subsequent native token counts to lose their verified call chain. The server could accept those gap reports while later calls went uncounted.

## Reader contract

Ordinary file reads remain capped at 256 KiB and records at 64 KiB. At a Codex record boundary the file reader may assemble one complete line of up to 4 MiB including its newline. Each additional read checks the original file, cursor and preceding anchor. Partial lines keep their original cursor. An unfinished large line prevents a successful final drain. A line exceeding the bound enters the existing oversized discard chain until its newline.

The engine accepts a large record only for a completed command with aggregate output or a supported function or custom tool result. It checks the JSON structure budget, duplicate keys, shape, session identity and normal parser preconditions. A completed command remains auxiliary. A tool result contributes its content reference and the actual record digest and byte range. No raw command output or image is added to the observation. Other large records remain explicit gaps. Ambiguous cumulative counters, changed models and unverified call chains retain their existing refusal behavior.

## Verification

A Codex 0.177.3 client with a local mock response service in an isolated network namespace emitted a 66,198-byte completed command row and a 4,003,186-byte structured image result in separate tests. Each recording replayed with two per-call usage observations, zero gaps and both expected source and parser mismatch refusals. The checked-in native 0.177.3 fixture also replayed with one usage observation and zero gaps. These tests establish parser behavior with known inputs. Live accounting requires verification after a coordinated release.

The store tests cover 68,271-byte and 4,039,503-byte rows, fragmented writes, restart at an incomplete row, the size boundary and recovery after discard. Engine tests cover malformed data, ambiguous fields, unsupported shapes and excessive structure.

## Release requirements

The common normalization code is a digest input for every harness. This release therefore changes all five references in [capabilities.json](../../crates/aq-observation-engine/artifacts/capabilities.json). Compare every enabled harness with its effective server catalog before deploying. Register the exact released source and qualify the updated Codex and Claude references. The existing runtime authorization command supports only those two harnesses. Check Gemini, OpenCode and Antigravity separately and coordinate any required catalog updates with their owners. Preserve prior entries for retained work. Drain before upgrading and verify a fresh enrolled usage source after deployment. This change cannot recover previously rejected observations.

Format-5 stores created by worker 16ac98e9 use catalog prefix f98cfac5. The worker also recognizes the exact earlier spool-loss and file-change monitor references when auditing and acknowledging retained gaps. The disk marker and database catalog must agree. Leave existing store files intact.
