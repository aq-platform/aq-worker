# Terminal stream: resize policy and Unicode widths

`aq-worker manual-terminal-relay` (`crates/aq-worker/src/bin/aq-worker/manual_stream.rs`)
streams two kinds of tmux pane to the dashboard over the server's terminal-stream
WebSocket:

- **Agent panes**: a queued attempt's pane in its session host's tmux (tmux 3.4).
- **Hand-started panes**, including supervisor sessions: the `aq` session in a manual
  sandbox's own tmux, reached through Podman exec (the sandbox image's Debian tmux 3.3a).

Both kinds follow the same resize policy. Host shells (`host_terminal`) are not agent
or supervisor panes and are not covered here.

## Resize policy

The pane is the only size authority. A viewer is never sized on its own.

1. Every viewer is a fresh `tmux attach-session -f ignore-size` client on a PTY of the
   pane's actual size, as `display-message '#{pane_width} #{pane_height}'` reports it.
   `ignore-size` means a viewer can never resize the pane by itself.
2. `attach`, `repaint` and `resize` from the current viewer (same `connection_id` and
   `generation`) are each answered by exactly one `ready` frame, then tmux's full
   redraw at that size. The relay first drops the previous viewer and its unsent
   output, so no bytes drawn at an older size follow the `ready`.
3. A size from a **writable** viewer is applied to the pane first with `resize-window`,
   which also sets the window's `window-size` to `manual`. The relay then reads the size
   back and fails if tmux did not apply it. The pane and the viewer change size together:
   - agent panes: a `resize` from the current controller (`read_only: false`).
     `attach` for an agent pane shows the pane at its current size and never resizes it.
   - hand-started panes: the size in `attach` (the one writable viewer brings its size,
     as before) and every `resize`.
4. A `resize` from a **view-only** agent-pane viewer leaves the pane unchanged. It is
   still answered with `ready` at the pane's size, so the viewer fits itself to the pane.
5. Messages from any other connection or generation get no answer and change nothing.
6. Hand-started viewers turn the session's status line off before they attach, as the
   session host does for agent panes. Otherwise the client's status row would hide one
   pane row and the viewer would show a different area than the pane.

Without `"protocol":1` on `attach`, the `ready` frame is unchanged:
`{"kind":"ready","connection_id":…,"columns":…,"rows":…}`, with the pane's confirmed size.
A viewer must size its terminal to the `ready` dimensions, not to its container. It
should reset its screen when a `ready` arrives, because a full redraw at that size follows.

## Protocol 1 (task 34ab4836)

The server contract is aq-server `protocol/terminal-stream/v1/README.md`, protocol
version 1 (`aq_manual_sessions::terminal_stream::VERSION`), aq-server main
`0b9076c18149b2fcd3feba6c498452355c5bc957` (task e0a93124). The relay uses it only when the
`attach` carries `"protocol":1`; otherwise it keeps the behaviour above. Both pane kinds
behave the same.

- `ready` adds `"version":1`. Its `columns`/`rows` are the exact size of the viewer's PTY,
  which is the pane's confirmed size (rule 1).
- Every second the relay compares the pane's size with the viewer's. When they differ (for
  example after a `resize-window` through the command channel), it attaches a fresh viewer
  at the new size and sends a new `ready`, followed by tmux's full redraw.
- At watch start (each `attach`), the `ready` is followed by one `snapshot`, before any
  binary output: `{"kind":"snapshot","version":1,"connection_id":…,"columns":…,"rows":…,
  "cursor":{"column":…,"row":…},"alternate_screen":…,"truncated":…,"content":…}`.
  `columns`/`rows` equal the `ready`; the cursor is zero-based (`#{cursor_x}`,
  `#{cursor_y}`, kept inside the size); `alternate_screen` is `#{alternate_on}`; `content`
  is base64 of `capture-pane -p -e`, redacted like live output. Over 65536 decoded bytes,
  leading rows are dropped and `truncated` is true. State and capture come from one tmux
  command list. `repaint` and `resize` get no snapshot.

Hand-started sessions can also be resized through the server's command channel
(`manual.rs`, `resize-window`). A protocol-1 viewer follows that within a second (see
above). Any other viewer shows the new size at its next `attach`, `repaint` or `resize`.

Tests: `manual_stream::tests::agent_pane_and_viewer_resize_together_only_for_the_writable_controller`,
`manual_stream::tests::supervisor_pane_and_viewer_resize_together` and, for protocol 1,
`manual_stream::tests::{agent,supervisor}_pane_v1_watch_start_snapshot_and_ready_follows_size`
run a real tmux.
After each step they check that the one attached client's size equals the pane's size
and the `ready` dimensions.

## Emoji with VS16 (U+FE0F)

Tracked as task `02006333-e08e-4faf-a345-0dd6d5e39d64`. The measurements and how to
reproduce them are in
[docs/evidence/terminal-vs16-2026-12-06](../evidence/terminal-vs16-2026-12-06/README.md).

How wide `⚠️` (U+26A0 U+FE0F) is depends on the tmux version:

| tmux | Cell width (agents count 2) | Redraw of `⚠️X` | Columns match only on a viewer that draws `⚠️` as |
| --- | --- | --- | --- |
| 3.3a (sandbox image, hand-started panes) | 1 | `⚠️X` | 1 column (but the agent's own layout is off by one) |
| 3.4 (agent panes) | 2, but the padding is placed one column too far right | `⚠️ ESC[1X ESC[C X` | 1 column |
| 3.5a | 2 | `⚠️X` | 2 columns |

Live output is unaffected in 3.4 and 3.5a: after the combined cell tmux moves the
cursor with an absolute position. Redraws are affected. The redraw on attach was
measured; repaint and resize use the same re-attach. Other full redraws, such as
copy-mode scrolling, use the same drawing code but were not measured.

**Workaround in force:** for tmux 3.4 agent panes, the dashboard viewer must draw a
VS16 sequence as one column. That means its default width table, not a grapheme- or
VS16-aware width provider. With a two-column viewer, every such emoji pushes the rest
of the row one column right after a redraw, and full-width rows wrap.

The worker cannot fix this alone. A fix needs one width model end to end: a tmux pin
with correct padding (3.5a or a patched 3.4) together with a VS16-aware viewer, and
then a decision on the sandbox image's tmux. Changing a tmux pin requires the reviewed
`pins.json` process and fresh qualifications. Task `02006333` covers that.
