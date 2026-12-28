#!/usr/bin/env python3
"""Scripted Gemini-API stub for qualifying agy. Logs request shape (no key values)."""
import json, sys, http.server, threading, os

LOG = sys.argv[2]
SCENARIO = {"mode": os.environ.get("STUB_MODE", "tool")}
lock = threading.Lock()
count = {"n": 0}

def log(obj):
    with lock, open(LOG, "a") as f:
        f.write(json.dumps(obj) + "\n")

def sse(handler, chunks):
    handler.send_response(200)
    handler.send_header("Content-Type", "text/event-stream")
    handler.send_header("Connection", "close")
    handler.close_connection = True
    handler.end_headers()
    for c in chunks:
        handler.wfile.write(b"data: " + json.dumps(c).encode() + b"\r\n\r\n")
        handler.wfile.flush()

def usage(p, c, cached=0, thoughts=0):
    u = {"promptTokenCount": p, "candidatesTokenCount": c, "totalTokenCount": p + c + thoughts}
    if cached: u["cachedContentTokenCount"] = cached
    if thoughts: u["thoughtsTokenCount"] = thoughts
    return u

class H(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    def log_message(self, *a): pass
    def handle_any(self):
        n = int(self.headers.get("Content-Length") or 0)
        body = self.rfile.read(n) if n else b""
        path, _, query = self.path.partition("?")
        q = "&".join(p if not p.startswith("key=") else "key=<redacted>" for p in query.split("&") if p)
        hdrs = {k.lower(): ("<redacted len=%d>" % len(v) if k.lower() in ("x-goog-api-key", "authorization") else v)
                for k, v in self.headers.items()}
        entry = {"method": self.command, "path": path, "query": q, "headers": hdrs}
        req = None
        if body:
            try:
                req = json.loads(body)
                entry["body_keys"] = sorted(req.keys())
                contents = req.get("contents", [])
                entry["n_contents"] = len(contents)
                entry["last_parts_kinds"] = [sorted(p.keys()) for p in (contents[-1].get("parts", []) if contents else [])]
                tools = req.get("tools", [])
                entry["tool_names"] = sorted(fd.get("name") for t in tools for fd in t.get("functionDeclarations", []) or [])
                entry["generationConfig"] = req.get("generationConfig")
                entry["has_systemInstruction"] = "systemInstruction" in req
                entry["tools_other"] = [sorted(k for k in t if k != "functionDeclarations") for t in tools]
                fr = [p["functionResponse"] for p in (contents[-1].get("parts", []) if contents else []) if "functionResponse" in p]
                if fr: entry["functionResponse"] = json.dumps(fr)[:800]
                decl = LOG + ".tools.json"
                if tools and not os.path.exists(decl):
                    with open(decl, "w") as f: json.dump(tools, f, indent=1)
            except Exception as e:
                entry["body_unparsed_len"] = len(body)
        log(entry)
        if self.command != "POST" or ":streamGenerateContent" not in path and ":generateContent" not in path:
            self.send_response(404); self.send_header("Content-Type", "application/json")
            b = json.dumps({"error": {"code": 404, "message": "stub: not found", "status": "NOT_FOUND"}}).encode()
            self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b); return
        mode = SCENARIO["mode"]
        model = path.split("/models/")[-1].split(":")[0]
        if mode == "error":
            code = int(os.environ.get("STUB_ERR_CODE", "429"))
            status = {429: "RESOURCE_EXHAUSTED", 400: "INVALID_ARGUMENT", 403: "PERMISSION_DENIED"}.get(code, "UNKNOWN")
            self.send_response(code); self.send_header("Content-Type", "application/json")
            b = json.dumps({"error": {"code": code, "message": "stub: refused", "status": status}}).encode()
            self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b); return
        last = req["contents"][-1] if req and req.get("contents") else {}
        kinds = {k for p in last.get("parts", []) for k in p}
        streaming = ":streamGenerateContent" in path
        if not streaming:
            # side request (e.g. title / checkpoint / classifier): plain JSON text answer
            resp = {"candidates": [{"content": {"role": "model", "parts": [{"text": "stub summary"}]}, "finishReason": "STOP", "index": 0}],
                    "usageMetadata": usage(100, 5), "modelVersion": model}
            b = json.dumps(resp).encode()
            self.send_response(200); self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(b))); self.end_headers(); self.wfile.write(b); return
        if mode == "tool" and "functionResponse" not in kinds and req and any(
                "STUB_TOOL" in (p.get("text") or "") for c in req["contents"] for p in c.get("parts", [])) and not any(
                "functionCall" in p for c in req["contents"] for p in c.get("parts", [])):
            call = json.loads(os.environ["STUB_CALL"])
            fname, args = call["name"], call["args"]
            log({"stub_decision": "functionCall", "name": fname})
            sse(self, [{"candidates": [{"content": {"role": "model", "parts": [{"functionCall": {"name": fname, "args": args}}]},
                         "finishReason": "STOP", "index": 0}], "usageMetadata": usage(1200, 40), "modelVersion": model}])
            return
        if os.environ.get("STUB_HANG_AFTER_TOOL"):
            log({"stub_decision": "hang"})
            import time; time.sleep(600)
        sse(self, [
            {"candidates": [{"content": {"role": "model", "parts": [{"text": "Done: "}]}, "index": 0}], "modelVersion": model},
            {"candidates": [{"content": {"role": "model", "parts": [{"text": "stub reply."}]}, "finishReason": "STOP", "index": 0}],
             "usageMetadata": usage(1300, 6, cached=1024, thoughts=int(os.environ.get("STUB_THOUGHTS", "0"))), "modelVersion": model},
        ])
    do_POST = handle_any
    do_GET = handle_any

srv = http.server.ThreadingHTTPServer(("127.0.0.1", int(sys.argv[1])), H)
srv.serve_forever()
