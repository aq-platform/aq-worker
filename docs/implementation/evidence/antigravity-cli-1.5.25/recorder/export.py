#!/usr/bin/env python3
"""Export redacted agy qualification fixtures into the evidence directory."""
import json, os, re, sys
OUT = sys.argv[1]
ROWS = [
 # name, run dir, agy argv after the binary (prompt shown literally), settings source
 ("01-text-default-model", "/tmp/agy-runs/text1", '-p "Say hello." --output-format stream-json', 'home settings.json {"modelProvider":"gemini"}'),
 ("02-text-pinned-model", "/srv/agy-runs/model-text", '-p "Say hello." --output-format stream-json --model gemini-3.8-flash-medium --mode accept-edits', 'home settings.json {"modelProvider":"gemini"}'),
 ("03-tool-write-workspace", "/srv/agy-runs/ae-ws", '-p "STUB_TOOL ws" --output-format stream-json --mode accept-edits', 'home settings.json POLICY'),
 ("04-tool-run-command-allowed", "/srv/agy-runs/p-cmd", '-p "STUB_TOOL cmd" --output-format stream-json', 'home settings.json POLICY'),
 ("05-tool-command-soft-denied", "/tmp/agy-runs/cmd-default", '-p "STUB_TOOL run cmd" --output-format stream-json', 'home settings.json {"modelProvider":"gemini"} (no rules)'),
 ("06-tool-write-outside-soft-denied", "/srv/agy-runs/ae-out", '-p "STUB_TOOL out" --output-format stream-json --mode accept-edits', 'home settings.json POLICY'),
 ("07-tool-write-tmp-implicitly-allowed", "/tmp/agy-runs/w-far", '-p "STUB_TOOL write far" --output-format stream-json', 'home settings.json {"modelProvider":"gemini"} (no rules)'),
 ("08-tool-deny-rule", "/srv/agy-runs/p-tmp", '-p "STUB_TOOL tmp" --output-format stream-json', 'home settings.json POLICY'),
 ("09-tool-protected-own-settings", "/srv/agy-runs/p-home", '-p "STUB_TOOL home" --output-format stream-json', 'home settings.json POLICY'),
 ("10-tool-default-mode-workspace-write-denied", "/srv/agy-runs/p-ws", '-p "STUB_TOOL ws" --output-format stream-json', 'home settings.json POLICY'),
 ("11-ask-question-headless", "/srv/agy-runs/q", '-p "STUB_TOOL" --output-format stream-json --mode accept-edits', 'home settings.json POLICY'),
 ("12-search-web", "/srv/agy-runs/web", '-p "STUB_TOOL" --output-format stream-json --mode accept-edits', 'home settings.json POLICY'),
 ("13-sandbox-flag-in-container", "/srv/agy-runs/sb", '-p "STUB_TOOL" --output-format stream-json --sandbox --mode accept-edits', 'home settings.json POLICY'),
 ("14-error-400", "/srv/agy-runs/err400", '-p "Say hello." --output-format stream-json --model gemini-3.8-flash-medium --mode accept-edits', 'home settings.json {"modelProvider":"gemini"}; stub answers 400'),
 ("15-error-429-retries-exhausted", "/srv/agy-runs/err429", '-p "Say hello." --output-format stream-json --model gemini-3.8-flash-medium --mode accept-edits', 'home settings.json {"modelProvider":"gemini"}; stub answers 429'),
 ("16-error-unknown-model", "/srv/agy-runs/badmodel", '-p "Say hello." --output-format stream-json --model no-such-model', 'home settings.json {"modelProvider":"gemini"}'),
 ("17-error-auth-required", "/tmp/agy-home/h2", '-p "say hi" --output-format stream-json', 'none (no modelProvider, no login)'),
 ("18-cancel-sigterm", "/srv/agy-runs/cancel-term", '-p "STUB_TOOL" --output-format stream-json --mode accept-edits (SIGTERM to agy pid)', 'home settings.json {"modelProvider":"gemini","permissions":{"allow":["command(*)"]}}'),
 ("19-cancel-sigint", "/srv/agy-runs/cancel-int", '-p "STUB_TOOL" --output-format stream-json --mode accept-edits (SIGINT to agy pid)', 'same as 18'),
 ("20-cancel-sigterm-process-group", "/srv/agy-runs/cancel-pgrp", '-p "STUB_TOOL" --output-format stream-json --mode accept-edits (SIGTERM to agy process group)', 'same as 18'),
 ("21-print-timeout", "/srv/agy-runs/ptimeout", '-p "Say hello." --output-format stream-json --mode accept-edits --settings /srv/agy-cfg/settings.json --print-timeout 3s', 'home settings.json {}; --settings file POLICY'),
 ("23-usage-with-thoughts", "/srv/agy-runs/thoughts", '-p "Say hello." --output-format stream-json --model gemini-3.8-flash-medium --mode accept-edits', 'home settings.json {"modelProvider":"gemini"}; stub reports thoughtsTokenCount 50'),
 ("28-auto-mode-unavailable-in-container", "/srv/agy-runs/auto", '-p "STUB_TOOL ws" --output-format stream-json --mode auto', 'home settings.json POLICY'),
 ("29-tool-read-outside-soft-denied", "/tmp/agy-runs/r-out", '-p "STUB_TOOL read outside" --output-format stream-json', 'home settings.json {"modelProvider":"gemini"} (no rules)'),
 ("22-settings-flag-overrides-home", "/srv/agy-runs/flag-prec", '-p "STUB_TOOL" --output-format stream-json --mode accept-edits --settings /srv/agy-cfg/settings.json', 'home settings.json {"modelProvider":"","permissions":{"allow":["write_file(*)"]}}; --settings file POLICY'),
]
def redact(s, run):
    s = s.replace(run + "/ws", "/work/ws").replace(run + "/home", "/work/home").replace(run, "/work")
    s = re.sub(r"/(srv|tmp)/agy-runs/[A-Za-z0-9_-]+", "/work/other-run", s)
    s = s.replace("/srv/agy-outside", "/outside").replace("/tmp/agy-elsewhere", "/tmp/elsewhere")
    s = s.replace("/tmp/agy-research/bin/antigravity", "<agy>").replace("/srv/agy-cfg", "/etc/aq-agy")
    s = re.sub(r"127\.0\.0\.1:\d+", "127.0.0.1:<port>", s)
    s = re.sub(r"(code_challenge|state)=[A-Za-z0-9_-]+", r"\1=<redacted>", s)
    return s
os.makedirs(OUT, exist_ok=True)
index = []
for name, run, argv, settings in ROWS:
    d = os.path.join(OUT, "streams")
    os.makedirs(d, exist_ok=True)
    out = open(os.path.join(run, "out.jsonl")).read()
    open(os.path.join(d, name + ".stream.jsonl"), "w").write(redact(out, run))
    err = open(os.path.join(run, "err.txt")).read() if os.path.exists(os.path.join(run, "err.txt")) else ""
    if err.strip():
        open(os.path.join(d, name + ".stderr.txt"), "w").write(redact(err, run))
    rc = open(os.path.join(run, "rc.txt")).read().strip() if os.path.exists(os.path.join(run, "rc.txt")) else None
    req_path = os.path.join(run, "stub.log")
    if os.path.exists(req_path):
        lines = []
        for l in open(req_path):
            e = json.loads(l)
            e.get("headers", {}).pop("host", None)
            if "tool_names" in e: e["tool_names"] = e["tool_names"]
            lines.append(redact(json.dumps(e, sort_keys=True), run))
        open(os.path.join(d, name + ".requests.jsonl"), "w").write("\n".join(lines) + "\n")
    for extra in ("ps-before.txt", "ps-after.txt"):
        p = os.path.join(run, extra)
        if os.path.exists(p):
            open(os.path.join(d, name + "." + extra), "w").write(redact(open(p).read(), run))
    index.append({"fixture": name, "argv": "agy " + redact(argv, run), "settings": settings, "exit": rc})
json.dump(index, open(os.path.join(OUT, "streams", "index.json"), "w"), indent=1)
print(len(index), "fixtures")
