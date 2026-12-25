#!/usr/bin/env python3
"""Checks of the elapsed-time assertion lint, then the lint over this tree."""
import importlib.util
import subprocess
import sys
import unittest
from pathlib import Path

SCRIPT = Path(__file__).parents[1] / "check-timing-assertions.py"
spec = importlib.util.spec_from_file_location("check_timing_assertions", SCRIPT)
lint = importlib.util.module_from_spec(spec)
spec.loader.exec_module(lint)


class TimingAssertionTests(unittest.TestCase):
    def test_refuses_an_upper_bound_on_elapsed_time(self):
        for source in [
            "assert!(started.elapsed() < Duration::from_secs(2));",
            "assert!(started.elapsed() <= LIMIT, \"slow\");",
            "assert!(started.elapsed().as_millis() < 3750);",
            "assert!(\n    started.elapsed() < std::time::Duration::from_millis(3750),\n    \"slow\"\n);",
            "assert!(Duration::from_secs(2) > started.elapsed());",
            "debug_assert!(ready && t.elapsed() < LIMIT);",
            "let waited = started.elapsed();\nassert!(waited < Duration::from_millis(500), \"{waited:?}\");",
            "let took = t.elapsed();\nassert!(LIMIT >= took);",
        ]:
            self.assertTrue(lint.findings(source), source)

    def test_reports_the_line_of_the_assert(self):
        self.assertEqual(lint.findings("fn a() {\n    let s = Instant::now();\n    assert!(s.elapsed() < L);\n}\n"), [3])

    def test_allows_wait_loops_and_other_uses(self):
        for source in [
            "if started.elapsed() < RUN_TIMEOUT { continue; }",
            "while started.elapsed() < RUN_TIMEOUT { step().await; }",
            "assert!(Instant::now() < deadline, \"timed out waiting for {what}\");",
            "assert_eq!(start.elapsed(), Duration::from_secs(4));",
            "assert!(started.elapsed() >= Duration::from_secs(4));",
            "// assert!(started.elapsed() < LIMIT);",
            "let waited = started.elapsed();\nassert!(count < 3, \"after {waited:?}\");",
            "let waited = started.elapsed();\nassert!(rows.iter().all(|row| row.len() > 2));",
            "let left = budget.saturating_sub(started.elapsed());\nassert!(left < budget);",
            "ensure!(recheck.elapsed() <= forge::FRESHNESS, \"recheck expired\");",
        ]:
            self.assertEqual(lint.findings(source), [], source)

    def test_this_tree_has_none(self):
        result = subprocess.run([sys.executable, str(SCRIPT)], capture_output=True, text=True)
        self.assertEqual(result.returncode, 0, result.stderr)


if __name__ == "__main__":
    unittest.main()
