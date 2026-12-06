import subprocess, sys, time
tmux, sock = sys.argv[1], sys.argv[2]
env = {"PATH": "/usr/bin:/bin", "TERM": "xterm-256color", "LANG": "C.UTF-8"}
run = lambda *a: subprocess.run([tmux, "-u", "-S", sock, *a], env=env, capture_output=True)
for label, text in [("U+26A0 U+FE0F", "\\342\\232\\240\\357\\270\\217"), ("U+26A0 U+FE0F X", "\\342\\232\\240\\357\\270\\217X"), ("U+26A0", "\\342\\232\\240"), ("U+2705 (wide)", "\\342\\234\\205")]:
    run("kill-server")
    run("new-session", "-d", "-s", "aq", "-x", "20", "-y", "4", f"printf '{text}'; exec sleep 1000")
    time.sleep(0.4)
    print(run("-V").stdout.decode().strip(), "|", label, "-> cursor_x", run("display-message", "-p", "-t", "aq", "#{cursor_x}").stdout.decode().strip())
run("kill-server")
