import os, pty, sys, time, select, struct, fcntl, termios, subprocess
tmux, sock = sys.argv[1], sys.argv[2]
env = {"PATH": "/usr/bin:/bin", "TERM": "xterm-256color", "LANG": "C.UTF-8"}
run = lambda *a: subprocess.run([tmux, "-u", "-S", sock, *a], env=env, capture_output=True)
run("kill-server")
run("new-session", "-d", "-s", "aq", "-x", "20", "-y", "4", "cat")
time.sleep(0.3)
pid, fd = pty.fork()
if pid == 0:
    os.execve(tmux, [tmux, "-u", "-S", sock, "attach-session", "-f", "ignore-size,read-only", "-t", "aq"], env)
fcntl.ioctl(fd, termios.TIOCSWINSZ, struct.pack("HHHH", 4, 20, 0, 0))
def drain(t):
    out = b""; end = time.time() + t
    while time.time() < end:
        r, _, _ = select.select([fd], [], [], 0.05)
        if r: out += os.read(fd, 65536)
    return out
drain(0.8)
# The pane's `cat` echoes what send-keys -l types: U+26A0 U+FE0F then "X|".
run("send-keys", "-t", "aq", "-l", "⚠️X|")
print(run("-V").stdout.decode().strip(), "live bytes:", repr(drain(0.8)))
run("kill-server"); os.kill(pid, 9)
