"""Offline event matrix for check.yml's push-only work selector."""

import copy
import importlib.util
import io
import json
import os
from pathlib import Path
import re
import tempfile
import unittest
from unittest.mock import patch

ROOT = Path(__file__).resolve().parents[2]
SPEC = importlib.util.spec_from_file_location("ci_policy", ROOT / "scripts/ci-push-policy.py")
POLICY = importlib.util.module_from_spec(SPEC)
SPEC.loader.exec_module(POLICY)
SHA = "a" * 40


class PushPolicyTests(unittest.TestCase):
    def setUp(self):
        self.event = {"repository": {"full_name": "example/worker", "default_branch": "main",
                                     "owner": {"login": "example"}}}
        self.pull = {"number": 162, "state": "open", "mergeable": True,
                     "head": {"ref": "topic", "sha": SHA,
                              "repo": {"full_name": "example/worker"}}}
        self.run = {"id": 123, "event": "pull_request", "head_sha": SHA,
                    "path": ".github/workflows/check.yml", "status": "in_progress",
                    "conclusion": None,
                    "pull_requests": [{"number": 162, "head": {"sha": SHA}}]}
        self.pulls = [self.pull]
        self.runs = [self.run]
        self.detail = self.pull
        self.calls = []

    def get(self, path, query=None):
        self.calls.append((path, query))
        if path == "pulls":
            self.assertEqual(query["head"], "example:topic")
            self.assertEqual(query["state"], "open")
            return self.pulls
        if path == "pulls/162":
            return self.detail
        self.assertEqual(path, "actions/workflows/check.yml/runs")
        self.assertEqual(query["event"], "pull_request")
        self.assertEqual(query["head_sha"], SHA)
        return {"workflow_runs": self.runs}

    def select(self, event="push", ref="refs/heads/topic", protected=False):
        return POLICY.select(event, self.event, ref, SHA, protected, self.get, lambda _: None)[0]

    def test_event_to_heavy_jobs_matrix(self):
        for event, ref in [("pull_request", "refs/pull/162/merge"),
                           ("workflow_dispatch", "refs/heads/topic"),
                           ("workflow_dispatch", "refs/tags/v1.2.3"),
                           ("push", "refs/heads/main"),
                           ("push", "refs/tags/v1.2.3"),
                           ("push", "refs/tags/any-tag")]:
            with self.subTest(event=event, ref=ref):
                self.assertTrue(self.select(event, ref))
        self.assertTrue(self.select(protected=True))
        self.assertEqual(self.calls, [])
        self.assertFalse(self.select())
        self.pulls = []
        self.assertTrue(self.select())  # branch-only push

    def test_pr_appears_between_push_lookups(self):
        self.pulls = []
        waits = []

        def wait(seconds):
            waits.append(seconds)
            self.pulls = [self.pull]

        result, reason = POLICY.select("push", self.event, "refs/heads/topic", SHA, False,
                                       self.get, wait)
        self.assertFalse(result)
        self.assertIn("integration run 123", reason)
        self.assertEqual(waits, [10])
        self.assertEqual([path for path, _ in self.calls].count("pulls"), 2)

    def test_recheck_revalidates_the_head_and_does_not_wait_again(self):
        self.runs = []
        waits = []

        def wait(seconds):
            waits.append(seconds)
            self.pull["head"]["sha"] = "b" * 40
            self.runs = [self.run]

        result, _ = POLICY.select("push", self.event, "refs/heads/topic", SHA, False,
                                  self.get, wait)
        self.assertTrue(result)
        self.assertEqual(waits, [10])

    def test_pr_open_synchronize_reopen_always_execute(self):
        for action in ("opened", "synchronize", "reopened"):
            with self.subTest(action=action):
                self.event["action"] = action
                self.assertTrue(self.select("pull_request", "refs/pull/162/merge"))
        self.assertEqual(self.calls, [])

    def test_fork_cannot_suppress_same_named_local_branch(self):
        self.pull["head"]["repo"]["full_name"] = "fork/worker"
        self.assertTrue(self.select())
        self.assertTrue(self.select("pull_request", "refs/pull/162/merge"))

    def test_updated_head_or_other_branch_cannot_suppress_push(self):
        for key, value in [("sha", "b" * 40), ("ref", "other")]:
            with self.subTest(key=key):
                original = self.pull["head"][key]
                self.pull["head"][key] = value
                self.assertTrue(self.select())
                self.pull["head"][key] = original

    def test_pr_close_update_conflict_or_unknown_mergeability_keeps_push(self):
        self.detail = copy.deepcopy(self.pull)
        for key, value in [("state", "closed"), ("mergeable", False), ("mergeable", None)]:
            with self.subTest(key=key, value=value):
                original = self.detail[key]
                self.detail[key] = value
                self.assertTrue(self.select())
                self.detail[key] = original
        self.detail["head"]["sha"] = "b" * 40
        self.assertTrue(self.select())

    def test_missing_failed_cancelled_or_unrelated_pr_run_keeps_push(self):
        self.runs = []
        self.assertTrue(self.select())  # event race, approval delay, missing run
        self.runs = [self.run]
        self.run["status"] = "completed"
        for conclusion in ("failure", "cancelled", "skipped", "timed_out", "action_required"):
            with self.subTest(conclusion=conclusion):
                self.run["conclusion"] = conclusion
                self.assertTrue(self.select())
        self.run.update(status="in_progress", conclusion=None)
        for key, value in [("pull_requests", []), ("head_sha", "b" * 40),
                           ("event", "push"), ("path", ".github/workflows/other.yml")]:
            with self.subTest(key=key):
                original = self.run[key]
                self.run[key] = value
                self.assertTrue(self.select())
                self.run[key] = original

    def test_queued_running_or_successful_pr_run_suppresses_push_only(self):
        for status, conclusion in [("queued", None), ("in_progress", None),
                                   ("completed", "success")]:
            with self.subTest(status=status):
                self.run.update(status=status, conclusion=conclusion)
                self.assertFalse(self.select())
                self.assertTrue(self.select("pull_request", "refs/pull/162/merge"))

    def test_installer_scope_requires_exact_merge_parents_and_only_known_edits(self):
        event = {"pull_request": {"base": {"sha": "base"}, "head": {"sha": "topic"}}}
        for diff, expected in [
            (b"M\0scripts/ms1-worker-deploy.py\0", True),
            (b"M\0scripts/ms1-worker-deploy.py\0M\0crates/worker.rs\0", False),
            (b"D\0scripts/ms1-worker-deploy.py\0", False),
            (b"", False),
        ]:
            with self.subTest(diff=diff), patch.object(POLICY.subprocess, "check_output",
                    side_effect=[b"merge base topic", diff]):
                self.assertEqual(POLICY.installer_only(event, "merge"), expected)
        with patch.object(POLICY.subprocess, "check_output", return_value=b"merge old topic"):
            self.assertFalse(POLICY.installer_only(event, "merge"))

    def test_api_errors_and_malformed_payloads_run_heavy(self):
        with tempfile.TemporaryDirectory() as directory:
            event = Path(directory) / "event.json"
            output = Path(directory) / "output"
            event.write_text(json.dumps(self.event))
            env = {"GITHUB_EVENT_PATH": str(event), "GITHUB_OUTPUT": str(output),
                   "GITHUB_EVENT_NAME": "push", "GITHUB_REF": "refs/heads/topic",
                   "GITHUB_SHA": SHA}
            for error in (OSError("unavailable"), KeyError("missing field"),
                          ValueError("bad JSON")):
                with self.subTest(error=type(error).__name__), patch.dict(os.environ, env), \
                        patch.object(POLICY, "select", side_effect=error), \
                        patch("sys.stdout", new_callable=io.StringIO):
                    output.write_text("")
                    POLICY.main()
                    self.assertEqual(output.read_text(), "run-heavy=true\nrun-rust=true\n")

    def test_workflow_wires_all_existing_gates_to_fail_open_selector(self):
        workflow = (ROOT / ".github/workflows/check.yml").read_text()
        self.assertIn("types: [opened, synchronize, reopened]", workflow)
        self.assertIn("  push:\n", workflow)
        self.assertIn("  workflow_dispatch:\n", workflow)
        jobs = dict(re.findall(r"^  ([\w-]+):\n(.*?)(?=^  [\w-]+:|\Z)",
                               workflow.split("jobs:\n", 1)[1], re.M | re.S))
        for job, name in [("packaging", "worker installer"),
                          ("lint", "fmt, clippy and contracts"), ("test", "tests")]:
            with self.subTest(job=job):
                suffix = ("${{ github.event_name == 'push' && github.ref_type == 'branch' "
                          "&& !github.ref_protected && github.ref_name != github.event.repository.default_branch "
                          "&& ' (branch push)' || '' }}")
                self.assertIn(f"    name: {name}{suffix}\n", jobs[job])
                self.assertIn("    needs: ci-policy\n", jobs[job])
                output = "run-heavy" if job == "packaging" else "run-rust"
                self.assertIn("if: ${{ always() && !cancelled() && (needs.ci-policy.result != 'success' || needs.ci-policy.outputs.run-heavy != 'false') }}".replace('run-heavy', output), jobs[job])
                # Checkout defaults must continue to select the PR merge ref.
                self.assertNotRegex(jobs[job], re.compile(r"^\s+ref:", re.M))
        self.assertIn("run: python3 scripts/ci-push-policy.py", jobs["ci-policy"])
        self.assertIn("test_ci_push_policy.py", jobs["lint"])


if __name__ == "__main__":
    unittest.main()
