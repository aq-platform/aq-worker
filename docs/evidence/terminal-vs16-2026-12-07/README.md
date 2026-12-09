# One VS16 width model for tmux panes and the viewer, 2026-12-07

Task `02006333-e08e-4faf-a345-0dd6d5e39d64` (follow-up of ba8ac577, whose measurements
are in [terminal-vs16-2026-12-06](../terminal-vs16-2026-12-06/README.md)). Policy:
[docs/operations/terminal-stream.md](../../operations/terminal-stream.md#emoji-with-vs16-ufe0f).

## Question

Which tmux build and viewer width model make a redraw (the relay's attach, repaint and
resize all re-attach a client) put every character in the same column as the live output
did, and in the column the agent meant?

## Inputs

All builds under `/tmp`, with `./configure && make` from the release archive, on Debian
bookworm (the sandbox image's base):

- `/usr/bin/tmux`: Debian bookworm `tmux` 3.3a, the tmux of the sandbox image before
  this change.
- `tmux-3.4`: upstream `tmux-3.4.tar.gz`, SHA-256
  `551ab8dea0bf505c0ad6b7bb35ef567cdde0ccb84357df142c254f35a23e19aa` (the pin in both
  pins.json files; checked).
- `tmux-3.4-vs16-patch`: the same archive with
  [`packaging/tmux/tmux-3.4-vs16-padding.patch`](../../../packaging/tmux/tmux-3.4-vs16-padding.patch)
  (SHA-256 `2d87c9026274d8d024114eea34524c9edab7d7e1f640c852d98a38e6cd4dabf4`) applied
  with `patch -p1 --forward --fuzz=0`. `git apply` gives the same file.
- `tmux-3.4-vs16-patch-static`: the same patched source, configured as
  `packaging/sandbox/Dockerfile.os` does (`LIBEVENT_CORE_LIBS=…/libevent_core.a`). `ldd`
  shows only glibc and `libtinfo.so.6`.
- `tmux-3.5a`: upstream `tmux-3.5a.tar.gz`, SHA-256
  `16216bd0877170dfcc64157085ba9013610b12b082548c7c9542cc0103198951`.

The patch is the only change tmux 3.5a made to `screen_write_combine`
(`diff` of the function in both releases): the padding cell of a VS16-widened character
goes at `cx - 1`, not `cx`.

## Probes

- [`width_model_probe.py`](width_model_probe.py): `python3 -I width_model_probe.py <tmux> <socket>`.
  A 30x8 pane (status off, as the relay sets it) waits until a viewer is attached, then
  prints six rows: `⚠️X|`, `⚠️⚠️Y|`, `a⚠️ b|`, `✅Z|`, `⚠️` followed by 28 digits (exactly
  a full row at two columns), and `⚠W|`. The probe keeps the bytes the attached viewer
  receives (live output), then attaches a fresh `ignore-size,read-only` viewer and keeps its
  bytes (a full redraw). It replays both through a small terminal model, once drawing an
  emoji with VS16 as one column (xterm.js's default width table) and once as two (a VS16-aware
  width provider), and compares the columns of every ASCII character against each other
  and against what an agent that counts VS16 sequences as two columns (as agent TUIs do)
  expects.
- [`smoke_check.py`](smoke_check.py): runs `check_vs16_width` from
  `packaging/native-runtime/smoke.py`, the check the native runtime image's smoke now
  runs on its installed tmux.

Full output: [probes.log](probes.log).

## Results

| tmux | Viewer draws `⚠️` as | Live == redraw | Matches the agent's columns |
| --- | --- | --- | --- |
| 3.3a | 1 column | yes | no: every VS16 emoji is one column short |
| 3.3a | 2 columns | no: full row loses its last character | no |
| 3.4 | 1 column (the workaround) | no: a full row loses its last character in the redraw | short rows yes, full row no |
| 3.4 | 2 columns | no: each VS16 emoji shifts the rest of the row right | no |
| 3.4 + patch (shared or static libevent) | 1 column | no | no |
| **3.4 + patch (shared or static libevent)** | **2 columns** | **yes** | **yes** |
| 3.5a | 2 columns | yes | yes |

For tmux 3.4 the grid itself is right: `capture-pane` of the full row shows all 28 digits
after `⚠️ `. Only the redraw leaves out the last one, so the 3.4 workaround was not a
complete model.

`smoke_check.py`: refused `/usr/bin/tmux` 3.3a (cursor_x 2) and unpatched 3.4 (cursor_x 3
but `capture-pane` row `⚠️ X`); accepted patched 3.4 (both builds) and 3.5a.

## Decision

One width model end to end: **a VS16 sequence is two columns** in the tmux grid, in the
agents, and in the dashboard viewer.

- tmux: 3.4 with the committed padding patch, not 3.5a. `tmux -V` stays `tmux 3.4`, which
  the session host checks (`observed/mod.rs`, `launch/material.rs`) and which the local
  tmux qualification suite is written against. A move to 3.5a would change all of these
  and is not needed for this fix.
- Agent panes: the native runtime build applies the patch (`packaging/native-runtime`).
- Hand-started and supervisor panes: the sandbox OS image builds the same patched 3.4
  instead of installing Debian's 3.3a, and universal-image templates copy that binary.
- Viewer: must draw VS16 sequences as two columns (a VS16- or grapheme-aware width
  provider). That is a dashboard change, outside this repository.

## Not checked here

- No Docker in this sandbox: the native runtime image, the sandbox OS image and a
  universal-image template were not built, and their smokes did not run. The tmux builds
  above use the same source, patch and configure flags, but bookworm `-dev` headers
  extracted under `/tmp` rather than the pinned Debian snapshot.
- The dashboard viewer and its width provider are not in this repository.
- The production agent-pane tmux is the operator's pinned host tmux in the worker bundle
  (`packaging/service/prepare-worker-install.py`), not a binary built here. Until that pin
  points to a patched build, agent panes keep unpatched 3.4.
- Rows where a VS16 emoji starts in the last column were not probed.
