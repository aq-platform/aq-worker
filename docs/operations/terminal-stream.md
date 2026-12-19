# Terminal stream: resize policy and Unicode widths

`aq-worker terminal-relay` (`crates/aq-worker/src/bin/aq-worker/manual_stream.rs`)
streams two kinds of tmux pane to the dashboard over the server's terminal-stream
WebSocket:

- **Agent panes**: a queued attempt's pane in its session host's tmux (tmux 3.4).
- **Hand-started panes**, including supervisor sessions: the `aq` session in a manual
  sandbox's own tmux, reached through Podman exec (the sandbox image's tmux 3.4).

Both kinds follow the same resize policy. Host shells (`host_terminal`) are not agent
or supervisor panes and are not covered here.

## Hosted worker updates

The hosted receiver maintains `aq-terminal-relay-<profile>.service` for queued
attempts even on a machine without manual agent logins. The relay parses the
same native template as the worker. After a successful update, the next
login sync reads the bundle digest from `hosted-install.json` and points the
relay at that installed bundle. Older timers can keep passing their original
package path. A stale relay restarts independently of the agent worker.

After the next sync, the sandbox startup diagnostic reports
`details.worker.terminal_relay`. A value of `current` means the service runs
the executable from the installed bundle. `stale` indicates another executable,
`inactive` means systemd reports no main process, and `unknown` means the
receiver could not verify the executable. To verify the full connection, also
check for a live repaint on a running attempt. The host shell has its own relay.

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

Task `02006333-e08e-4faf-a345-0dd6d5e39d64`. Measurements:
[terminal-vs16-2026-12-06](../evidence/terminal-vs16-2026-12-06/README.md) (the finding)
and [terminal-vs16-2026-12-07](../evidence/terminal-vs16-2026-12-07/README.md) (the fix).

**Width model: a base character followed by VS16, such as `⚠️` (U+26A0 U+FE0F), is two
columns everywhere.** Agent TUIs count it as two columns, so the tmux grid and the
dashboard viewer must count it the same way.

- **tmux:** 3.4 built from the pinned upstream archive with
  [`packaging/tmux/tmux-3.4-vs16-padding.patch`](../../packaging/tmux/tmux-3.4-vs16-padding.patch),
  the one-line `screen_write_combine` fix that tmux 3.5a shipped. Unpatched 3.4 counts the
  sequence as two columns but leaves the second column an ordinary blank, so a redraw
  sends `⚠️ ESC[1X ESC[C X`, and a full row loses its last character. `tmux -V` still says
  `tmux 3.4`, which the session host requires.
  - Agent panes: the native runtime build (`packaging/native-runtime`) applies the
    patch, and its smoke refuses an unpatched tmux. The worker bundle ships the operator's
    pinned host tmux (`host.tmux` in the native configuration, copied by
    `packaging/service/prepare-worker-install.py`). That pin must name a patched build.
    The sandbox OS image's `/usr/local/bin/tmux` links libevent statically and needs only
    glibc and `libtinfo.so.6`. The native runtime image's `/opt/aq-runtime/tmux` also
    needs the host's `libevent_core-2.1.so.7`. A distribution tmux 3.4 is not patched.
  - Hand-started and supervisor panes: the sandbox OS image builds the same patched 3.4
    (`/usr/local/bin/tmux`) instead of Debian's 3.3a, which counted the sequence as one
    column. Universal-image templates copy that binary instead of installing their
    distribution's tmux. Templates built on an older sandbox OS image keep 3.3a until they
    are rebuilt.
- **Viewer:** the dashboard must draw a VS16 sequence as two columns, with a VS16- or
  grapheme-aware width provider. This replaces the earlier workaround (draw it as one
  column), which matched unpatched 3.4 only for rows that were not full.

With this model, live output and a redraw put each character in the column the agent
meant. This was measured for the attach redraw, on rows with one sequence, with several,
and on a full row. Repaint and resize use the same re-attach. Copy-mode redraws were not
measured.

**Release together.** A patched tmux with a one-column viewer is wrong after every redraw
(text after each `⚠️` moves one column left), and a two-column viewer with unpatched tmux is
also wrong (text after each `⚠️` moves one column right). Ship the patched tmux for both pane
kinds (worker bundle host tmux pin, sandbox OS image, rebuilt templates) in the same
release as the dashboard's VS16-aware viewer, never one without the other.

Changing the tmux build, including the patch, is a pin change. Both `pins.json` files
pin the patch by path and SHA-256 under `patches`. It needs the reviewed pins.json
process and fresh qualifications of the resulting images and installation, as the
[native runtime README](../../packaging/native-runtime/README.md) and the
[sandbox README](../../packaging/sandbox/README.md) describe.
