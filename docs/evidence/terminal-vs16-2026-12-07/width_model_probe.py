"""Do a tmux pane's live output and its full redraw put text in the same columns?

Usage: python3 -I width_model_probe.py <tmux> <socket>

The pane waits until a viewer is attached, then prints the ROWS below. The probe
records the bytes that viewer receives (live output), then attaches a second, fresh
viewer and records its bytes (the full redraw that the relay's attach, repaint and
resize produce). Both byte streams are replayed through a small terminal model, once
with a viewer that draws an emoji with VS16 (U+FE0F) as one column (xterm.js default
width table) and once as two columns (a VS16-aware width provider). For every row the
probe compares the columns of the ASCII characters:

- live vs redraw: does a redraw move text the live output put elsewhere?
- vs agent: the columns an agent that counts VS16 sequences as two columns (as agent
  TUIs do, for example string-width) expects.

Set PROBE_DUMP=1 to print both complete byte streams. Exit status 0 always; the
verdict lines are the result.
"""
import fcntl
import os
import pty
import select
import struct
import subprocess
import sys
import termios
import time
import unicodedata

COLUMNS, LINES = 30, 8
W = "⚠️"  # U+26A0 U+FE0F
ROWS = [
    W + "X|",
    W + W + "Y|",
    "a" + W + " b|",
    "✅Z|",  # U+2705, always wide (control)
    W + "0123456789012345678901234567",  # exactly the full row at two columns
    "⚠W|",  # U+26A0 without VS16 (control)
]


def width(ch):
    if unicodedata.combining(ch) or ch == "️" or ch == "‍":
        return 0
    return 2 if unicodedata.east_asian_width(ch) in "WF" else 1


class Screen:
    """Just enough of a VT100/xterm model for tmux's output to a TERM=xterm-256color client."""

    def __init__(self, vs16_columns):
        self.vs16 = vs16_columns
        self.cells = [[" "] * COLUMNS for _ in range(LINES)]
        self.x = self.y = 0
        self.wrap = False
        self.last = None  # (y, x) of the last printed base character
        self.unknown = set()

    def put(self, ch):
        w = width(ch)
        if w == 0:
            if ch == "️" and self.last is not None:
                y, x = self.last
                self.cells[y][x] += ch
                if self.vs16 == 2 and x + 1 < COLUMNS and self.x == x + 1 and not self.wrap:
                    self.cells[y][x + 1] = ""  # the cell becomes wide
                    self.x += 1
                    if self.x >= COLUMNS:
                        self.x, self.wrap = COLUMNS - 1, True
            return
        if self.wrap:
            self.x, self.wrap = 0, False
            self.lf()
        if w == 2 and self.x == COLUMNS - 1:
            self.x = 0
            self.lf()
        self.cells[self.y][self.x] = ch
        self.last = (self.y, self.x)
        if w == 2:
            self.cells[self.y][self.x + 1] = ""
        self.x += w
        if self.x >= COLUMNS:
            self.x, self.wrap = COLUMNS - 1, True

    def lf(self):
        if self.y == LINES - 1:
            self.cells = self.cells[1:] + [[" "] * COLUMNS]
        else:
            self.y += 1

    def csi(self, params, final):
        private = params.startswith(("?", ">", "="))
        nums = [int(p) if p.isdigit() else 0 for p in params.lstrip("?>=").split(";")] if params else []
        n = (nums[0] if nums and nums[0] else 1)
        if private or final in "mrhlnqtc":
            return
        self.wrap = False
        if final in "Hf":
            self.y = min(LINES, max(1, nums[0] if nums and nums[0] else 1)) - 1
            self.x = min(COLUMNS, max(1, nums[1] if len(nums) > 1 and nums[1] else 1)) - 1
        elif final == "C":
            self.x = min(COLUMNS - 1, self.x + n)
        elif final == "D":
            self.x = max(0, self.x - n)
        elif final == "A":
            self.y = max(0, self.y - n)
        elif final == "B":
            self.y = min(LINES - 1, self.y + n)
        elif final == "G":
            self.x = min(COLUMNS, n) - 1
        elif final == "d":
            self.y = min(LINES, n) - 1
        elif final == "X":
            for i in range(self.x, min(COLUMNS, self.x + n)):
                self.cells[self.y][i] = " "
        elif final == "K":
            mode = nums[0] if nums else 0
            span = {0: range(self.x, COLUMNS), 1: range(0, self.x + 1), 2: range(COLUMNS)}[mode]
            for i in span:
                self.cells[self.y][i] = " "
        elif final == "J":
            mode = nums[0] if nums else 0
            rows = {0: range(self.y + 1, LINES), 1: range(0, self.y), 2: range(LINES), 3: range(0)}[mode]
            if mode == 0:
                self.csi("", "K")
            for r in rows:
                self.cells[r] = [" "] * COLUMNS
        else:
            self.unknown.add(final)

    def feed(self, data):
        text = data.decode("utf-8", "replace")
        i = 0
        while i < len(text):
            ch = text[i]
            if ch == "\x1b":
                nxt = text[i + 1] if i + 1 < len(text) else ""
                if nxt == "[":
                    j = i + 2
                    while j < len(text) and not ("\x40" <= text[j] <= "\x7e"):
                        j += 1
                    self.csi(text[i + 2:j], text[j] if j < len(text) else "")
                    i = j + 1
                elif nxt == "]":  # OSC: skip to BEL or ST
                    j = i + 2
                    while j < len(text) and text[j] != "\x07" and text[j:j + 2] != "\x1b\\":
                        j += 1
                    i = j + (1 if j < len(text) and text[j] == "\x07" else 2)
                elif nxt in "()":
                    i += 3
                else:
                    i += 2
                continue
            if ch == "\r":
                self.x, self.wrap = 0, False
            elif ch == "\n":
                self.wrap = False
                self.lf()
            elif ch == "\b":
                self.x = max(0, self.x - 1)
            elif ch >= " ":
                self.put(ch)
            i += 1

    def ascii_columns(self):
        return [[(x, c) for x, c in enumerate(row) if c and c.isascii() and c != " "] for row in self.cells]


def show(screen, row):
    """One row, with the second cell of a two-column character shown as `_`."""
    return "".join(c or "_" for c in screen.cells[row]).rstrip()


def read_for(fd, seconds):
    out = b""
    end = time.time() + seconds
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r:
            try:
                out += os.read(fd, 65536)
            except OSError:
                break
    return out


def attach(tmux, sock, env):
    pid, fd = pty.fork()
    if pid == 0:
        os.execve(tmux, [tmux, "-u", "-S", sock, "attach-session", "-f", "ignore-size,read-only", "-t", "aq"], env)
    fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", LINES, COLUMNS, 0, 0))
    return pid, fd


def main():
    tmux, sock = sys.argv[1], sys.argv[2]
    env = {"PATH": "/usr/bin:/bin", "TERM": "xterm-256color", "LANG": "C.UTF-8"}
    run = lambda *a: subprocess.run([tmux, "-u", "-S", sock, *a], env=env, capture_output=True)
    run("kill-server")
    payload = "\r\n".join(ROWS).encode()
    octal = "".join("\\%03o" % b for b in payload)
    script = f"{tmux} -S {sock} wait-for go; printf '{octal}'; exec sleep 1000"
    run("new-session", "-d", "-s", "aq", "-x", str(COLUMNS), "-y", str(LINES), script)
    run("set-option", "-t", "aq", "status", "off")
    version = run("-V").stdout.decode().strip()
    live_pid, live_fd = attach(tmux, sock, env)
    before = read_for(live_fd, 0.7)  # the attach redraw of the still empty pane
    run("wait-for", "-S", "go")
    live_bytes = read_for(live_fd, 0.7)
    redraw_pid, redraw_fd = attach(tmux, sock, env)
    redraw_bytes = read_for(redraw_fd, 0.7)
    run("kill-server")
    for pid in (live_pid, redraw_pid):
        os.kill(pid, 9)
        os.waitpid(pid, 0)

    agent = Screen(2)
    agent.feed(payload)
    expected = agent.ascii_columns()
    print(f"== {tmux}: {version}")
    i = live_bytes.find(b"\xe2\x9a\xa0")
    print(version, "| live bytes from first U+26A0:", repr(live_bytes[i:i + 40]))
    i = redraw_bytes.find(b"\xe2\x9a\xa0")
    print(version, "| redraw bytes from first U+26A0:", repr(redraw_bytes[i:i + 40]))
    if os.environ.get("PROBE_DUMP"):
        print("live bytes:", repr(live_bytes))
        print("redraw bytes:", repr(redraw_bytes))
    for vs16 in (1, 2):
        live, redraw = Screen(vs16), Screen(vs16)
        live.feed(before + live_bytes)
        redraw.feed(redraw_bytes)
        a, b = live.ascii_columns(), redraw.ascii_columns()
        bad_redraw = [n for n in range(len(ROWS)) if a[n] != b[n]]
        bad_agent = [n for n in range(len(ROWS)) if b[n] != expected[n] or a[n] != expected[n]]
        unknown = "".join(sorted(live.unknown | redraw.unknown))
        print(f"{version} | viewer VS16={vs16} col | live==redraw: {'yes' if not bad_redraw else 'NO rows ' + str(bad_redraw)}"
              f" | matches agent columns: {'yes' if not bad_agent else 'NO rows ' + str(bad_agent)}"
              + (f" | unmodelled CSI finals: {unknown}" if unknown else ""))
        for n in sorted(set(bad_redraw) | set(bad_agent)):
            print(f"    row {n}: live {show(live, n)!r} redraw {show(redraw, n)!r} agent {show(agent, n)!r}")


main()
