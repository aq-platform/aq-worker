"""Hostless checks of the qualification inputs and verifier, with real Git."""
from copy import deepcopy
import http.server
import json
from pathlib import Path
import os
import runpy
import shutil
import socketserver
import subprocess
import sys
import tempfile
import threading
import time
import unittest
import uuid

QUAL = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(QUAL))
import managed_checkpoint_agent as agent

harness = runpy.run_path(str(QUAL / "qualify-managed-checkpoints.py"))
git = harness["git"]
QualificationError = harness["QualificationError"]


def commit(work, message):
    git(work, "add", ".")
    git(work, "-c", "user.name=Fixture", "-c", "user.email=fixture@invalid", "commit", "-qm", message)
    return git(work, "rev-parse", "HEAD").decode().strip()


class AgentAndPublication(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory(prefix="aq-mc-test-", dir="/tmp")
        self.addCleanup(temp.cleanup)
        self.root = Path(temp.name)
        harness["prepare"](self.root)
        self.fixture = harness["read_json"](self.root / "fixture.json")

    def record(self, work, *, squash=False):
        seen = []
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["message"]
                seen.append((self.path, message, self.headers.get("Authorization"),
                             (work / "value.txt").read_text(), (work / "capture.txt").exists()))
                if squash and len(seen) == 2:
                    git(work, "reset", "--soft", parent.fixture["base"]["hex"])
                revision = commit(work, message)
                value = revision if len(seen) == 1 else harness["object_id"](revision)
                self.send_response(201)
                self.end_headers()
                self.wfile.write(json.dumps({"commit": value}).encode())

            def log_message(self, *_):
                pass

        path = str(self.root / "channel.sock")
        with socketserver.UnixStreamServer(path, Handler) as server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                result = agent.run(path, work)
            finally:
                server.shutdown()
                thread.join()
        self.assertEqual(seen, [
            (agent.ROUTE, agent.RED_MESSAGE, None, "red\n", False),
            (agent.ROUTE, agent.GREEN_MESSAGE, None, "green\n", False),
        ])
        return result

    def journal(self, conclusion, captured):
        node, attempt, report, stop, artifact, transfer, retention, capture_op, export_op = (
            str(uuid.uuid4()) for _ in range(9))
        checkpoint = {"source": harness["object_id"](captured)}
        source = {
            "operations": {
                "checkpoint": {"request": {"operation": "workspace.checkpoint", "params": {"quiescent": True}},
                               "result": checkpoint, "operation_id": capture_op},
                "export": {"request": {"operation": "artifact.export"}, "result": {"artifact_handle": artifact},
                           "operation_id": export_op},
            },
            "checkpoint": checkpoint,
            "export": {"artifact": artifact, "manifest": {**checkpoint, "bundle_size": 1},
                       "manifest_digest": "raw"},
            "transfer": {"transfer_id": transfer, "artifact_id": artifact, "role": "checkpoint",
                         "checkpoint": checkpoint["source"], "bundle_bytes": 1, "manifest_digest": "raw",
                         "source": {k: v for k, v in self.fixture.items() if k != "branch"}},
            "receipt": {"receipt_id": retention, "retention_handle": artifact, "transfer_id": transfer,
                        "source": checkpoint["source"], "manifest_digest": "canonical",
                        "repository_id": self.fixture["repository_id"], "binding_generation": 1},
        }
        history = {
            "intake_closed": True,
            "claim": {"bytes": list(json.dumps({"conclusion": conclusion}).encode())},
            "stop": {"outcome": "success", "stopped_receipt": stop},
            "report": {"request": {"outcome": "success", "report_id": report,
                                   "binding": {"attempt_id": attempt}, "source_receipt_ids": [retention]}},
            "receipt": {"stopped_receipt": stop, "disposition": "recorded", "report_id": report},
            "source": source,
        }
        return node, {"state": {"identity": {"node_id": node}, "attempts": {attempt: {"result": history}}}}, history

    def recorded(self, conclusion, captured):
        node, snapshot, _ = self.journal(conclusion, captured)
        journal = self.root / "journal.json"
        journal.write_text(json.dumps(snapshot))
        return harness["read_recording"](journal, self.fixture, node)

    def publish(self, work):
        git(work, "push", "--quiet", harness["bare"](self.root).as_uri(), "HEAD:refs/heads/main")

    def test_channel_calls_follow_red_then_green_and_fresh_fetch_proves_both(self):
        work = self.root / "seed"
        conclusion = self.record(work)
        captured = commit(work, "Stopped capture")
        evidence = self.recorded(conclusion, captured)
        self.publish(work)
        result = harness["verify_publication"](self.root, self.fixture, evidence)
        self.assertEqual(result["tip"], captured)
        self.assertEqual([test["exit_code"] for test in result["tests"]], [1, 0])
        self.assertEqual([test["commit"] for test in result["tests"]],
                         [call["commit"] for call in evidence["checkpoint_requests"]])

    def test_missing_channel_evidence_or_retention_refuses(self):
        work = self.root / "seed"
        conclusion = self.record(work)
        captured = commit(work, "Stopped capture")
        node, snapshot, history = self.journal(conclusion, captured)
        journal = self.root / "journal.json"
        good = deepcopy(history)
        for missing in ("claim", "stop", "receipt"):
            with self.subTest(missing=missing):
                history.clear()
                history.update(deepcopy(good))
                if missing == "claim":
                    history["claim"]["bytes"] = list(b'{"conclusion":"Changes: check.sh"}')
                elif missing == "receipt":
                    history["source"]["receipt"]["retention_handle"] = str(uuid.uuid4())
                else:
                    history["stop"]["outcome"] = "failed"
                journal.write_text(json.dumps(snapshot))
                with self.assertRaises(QualificationError):
                    harness["read_recording"](journal, self.fixture, node)

    def test_missing_publication_refuses(self):
        work = self.root / "seed"
        conclusion = self.record(work)
        captured = commit(work, "Stopped capture")
        with self.assertRaisesRegex(QualificationError, "merge-base"):
            harness["verify_publication"](self.root, self.fixture, self.recorded(conclusion, captured))

    def test_squashed_history_refuses_even_with_passing_tip(self):
        work = self.root / "seed"
        conclusion = self.record(work, squash=True)
        captured = commit(work, "Stopped capture")
        self.publish(work)
        with self.assertRaisesRegex(QualificationError, "Git show|parent chain"):
            harness["verify_publication"](self.root, self.fixture, self.recorded(conclusion, captured))

    def test_check_is_run_on_fetched_tree_even_when_receipts_claim_red(self):
        work = self.root / "seed"
        (work / "check.sh").write_bytes(agent.TEST)
        (work / "value.txt").write_text("green\n")
        red = commit(work, agent.RED_MESSAGE)
        (work / "value.txt").chmod(0o755)
        green = commit(work, agent.GREEN_MESSAGE)
        (work / "capture.txt").write_text(self.fixture["repository_id"] + "\n")
        captured = commit(work, "Stopped capture")
        self.publish(work)
        conclusion = f"Qualification {self.fixture['repository_id']} red=200/{red}/1 green=200/{green}/0"
        with self.assertRaisesRegex(QualificationError, "wrong exit status"):
            harness["verify_publication"](self.root, self.fixture, self.recorded(conclusion, captured))


@unittest.skipUnless(os.environ.get("AQ_CHECKPOINT_TEST_GIT"), "requires explicit local aq-git binary")
class CentralBootstrap(unittest.TestCase):
    def test_real_aq_git_retains_seed(self):
        with tempfile.TemporaryDirectory(prefix="aq-mc-test-", dir="/tmp") as directory:
            root = Path(directory)
            harness["prepare"](root)
            fixture = harness["read_json"](root / "fixture.json")
            socket_path = root / "central.sock"
            with subprocess.Popen(
                [os.environ["AQ_CHECKPOINT_TEST_GIT"], "--state-dir", root / "central",
                 "--git-executable", shutil.which("git"), "--listen", socket_path, "serve"],
                stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, start_new_session=True,
            ) as child:
                try:
                    deadline = time.monotonic() + 10
                    while not socket_path.exists():
                        self.assertIsNone(child.poll())
                        harness["timed_poll"](deadline, "central aq-git socket absent")
                    result = harness["seed_central"](root, fixture, socket_path)
                    self.assertEqual(result["base"], fixture["base"])
                    self.assertEqual(result["repository_id"], fixture["repository_id"])
                finally:
                    harness["stop"](child)


if __name__ == "__main__":
    unittest.main()
