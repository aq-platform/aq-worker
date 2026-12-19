"""Hostless checks of the qualification inputs and verifier, with real Git."""
from copy import deepcopy
import hashlib
import http.server
import json
from pathlib import Path
import os
import runpy
import shutil
import socket
import socketserver
import stat
import subprocess
import sys
import tempfile
import threading
import time
import types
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

    def _channel_server(self, work, *, squash=False, duplicate_retry=False):
        seen = []
        refused = []
        parent = self

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_POST(self):
                message = json.loads(self.rfile.read(int(self.headers["Content-Length"])))["message"]
                credential_prefix = "aqa" + "_"
                if not message.strip() or credential_prefix in message:
                    refused.append((self.path, message))
                    self.send_response(403)
                    self.end_headers()
                    self.wfile.write(json.dumps({"code": "channel_refused"}).encode())
                    return
                seen.append((self.path, message, self.headers.get("Authorization"),
                             (work / "value.txt").read_text(), (work / "capture.txt").exists()))
                if squash and len(seen) == 2:
                    git(work, "reset", "--soft", parent.fixture["base"]["hex"])
                if not duplicate_retry and not git(work, "status", "--porcelain"):
                    revision = git(work, "rev-parse", "HEAD").decode().strip()
                elif duplicate_retry and not git(work, "status", "--porcelain"):
                    subprocess.run(
                        ["git", "-c", "user.name=Fixture", "-c", "user.email=fixture@invalid",
                         "commit", "--allow-empty", "-qm", message],
                        cwd=work, check=True, env=harness["GIT_ENV"],
                    )
                    revision = git(work, "rev-parse", "HEAD").decode().strip()
                else:
                    revision = commit(work, message)
                value = revision if len(seen) == 1 else harness["object_id"](revision)
                self.send_response(200 if len(seen) >= 3 else 201)
                self.end_headers()
                self.wfile.write(json.dumps({"commit": value}).encode())

            def log_message(self, *_):
                pass

        return Handler, seen, refused

    def record(self, work, *, squash=False, duplicate_retry=False):
        handler, seen, refused = self._channel_server(
            work, squash=squash, duplicate_retry=duplicate_retry)
        path = str(self.root / "channel.sock")
        with socketserver.UnixStreamServer(path, handler) as server:
            thread = threading.Thread(target=server.serve_forever)
            thread.start()
            try:
                result = agent.run(path, work)
                # Also verify a runtime-constructed credential-shaped message is refused (403).
                cred_message = "aqa" + "_" + ("Q" * 43)
                status, _ = agent.post_commit(path, cred_message)
                self.assertEqual(status, 403)
            finally:
                server.shutdown()
                thread.join()
        self.assertEqual(seen, [
            (agent.ROUTE, agent.RED_MESSAGE, None, "red\n", False),
            (agent.ROUTE, agent.GREEN_MESSAGE, None, "green\n", False),
            (agent.ROUTE, agent.RETRY_MESSAGE, None, "green\n", False),
        ])
        self.assertEqual(len(refused), 2)
        return result

    def journal(self, conclusion, captured, *, publication_path="managed", task_id=None):
        node, attempt, report, stop, artifact, transfer, retention, capture_op, export_op = (
            str(uuid.uuid4()) for _ in range(9))
        if publication_path == "worktree":
            task = task_id or str(uuid.uuid4())
            source = {
                "operations": {},
                "head": harness["object_id"](captured),
                "pushed": {"Pushed": {"task_ref": f"refs/heads/aq/{task}", "commit": captured}},
            }
            receipt_ids = []
        else:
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
            receipt_ids = [retention]
        history = {
            "intake_closed": True,
            "claim": {"bytes": list(json.dumps({"conclusion": conclusion}).encode())},
            "stop": {"outcome": "success", "stopped_receipt": stop},
            "report": {"request": {"outcome": "success", "report_id": report,
                                   "binding": {"attempt_id": attempt}, "source_receipt_ids": receipt_ids}},
            "receipt": {"stopped_receipt": stop, "disposition": "recorded", "report_id": report},
            "source": source,
        }
        return node, {"state": {"identity": {"node_id": node}, "attempts": {attempt: {"result": history}}}}, history

    def recorded(self, conclusion, captured, *, publication_path="managed"):
        node, snapshot, _ = self.journal(conclusion, captured, publication_path=publication_path)
        journal = self.root / "journal.json"
        journal.write_text(json.dumps(snapshot))
        return harness["read_recording"](journal, self.fixture, node, publication_path=publication_path)

    def publish(self, work):
        git(work, "push", "--quiet", harness["bare"](self.root).as_uri(), "HEAD:refs/heads/main")

    def test_channel_calls_follow_red_then_green_and_fresh_fetch_proves_both(self):
        for publication_path in ("managed", "worktree"):
            with self.subTest(publication_path=publication_path):
                temp = tempfile.TemporaryDirectory(prefix="aq-mc-path-", dir="/tmp")
                self.addCleanup(temp.cleanup)
                root = Path(temp.name)
                harness["prepare"](root)
                fixture = harness["read_json"](root / "fixture.json")
                old_root, old_fixture = self.root, self.fixture
                self.root, self.fixture = root, fixture
                try:
                    work = root / "seed"
                    conclusion = self.record(work)
                    captured = commit(work, "Stopped capture")
                    evidence = self.recorded(conclusion, captured, publication_path=publication_path)
                    self.publish(work)
                    result = harness["verify_publication"](root, fixture, evidence)
                finally:
                    self.root, self.fixture = old_root, old_fixture
                self.assertEqual(evidence["publication_path"], publication_path)
                self.assertEqual(result["publication_path"], publication_path)
                self.assertEqual(result["tip"], captured)
                self.assertTrue(evidence["unchanged_retry"]["preserved_commit"])
                self.assertEqual(evidence["content_guard"]["http_status"], 403)
                self.assertEqual([test["exit_code"] for test in result["tests"]], [1, 0, 0])
                self.assertEqual([test["role"] for test in result["tests"]], ["red", "green", "tip"])
                self.assertEqual([test["commit"] for test in result["tests"][:2]],
                                 [call["commit"] for call in evidence["checkpoint_requests"]])
                self.assertIn("expected green, got red", result["tests"][0]["stderr"])
                self.assertEqual(result["fetch"]["exit_code"], 0)
                self.assertEqual(len(result["ancestry"]["checks"]), 3)

    def test_unchanged_retry_mismatch_and_mode_cross_checks_refuse(self):
        work = self.root / "seed"
        with self.assertRaisesRegex(RuntimeError, "unchanged retry"):
            self.record(work, duplicate_retry=True)

        # Even if a forged claim reports a retry commit different from green, read_recording refuses.
        red_oid = "1" * 40
        green_oid = "2" * 40
        bad_retry = (f"Qualification {self.fixture['repository_id']} "
                     f"red=201/{red_oid}/1 green=201/{green_oid}/0 retry=200/{'3' * 40} guard=403")
        with self.assertRaisesRegex(QualificationError, "unchanged retry"):
            self.recorded(bad_retry, "4" * 40)

        # Cross-checking managed vs worktree rejects the opposite source shape.
        good = (f"Qualification {self.fixture['repository_id']} "
                f"red=201/{red_oid}/1 green=201/{green_oid}/0 retry=200/{green_oid} guard=403")
        with self.assertRaisesRegex(QualificationError, "direct push"):
            node, snapshot, _ = self.journal(good, "4" * 40, publication_path="worktree")
            j = self.root / "j-wt.json"
            j.write_text(json.dumps(snapshot))
            harness["read_recording"](j, self.fixture, node, publication_path="managed")
        with self.assertRaisesRegex(QualificationError, "did not push"):
            node, snapshot, _ = self.journal(good, "4" * 40, publication_path="managed")
            j = self.root / "j-mg.json"
            j.write_text(json.dumps(snapshot))
            harness["read_recording"](j, self.fixture, node, publication_path="worktree")

    def test_missing_channel_evidence_or_retention_refuses(self):
        work = self.root / "seed"
        conclusion = self.record(work)
        captured = commit(work, "Stopped capture")
        node, snapshot, history = self.journal(conclusion, captured)
        journal = self.root / "journal.json"
        good = deepcopy(history)
        for missing in ("claim", "stop", "receipt", "guard"):
            with self.subTest(missing=missing):
                history.clear()
                history.update(deepcopy(good))
                if missing == "claim":
                    history["claim"]["bytes"] = list(b'{"conclusion":"Changes: check.sh"}')
                elif missing == "guard":
                    bad = conclusion.replace("guard=403", "guard=200")
                    history["claim"]["bytes"] = list(json.dumps({"conclusion": bad}).encode())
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
        with self.assertRaisesRegex(QualificationError, "Git merge-base|Git show|parent chain"):
            harness["verify_publication"](self.root, self.fixture, self.recorded(conclusion, captured))

    def test_pre_stop_capture_or_extra_commit_refuses(self):
        work = self.root / "seed"
        (work / "check.sh").write_bytes(agent.TEST)
        red = commit(work, agent.RED_MESSAGE)
        (work / "value.txt").write_text("green\n")
        (work / "capture.txt").write_text(self.fixture["repository_id"] + "\n")
        green = commit(work, agent.GREEN_MESSAGE)
        (work / "extra.txt").write_text("extra\n")
        captured = commit(work, "Stopped capture")
        self.publish(work)
        conclusion = (f"Qualification {self.fixture['repository_id']} "
                      f"red=200/{red}/1 green=200/{green}/0 retry=200/{green} guard=403")
        with self.assertRaisesRegex(QualificationError, "before stop"):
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
        conclusion = (f"Qualification {self.fixture['repository_id']} "
                      f"red=200/{red}/1 green=200/{green}/0 retry=200/{green} guard=403")
        with self.assertRaisesRegex(QualificationError, "wrong exit status"):
            harness["verify_publication"](self.root, self.fixture, self.recorded(conclusion, captured))

    def test_binary_metadata_revision_and_run_configuration_checks(self):
        revision = "dd5d22332c9162c016e3d2db7acbc3d893f075ae"
        worker = self.root / "aq-worker"
        aq_git = self.root / "aq-git"
        worker.write_text(f"#!/bin/sh\necho 'aq-worker 0.5.1+{revision}'\n")
        aq_git.write_text("#!/bin/sh\necho 'aq-git 0.2.0'\n")
        worker.chmod(0o700)
        aq_git.chmod(0o700)
        meta = harness["collect_binary_metadata"](worker, aq_git, explicit_revision=revision)
        self.assertEqual(meta["worker"]["revision"], revision)
        self.assertEqual(meta["worker_sha256"], hashlib.sha256(worker.read_bytes()).hexdigest())
        with self.assertRaisesRegex(QualificationError, "disagrees"):
            harness["collect_binary_metadata"](worker, aq_git, explicit_revision="deadbeef")

        # Configuration checks distinguish managed vs worktree and scope node_git inside root.
        node_id = str(uuid.uuid4())
        worker_cfg = self.root / "worker.toml"
        worker_cfg.write_text(f'server_url = "http://127.0.0.1:32849"\nnode_id = "{node_id}"\n')
        worker_cfg.chmod(0o600)
        for name in ("adapter.json", "inventory.json", "composite.json"):
            p = self.root / name
            p.write_text("{}\n")
            p.chmod(0o600)
        sock_path = self.root / "podman.sock"
        srv = socket.socket(socket.AF_UNIX, socket.SOCK_STREAM)
        srv.bind(str(sock_path))
        self.addCleanup(srv.close)

        native_base = {
            "adapter_manifest": str(self.root / "adapter.json"),
            "inventory_definition": str(self.root / "inventory.json"),
            "executor": {
                "kind": harness["PROFILE"],
                "composite_definition": str(self.root / "composite.json"),
                "settings": {"host": {"docker_local": {}, "template": "sha256:" + "a" * 64}},
            },
        }
        native_cfg = self.root / "native.json"
        native_cfg.write_text(json.dumps(native_base))
        native_cfg.chmod(0o600)
        args = types.SimpleNamespace(
            worker_config=worker_cfg, native_config=native_cfg,
            sandbox_socket=sock_path, git=Path(shutil.which("git")),
            publication_path="managed",
        )
        got_node, got_native = harness["run_configuration"](self.root, args)
        self.assertEqual(got_node, node_id)
        self.assertNotIn("node_git", got_native)

        args.publication_path = "worktree"
        with self.assertRaisesRegex(QualificationError, "node_git"):
            harness["run_configuration"](self.root, args)

        native_wt = deepcopy(native_base)
        native_wt["node_git"] = {"repositories": "/outside/node-git", "git": "/usr/bin/git"}
        native_cfg.write_text(json.dumps(native_wt))
        _, got_wt = harness["run_configuration"](self.root, args)
        self.assertEqual(got_wt["node_git"]["repositories"], str(self.root / "node-git"))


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
