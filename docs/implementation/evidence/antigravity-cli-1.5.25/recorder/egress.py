#!/usr/bin/env python3
"""Refusing HTTP(S) proxy: logs the requested host of each CONNECT/absolute-URI request, answers 403."""
import socketserver, sys, json, time
LOG = sys.argv[2]
class H(socketserver.StreamRequestHandler):
    def handle(self):
        line = self.rfile.readline(4096).decode("latin1").strip()
        parts = line.split(" ")
        target = parts[1] if len(parts) > 1 else ""
        if parts and parts[0] != "CONNECT":
            target = target.split("?")[0]
        with open(LOG, "a") as f:
            f.write(json.dumps({"t": round(time.time(), 1), "method": parts[0] if parts else "", "target": target}) + "\n")
        self.wfile.write(b"HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
class S(socketserver.ThreadingTCPServer):
    allow_reuse_address = True
S(("127.0.0.1", int(sys.argv[1])), H).serve_forever()
