"""Small real Cargo/Git fixtures for CI and Git-free sandbox budget checks."""

import importlib.util
import contextlib
import io
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest
from unittest.mock import patch

SCRIPT = Path(__file__).resolve().parents[1] / 'build-budget.py'


class BuildBudgetTests(unittest.TestCase):
    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory(prefix='build-budget-test-')
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name) / 'work'
        self.root.mkdir()
        self.env = dict(os.environ, CARGO_TARGET_DIR=str(Path(self.tmp.name) / 'target'),
                        GIT_CONFIG_NOSYSTEM='1', GIT_CONFIG_GLOBAL=os.devnull,
                        GIT_AUTHOR_NAME='Budget fixture', GIT_AUTHOR_EMAIL='budget@example.invalid',
                        GIT_COMMITTER_NAME='Budget fixture', GIT_COMMITTER_EMAIL='budget@example.invalid',
                        GIT_AUTHOR_DATE='2026-01-01T00:00:00Z', GIT_COMMITTER_DATE='2026-01-01T00:00:00Z')
        (self.root / 'scripts').mkdir()
        shutil.copyfile(SCRIPT, self.root / 'scripts/build-budget.py')
        (self.root / 'src').mkdir()
        (self.root / 'tests').mkdir()
        (self.root / 'Cargo.toml').write_text(
            '[package]\nname = "fixture"\nversion = "0.1.0"\nedition = "2021"\n')
        self.lines(8)
        self.budget()
        (self.root / 'tests/one.rs').write_text('// integration target\n')
        self.git('init', '-q')
        self.git('add', '.')
        self.git('commit', '-qm', 'baseline fixture')
        self.commit = self.git('rev-parse', 'HEAD').stdout.strip()
        self.git('update-ref', 'refs/remotes/origin/main', self.commit)
        self.base_dir = Path(self.tmp.name) / 'verified-base'
        shutil.copytree(self.root, self.base_dir, ignore=shutil.ignore_patterns('.git'))

    def git(self, *args):
        return subprocess.run(['git', *args], cwd=self.root, env=self.env,
                              text=True, capture_output=True, check=True)

    def lines(self, count):
        (self.root / 'src/lib.rs').write_text('// source line\n' * count)

    def budget(self, tests=3, ratchet=12):
        (self.root / 'build-budget.toml').write_text(
            f'[test_binaries]\nmax = {tests}\n[lib_lines]\ntarget = 10\n'
            f'[lib_lines.ratchet]\nfixture = {ratchet}\n')

    def run_budget(self, *args, ci=False):
        env = self.env.copy()
        if ci:
            env['GITHUB_ACTIONS'] = 'true'
        else:
            env.pop('GITHUB_ACTIONS', None)
        result = subprocess.run([sys.executable, 'scripts/build-budget.py', *args],
                                cwd=self.root, env=env, text=True, capture_output=True)
        return result.returncode, result.stdout + result.stderr

    def assert_parity(self, expected, message):
        for args, ci, identity in [
            ((), True, f'Git origin/main ({self.commit})'),
            (('--base', 'origin/main'), True, f'Git origin/main ({self.commit})'),
            (('--base', self.commit), False, f'Git {self.commit} ({self.commit})'),
            (('--base-dir', str(self.base_dir)), False, f'checkout {self.base_dir}'),
        ]:
            with self.subTest(args=args):
                code, output = self.run_budget(*args, ci=ci)
                self.assertEqual(code, expected, output)
                self.assertIn(identity, output)
                self.assertIn('full comparison', output)
                self.assertIn(message, output)

    def test_unchanged_and_shrinking_sources_pass_both_entry_points(self):
        self.assert_parity(0, 'fixture lib 8 lines (limit 8, ceiling 12')
        self.lines(7)
        self.assert_parity(0, 'fixture lib 7 lines (limit 8, ceiling 12')

    def test_growth_below_ceiling_fails_both_entry_points(self):
        self.lines(9)
        self.assert_parity(1, 'fixture lib is 9 lines, more than 8')
        code, output = self.run_budget('--ceilings-only')
        self.assertEqual(code, 0, output)
        self.assertIn('static ceilings only (no baseline or ratchet comparison)', output)
        self.assertIn('OK (ceilings only', output)

    def test_test_binary_ratchet_and_approved_increases(self):
        (self.root / 'tests/two.rs').write_text('// second integration target\n')
        self.assert_parity(1, '2 integration test binaries, more than 1')
        self.lines(13)
        self.budget(tests=4, ratchet=13)
        self.assert_parity(0, 'fixture lib 13 lines (limit 13, ceiling 13')
        self.lines(14)
        self.assert_parity(1, 'fixture lib is 14 lines, more than 13')

    def test_static_ceilings_still_enforced(self):
        self.lines(13)
        code, output = self.run_budget('--ceilings-only')
        self.assertEqual(code, 1, output)
        self.assertIn('fixture lib is 13 lines, more than 12', output)
        self.lines(8)
        self.budget(tests=0)
        code, output = self.run_budget('--ceilings-only')
        self.assertEqual(code, 1, output)
        self.assertIn('1 integration test binaries, more than 0', output)

    def test_non_ratcheted_library_target_still_enforced(self):
        self.lines(11)
        (self.root / 'build-budget.toml').write_text(
            '[test_binaries]\nmax = 3\n[lib_lines]\ntarget = 10\n')
        self.assert_parity(1, 'fixture lib is 11 lines, above the 10-line target')

    def test_unbuilt_integration_targets_still_fail(self):
        with (self.root / 'Cargo.toml').open('a') as manifest:
            manifest.write('autotests = false\n')
        self.assert_parity(1, 'tests/one.rs is not a test target')
        code, output = self.run_budget('--ceilings-only')
        self.assertEqual(code, 1, output)
        self.assertIn('tests/one.rs is not a test target', output)

    def test_missing_git_baseline_fails_without_success_message(self):
        self.git('update-ref', '-d', 'refs/remotes/origin/main')
        for args, name in [((), 'origin/main'), (('--base', 'refs/missing'), 'refs/missing')]:
            code, output = self.run_budget(*args)
            self.assertEqual(code, 1, output)
            self.assertIn(name, output)
            self.assertIn('git fetch origin main', output)
            self.assertIn('--base-dir /aq/main', output)
            self.assertNotIn('build-budget: OK', output)

    def test_missing_or_invalid_checkout_baseline_fails(self):
        for filename in ['build-budget.toml', 'Cargo.toml']:
            with self.subTest(filename=filename):
                path = self.base_dir / filename
                saved = path.read_text()
                path.unlink()
                code, output = self.run_budget('--base-dir', str(self.base_dir))
                self.assertEqual(code, 1, output)
                self.assertIn(str(self.base_dir), output)
                self.assertIn(filename, output)
                self.assertNotIn('build-budget: OK', output)
                path.write_text(saved)
        (self.base_dir / 'build-budget.toml').write_text('[invalid')
        code, output = self.run_budget('--base-dir', str(self.base_dir))
        self.assertEqual(code, 1, output)
        self.assertIn('cannot read baseline checkout', output)

    def test_permission_error_identifies_baseline(self):
        # Root can read chmod(000) files; inject the operating system error.
        spec = importlib.util.spec_from_file_location('build_budget', SCRIPT)
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        output = io.StringIO()
        with patch.object(module, 'checkout_state', side_effect=PermissionError('unreadable budget')):
            with patch.object(sys, 'argv', [str(SCRIPT), '--base-dir', str(self.base_dir)]):
                with contextlib.redirect_stderr(output):
                    self.assertEqual(module.main(), 1)
        self.assertIn(str(self.base_dir), output.getvalue())
        self.assertIn('unreadable budget', output.getvalue())
        self.assertNotIn('build-budget: OK', output.getvalue())

    def test_git_free_sandbox_and_explicit_scope(self):
        shutil.rmtree(self.root / '.git')
        before = {p.relative_to(self.base_dir): p.read_bytes()
                  for p in self.base_dir.rglob('*') if p.is_file()}
        code, output = self.run_budget('--base-dir', str(self.base_dir))
        self.assertEqual(code, 0, output)
        self.assertIn(str(self.base_dir), output)
        after = {p.relative_to(self.base_dir): p.read_bytes()
                 for p in self.base_dir.rglob('*') if p.is_file()}
        self.assertEqual(before, after, 'baseline checkout must remain unchanged')
        code, output = self.run_budget()
        self.assertEqual(code, 1, output)
        self.assertIn('origin/main', output)
        code, output = self.run_budget('--ceilings-only')
        self.assertEqual(code, 0, output)
        self.assertIn('ceilings only', output)
        code, output = self.run_budget('--ceilings-only', '--base-dir', str(self.base_dir))
        self.assertEqual(code, 2, output)


if __name__ == '__main__':
    unittest.main()
