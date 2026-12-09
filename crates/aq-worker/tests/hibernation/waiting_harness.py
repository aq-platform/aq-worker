#!/usr/bin/env python3
"""A deterministic harness with an original owner question and an unresolved effect."""

import http.client
import json
import os
import socket
import subprocess
import sys
import time
import traceback
from contextlib import closing
from pathlib import Path

launch = Path(sys.argv[2])


<<<<<<< HEAD
def report_error(kind, error, stack):
    error_file = launch / "harness-error.tmp"
    error_file.write_text("".join(traceback.format_exception(kind, error, stack)))
    error_file.rename(launch / "harness-error")
=======
def publish_marker(name, content):
    pending = launch / (name + ".tmp")
    pending.write_text(content)
    pending.replace(launch / name)


def report_error(kind, error, stack):
    publish_marker("harness-error", "".join(traceback.format_exception(kind, error, stack)))
>>>>>>> refs/remotes/central/main


sys.excepthook = report_error
setup = json.loads((launch / "harness.json").read_text())
checkpoint = "/v1/agent/suspension/checkpoint"
questions = "/v1/agent/questions"


class Channel(http.client.HTTPConnection):
    def connect(self):
        self.sock = socket.socket(socket.AF_UNIX)
        self.sock.connect(setup["socket"])


def exchange(method, route, body=None):
    with closing(Channel("aq", timeout=5)) as connection:
        headers = {} if body is None else {"Content-Type": "application/json"}
        connection.request(method, route, None if body is None else json.dumps(body), headers)
        response = connection.getresponse()
        payload = response.read()
        assert "application/json" in response.getheader("Content-Type", ""), (
            response.status,
            payload,
        )
        return response.status, json.loads(payload)


status, question = exchange("POST", questions, {"question": "Keep the current approval?"})
assert status == 200 and question["state"] == "pending", (status, question)
<<<<<<< HEAD
(launch / "waiting.tmp").write_text(question["id"])
(launch / "waiting.tmp").rename(launch / "waiting")
=======
# Readers use the presence of the file as readiness.
publish_marker("waiting", question["id"])
>>>>>>> refs/remotes/central/main
while True:
    status, challenge = exchange("GET", checkpoint)
    assert status == 200
    if challenge is not None:
        break
    time.sleep(0.01)

assert challenge["request"]["continuation"]["wait"]["wait_id"] == question["wait_id"]
summary = {
    "text": f"Waiting on original question {question['id']}; approval remains pending.",
    "context_references": [],
    "pending_operation_ids": [setup["operation"]],
}

# This operation wins the first fence race. Its accepted ID invalidates the
# challenge even though it is a read and leaves the approval untouched.
assert exchange("GET", questions)[0] == 200
assert exchange("POST", checkpoint, {"challenge": challenge, "summary": summary})[0] == 403
_, fresh = exchange("GET", checkpoint)
assert fresh["last_accepted_operation_id"] != challenge["last_accepted_operation_id"]
body = {"challenge": fresh, "summary": summary}
tool = subprocess.Popen(
    [setup["worker"], "harness-checkpoint", "--wait-id", question["wait_id"]],
    env={**os.environ, "AQ_CHANNEL": "unix:" + setup["socket"]},
    stdin=subprocess.PIPE,
    stdout=subprocess.PIPE,
    stderr=subprocess.PIPE,
    text=True,
)
tool.stdin.write(json.dumps(summary))
tool.stdin.close()
message = tool.stdout.readline()
assert message.startswith("Checkpoint accepted"), (message, tool.stderr.read())
assert tool.poll() is None
assert exchange("POST", checkpoint, body) == (200, {"accepted": True})
assert exchange("POST", questions, {"question": "must be refused"})[0] == 403
<<<<<<< HEAD
(launch / "fenced.tmp").write_text(json.dumps(fresh))
(launch / "fenced.tmp").rename(launch / "fenced")
=======
publish_marker("fenced", json.dumps(fresh))
>>>>>>> refs/remotes/central/main

# The worker guardian, not the checkpoint producer, owns the stop.
while True:
    time.sleep(1)
