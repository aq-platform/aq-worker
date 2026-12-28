# tmux widths of emoji with VS16 (U+FE0F), 2026-12-06

Task ba8ac577 (terminal stream: resize policy and VS16 widths). Follow-up: task
`02006333-e08e-4faf-a345-0dd6d5e39d64`, resolved by
[terminal-vs16-2026-12-07](../terminal-vs16-2026-12-07/README.md): the workaround below
(a one-column viewer for tmux 3.4) is replaced by a patched tmux 3.4 and a two-column
viewer. Policy: [docs/operations/terminal-stream.md](../../operations/terminal-stream.md).

## Inputs

- tmux 3.4: the upstream release pinned in `packaging/native-runtime/pins.json`
  (`tmux-3.4.tar.gz`, SHA-256
  `551ab8dea0bf505c0ad6b7bb35ef567cdde0ccb84357df142c254f35a23e19aa`, checked), built
  with the source's own `./configure && make` under `/tmp`.
- tmux 3.5a: the upstream release `tmux-3.5a.tar.gz` (SHA-256
  `16216bd0877170dfcc64157085ba9013610b12b082548c7c9542cc0103198951`), built the same way.
- tmux 3.3a: Debian bookworm `tmux` 3.3a-3 from snapshot `20261030T000000Z`, the
  snapshot `packaging/sandbox/pins.json` pins for the sandbox image, which
  hand-started (supervisor) sessions run in.
- `LANG=C.UTF-8`, `TERM=xterm-256color`, clients attached with `-u`.

## Probes

Each probe starts its own tmux server on the socket given as the second argument and
kills it afterwards. Run each one as `python3 -I <probe> <tmux> <socket>`.

- [`cursor_probe.py`](cursor_probe.py): the pane prints a sequence; `#{cursor_x}` is
  how many columns tmux gave it.
- [`redraw_probe.py`](redraw_probe.py): the pane prints `⚠️X|` (U+26A0 U+FE0F X |) on
  row 0 and `⚠Y|` on row 1. The probe shows `capture-pane`, then the bytes a newly
  attached 20x4 `ignore-size,read-only` client receives for those rows (a full redraw).
- [`live_probe.py`](live_probe.py): a client is attached first, then the pane echoes
  `⚠️X|`. The probe shows the bytes the client receives as live output.

Full output: [probes.log](probes.log).

## Results

| tmux | `⚠️` cursor_x | `⚠️X` cursor_x | `capture-pane` row 0 | Redraw bytes for row 0 | Live bytes after `⚠️` |
| --- | --- | --- | --- | --- | --- |
| 3.3a | 1 | 2 | `⚠️X\|` | `⚠️X\|` | `X\|` (no repositioning) |
| 3.4 | 2 | 3 | `⚠️ X\|` | `⚠️ ESC[1X ESC[C X\|` | `ESC[1;3H X\|` |
| 3.5a | 2 | 3 | `⚠️X\|` | `⚠️X\|` | `ESC[1;3H X\|` |

`⚠` without VS16 is 1 column, and U+2705 (an emoji that is always wide) is 2 columns,
in all three versions.

## Reading

- tmux 3.4 and 3.5a give a base character followed by VS16 two columns, as agent TUIs
  do (for example string-width). tmux 3.3a gives it one, so in a hand-started session
  on the sandbox image's tmux the pane is one column off from the agent's own layout
  for each such emoji.
- In tmux 3.4, `screen_write_combine` (`screen-write.c`, the `force_wide` branch) sets
  the padding flag at `cx` after `cx++`, one column too far right. Column 1 stays an
  ordinary blank cell (hence `⚠️ X|` in `capture-pane`), and the next character
  overwrites the misplaced padding cell.
- Live output in 3.4 and 3.5a is safe: tmux resets its cached cursor after the combined
  cell and places the next character with an absolute position (`ESC[1;3H`).
- A redraw is not. In 3.4, the `ESC[1X ESC[C` for the stray blank puts `X` in column 2
  (where the pane has it) only if the viewer draws `⚠️` as one column. A viewer that
  draws it as two columns puts `X` in column 3, so the rest of the row is shifted.
  In 3.5a it is the other way round.
- The worker's resize policy answers every attach, repaint and resize with a redraw.
  The viewer's width model must therefore match the tmux build of the pane it shows.
  The workaround and the follow-up are described in
  [terminal-stream.md](../../operations/terminal-stream.md#emoji-with-vs16-ufe0f).

## Not checked here

- The dashboard's terminal emulator and its width provider: that code is not in this
  repository. The required viewer behaviour is stated, not measured.
- The bundled host tmux of an installed worker was not inspected on a real node. The
  3.4 results are from the pinned upstream release built from source.
