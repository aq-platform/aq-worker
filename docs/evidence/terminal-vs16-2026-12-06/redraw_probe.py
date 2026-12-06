import os, pty, sys, time, select, struct, fcntl, termios, subprocess
tmux, sock = sys.argv[1], sys.argv[2]
env = {"PATH": "/usr/bin:/bin", "TERM": "xterm-256color", "LANG": "C.UTF-8"}
run = lambda *a: subprocess.run([tmux, "-u", "-S", sock, *a], env=env, capture_output=True)
run("kill-server")
# Pane runs a program that prints U+26A0 U+FE0F then 'X|' on row 0 and U+26A0 alone then 'Y|' on row 1.
run("new-session", "-d", "-s", "aq", "-x", "20", "-y", "4",
    "printf '\\342\\232\\240\\357\\270\\217X|\\r\\n\\342\\232\\240Y|'; exec sleep 1000")
time.sleep(0.5)
print("version", run("-V").stdout.decode().strip())
print("cursor after row1:", run("display-message", "-p", "-t", "aq", "#{cursor_x},#{cursor_y}").stdout.decode().strip())
print("capture:", run("capture-pane", "-p", "-t", "aq").stdout.decode().splitlines()[:2])
pid, fd = pty.fork()
if pid == 0:
    os.execve(tmux, [tmux, "-u", "-S", sock, "attach-session", "-f", "ignore-size,read-only", "-t", "aq"], env)
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 4, 20, 0, 0))
out = b""
end = time.time() + 1.5
while time.time() < end:
    r, _, _ = select.select([fd], [], [], 0.1)
    if r:
        try: out += os.read(fd, 65536)
        except OSError: break
i = out.find(b"\xe2\x9a\xa0")
print("attach bytes around first U+26A0:", repr(out[max(0, i-12): i+40]))
run("kill-server")
os.kill(pid, 9)
