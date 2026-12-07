"""Run the native runtime smoke's VS16 check against tmux binaries.

Usage (from the repository root): python3 -I docs/evidence/terminal-vs16-2026-12-07/smoke_check.py <tmux>...
Each tmux gets its own server on a private socket, killed afterwards.
"""
import importlib.util
import os
from pathlib import Path
import subprocess
import sys
import tempfile

ROOT = Path(__file__).resolve().parents[3]
spec = importlib.util.spec_from_file_location('smoke', ROOT / 'packaging/native-runtime/smoke.py')
smoke = importlib.util.module_from_spec(spec)
spec.loader.exec_module(smoke)
env = {'PATH': '/usr/bin:/bin', 'LANG': 'C.UTF-8', 'TERM': 'xterm-256color', 'HOME': tempfile.gettempdir()}
for tmux in sys.argv[1:]:
    with tempfile.TemporaryDirectory() as directory:
        socket = os.path.join(directory, 'tmux.sock')
        try:
            smoke.check_vs16_width(tmux, socket, env)
            print(tmux, 'accepted')
        except ValueError as error:
            print(tmux, 'refused:', error)
        finally:
            subprocess.run([tmux, '-S', socket, 'kill-server'], capture_output=True)
