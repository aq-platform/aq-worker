import hashlib
import importlib.util
import io
import json
import runpy
from pathlib import Path
import shutil
import subprocess
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


class NativeHarnessInstallation(unittest.TestCase):
    def setUp(self):
        spec = importlib.util.spec_from_file_location(
            'install_harness', ROOT / 'packaging/worker/install-harness.py')
        self.module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(self.module)
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.destination = Path(self.tmp.name) / 'bin/opencode'
        self.executable = b'native executable fixture'
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode='w:gz') as package:
            member = tarfile.TarInfo('package/bin/opencode')
            member.size = len(self.executable)
            package.addfile(member, io.BytesIO(self.executable))
        self.archive = archive.getvalue()
        self.pin = {
            'archive_member': member.name,
            'archive_sha256': hashlib.sha256(self.archive).hexdigest(),
            'sha256': hashlib.sha256(self.executable).hexdigest(),
        }

    def test_installs_verified_executable(self):
        self.module.install(self.pin, io.BytesIO(self.archive), self.destination)
        self.assertEqual(self.destination.read_bytes(), self.executable)
        self.assertEqual(self.destination.stat().st_mode & 0o777, 0o755)

    def test_archive_mismatch_refuses_installation(self):
        with self.assertRaisesRegex(ValueError, 'archive checksum mismatch'):
            self.module.install(self.pin, io.BytesIO(self.archive + b'corrupt'), self.destination)
        self.assertFalse(self.destination.exists())

    def test_executable_mismatch_refuses_installation(self):
        self.pin['sha256'] = '0' * 64
        with self.assertRaisesRegex(ValueError, 'executable checksum mismatch'):
            self.module.install(self.pin, io.BytesIO(self.archive), self.destination)
        self.assertFalse(self.destination.exists())


class SandboxPackaging(unittest.TestCase):
    @classmethod
    def setUpClass(cls):
        spec = importlib.util.spec_from_file_location('sandbox_package', ROOT / 'scripts/package-sandbox.py')
        cls.module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(cls.module)

    def setUp(self):
        self.tmp = tempfile.TemporaryDirectory()
        self.addCleanup(self.tmp.cleanup)
        self.root = Path(self.tmp.name)
        self.inputs = self.root / 'inputs'
        self.inputs.mkdir()
        self.pins = runpy.run_path(str(ROOT / 'packaging/sandbox/catalog_pins.py'))['resolve'](json.loads((ROOT / 'packaging/sandbox/pins.json').read_text()), json.loads((ROOT / 'crates/aq-harness-catalog/harness-catalog.json').read_text()))
        for name, pin in self.pins['inputs'].items():
            content = name.encode()
            (self.inputs / name).write_bytes(content)
            pin['sha256'] = hashlib.sha256(content).hexdigest()
        (self.inputs / 'credentials.json').write_text('private sentinel')
        repo = self.root / 'repo'
        repo.mkdir()
        for path in ['Cargo.toml', 'Cargo.lock', 'crates/aq-worker/Cargo.toml',
                     'crates/aq-session-host/Cargo.toml', 'crates/aq-agent-client/Cargo.toml']:
            target = repo / path
            target.parent.mkdir(parents=True, exist_ok=True)
            shutil.copyfile(ROOT / path, target)
        shutil.copytree(ROOT / 'crates/aq-harness-catalog', repo / 'crates/aq-harness-catalog')
        shutil.copytree(ROOT / 'packaging/sandbox', repo / 'packaging/sandbox')
        shutil.copytree(ROOT / 'packaging/tmux', repo / 'packaging/tmux')
        (repo / 'packaging/native-runtime').mkdir()
        shutil.copyfile(ROOT / 'packaging/native-runtime/pins.json', repo / 'packaging/native-runtime/pins.json')
        (repo / 'vendor').mkdir()
        (repo / 'vendor/public.txt').write_text('public dependency')
        (repo / 'protocol/aq-admission/src').mkdir(parents=True)
        (repo / 'protocol/aq-admission/src/lib.rs').write_text('// committed workspace member\n')
        (repo / 'protocol/unrelated-private.txt').write_text('private sentinel')
        subprocess.run(['git', 'init', '-q', str(repo)], check=True)
        subprocess.run(['git', 'add', '.'], cwd=repo, check=True)
        subprocess.run(['git', 'commit', '-qm', 'fixture'], cwd=repo, check=True)
        (repo / 'crates/private-untracked.txt').write_text('private sentinel')
        self.module.ROOT = repo
        self.revision = subprocess.check_output(['git', 'rev-parse', 'HEAD'], cwd=repo, text=True).strip()

    def package(self, destination, pins=None):
        return self.module.package(self.revision, self.inputs, destination, pins=pins or self.pins)

    def test_corrupt_input_refuses(self):
        (self.inputs / 'codex').write_bytes(b'corrupt')
        with self.assertRaisesRegex(ValueError, 'checksum mismatch: codex'):
            self.package(self.root / 'out')
        self.assertFalse((self.root / 'out').exists())

    def assert_pinned_input(self, name):
        output = self.root / 'out'
        self.package(output)
        sums = (output / 'runtime/SHA256SUMS').read_text().splitlines()
        self.assertIn(self.pins['inputs'][name]['sha256'] + '  ' + name, sums)
        self.assertEqual((output / 'runtime' / name).read_bytes(), name.encode())
        (self.inputs / name).write_bytes(b'corrupt')
        with self.assertRaisesRegex(ValueError, f'checksum mismatch: {name}'):
            self.package(self.root / 'corrupt')
        self.assertFalse((self.root / 'corrupt').exists())

    def test_claude_input_is_pinned_and_checked(self):
        self.assert_pinned_input('claude')

    def test_aqv2_input_is_pinned_and_checked(self):
        output = self.root / 'out'
        source = self.package(output)
        self.assertNotIn('agent_client_version', source)
        sums = (output / 'runtime/SHA256SUMS').read_text().splitlines()
        self.assertIn(self.pins['inputs']['aqv2']['sha256'] + '  aqv2', sums)
        self.assertEqual((output / 'runtime/aqv2').read_bytes(), b'aqv2')
        dockerfile = (output / 'runtime/Dockerfile').read_text()
        self.assertIn('install -o root -g root -m 0755 aqv2 /opt/aq/bin/aq ', dockerfile)
        self.assertNotIn('--bin aq-agent', dockerfile)
        (self.inputs / 'aqv2').write_bytes(b'corrupt')
        with self.assertRaisesRegex(ValueError, 'checksum mismatch: aqv2'):
            self.package(self.root / 'corrupt')
        self.assertFalse((self.root / 'corrupt').exists())

    def test_opencode_input_is_pinned_and_checked(self):
        self.assert_pinned_input('opencode')

    def test_antigravity_input_is_pinned_and_checked(self):
        self.assert_pinned_input('antigravity')
        dockerfile = (self.root / 'out/runtime/Dockerfile').read_text()
        self.assertIn('install -o root -g root -m 0755 antigravity /opt/aq/harnesses/antigravity/agy', dockerfile)
        self.assertIn('AGY_CLI_DISABLE_AUTO_UPDATE=true /opt/aq/bin/agy --version', dockerfile)

    def test_gemini_input_is_pinned_and_checked(self):
        self.assert_pinned_input('gemini.tgz')

    def test_os_context_builds_the_pinned_patched_tmux(self):
        output = self.root / 'out'
        self.package(output)
        patch = 'tmux-3.4-vs16-padding.patch'
        sums = (output / 'os/SHA256SUMS').read_text().splitlines()
        self.assertIn(self.pins['inputs']['tmux.tar.gz']['sha256'] + '  tmux.tar.gz', sums)
        self.assertIn(self.pins['patches'][patch]['sha256'] + '  ' + patch, sums)
        self.assertEqual((output / 'os/tmux.tar.gz').read_bytes(), b'tmux.tar.gz')
        self.assertEqual((output / 'os' / patch).read_bytes(),
                         (ROOT / self.pins['patches'][patch]['path']).read_bytes())
        self.assertFalse((output / 'runtime/tmux.tar.gz').exists())
        subprocess.run(['sha256sum', '--check', '--quiet', 'SHA256SUMS'], cwd=output / 'os', check=True)
        dockerfile = (output / 'os/Dockerfile').read_text()
        self.assertIn('patch -d /tmux -p1 --forward --fuzz=0 < ' + patch, dockerfile)
        self.assertIn('COPY --from=tmux-build /opt/tmux/bin/tmux /usr/local/bin/tmux', dockerfile)
        self.assertNotIn(' tmux bubblewrap', dockerfile)

    def test_changed_tmux_patch_refuses(self):
        self.pins['patches']['tmux-3.4-vs16-padding.patch']['sha256'] = '0' * 64
        with self.assertRaisesRegex(ValueError, 'patch checksum mismatch'):
            self.package(self.root / 'out')
        self.assertFalse((self.root / 'out').exists())
        del self.pins['patches']['tmux-3.4-vs16-padding.patch']
        with self.assertRaisesRegex(ValueError, 'source patch set'):
            self.package(self.root / 'unpatched')

    def test_symlink_input_refuses(self):
        (self.inputs / 'codex').unlink()
        (self.inputs / 'codex').symlink_to('aq-git')
        with self.assertRaisesRegex(ValueError, 'regular input'):
            self.package(self.root / 'out')

    def test_context_excludes_private_inputs_and_untracked_worktree(self):
        output = self.root / 'out'
        self.package(output)
        self.assertNotIn('credentials.json', [p.name for p in output.rglob('*')])
        with tarfile.open(output / 'runtime/worker-source.tar') as archive:
            names = archive.getnames()
        self.assertIn('Cargo.lock', names)
        embedded = {'packaging/sandbox/template_tool.py', 'packaging/sandbox/credential_scan.py',
                    'packaging/sandbox/boat_materialize.py', 'packaging/sandbox/template_contract.py',
                    'packaging/sandbox/environment_recipe.py', 'packaging/native-runtime/pins.json'}
        self.assertTrue(embedded <= set(names), 'runtime source must include embedded template tools')
        self.assertIn('protocol/aq-admission/src/lib.rs', names)
        self.assertNotIn('protocol/unrelated-private.txt', names)
        self.assertTrue(all(n.startswith(('crates/', 'vendor/', 'protocol/aq-admission/')) or n in
                            {'crates', 'vendor', 'Cargo.lock', 'Cargo.toml', 'packaging', 'packaging/sandbox',
                             'packaging/native-runtime',
                             'protocol', 'protocol/aq-admission'} | embedded for n in names))
        self.assertNotIn('crates/private-untracked.txt', names)
        self.assertFalse(any(n.startswith(('.aq/', '.git/', 'secrets/')) for n in names))

    def test_harness_bump_leaves_os_context_identical(self):
        before = self.root / 'before'
        after = self.root / 'after'
        self.package(before)
        self.pins['inputs']['codex']['version'] = '0.167.0'
        (self.inputs / 'codex').write_bytes(b'new harness')
        self.pins['inputs']['codex']['sha256'] = hashlib.sha256(b'new harness').hexdigest()
        self.package(after)
        def files(root):
            return {str(p.relative_to(root)): p.read_bytes() for p in root.rglob('*') if p.is_file()}
        self.assertEqual(files(before / 'os'), files(after / 'os'))
        self.assertNotEqual(files(before / 'runtime'), files(after / 'runtime'))

    def test_context_mtimes_follow_content(self):
        # BuildKit reuses a context file whose size and mtime are unchanged, so
        # equal bytes must give equal mtimes (reproducible contexts) and changed
        # bytes of the same size a different mtime (spec 0006 phase 6 proof).
        first, again, changed = self.root / 'first', self.root / 'again', self.root / 'changed'
        self.package(first)
        self.package(again)
        (self.inputs / 'codex').write_bytes(b'xodec')
        self.pins['inputs']['codex']['sha256'] = hashlib.sha256(b'xodec').hexdigest()
        self.package(changed)
        def meta(root):
            return {str(p.relative_to(root)): (p.stat().st_size, p.stat().st_mtime_ns)
                    for p in root.rglob('*') if p.is_file()}
        self.assertEqual(meta(first), meta(again))
        a, b = meta(first), meta(changed)
        self.assertEqual(a['runtime/codex'][0], b['runtime/codex'][0])
        self.assertNotEqual(a['runtime/codex'][1], b['runtime/codex'][1])
        self.assertNotEqual(a['runtime/SHA256SUMS'][1], b['runtime/SHA256SUMS'][1])
        self.assertEqual(a['runtime/Dockerfile'], b['runtime/Dockerfile'])
        expected = int(hashlib.sha256(b'xodec').hexdigest()[:8], 16) & 0x7FFFFFFF
        self.assertEqual(b['runtime/codex'][1], expected * 10**9)

    def test_floating_image_refuses(self):
        self.pins['base'] = 'debian:bookworm-slim'
        with self.assertRaisesRegex(ValueError, 'digest-pinned'):
            self.package(self.root / 'out')

    def test_existing_destination_refuses(self):
        output = self.root / 'out'
        output.mkdir()
        with self.assertRaisesRegex(ValueError, 'already exists'):
            self.package(output)


if __name__ == '__main__':
    unittest.main()
