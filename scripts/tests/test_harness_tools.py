import contextlib
import copy
import hashlib
import importlib.util
import io
import json
from pathlib import Path
import re
import shlex
import shutil
import subprocess
import sys
import tarfile
import tempfile
import unittest

ROOT = Path(__file__).resolve().parents[2]


def load(name):
    spec = importlib.util.spec_from_file_location(name, ROOT / 'scripts' / f'{name}.py')
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


class HarnessTools(unittest.TestCase):
    def test_restore_verified_bundle_and_refuse_corruption_or_holds(self):
        spec = importlib.util.spec_from_file_location(
            'restore', ROOT / 'packaging/worker/restore-harness.py')
        restore = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(restore)
        payload = b'#!/bin/sh\necho "$AGY_CLI_DISABLE_AUTO_UPDATE"\n'
        archive = io.BytesIO()
        with tarfile.open(fileobj=archive, mode='w:gz') as package:
            member = tarfile.TarInfo('agy')
            member.size = len(payload)
            package.addfile(member, io.BytesIO(payload))
        contents = archive.getvalue()
        harness = {'name': 'antigravity', 'cli_version': 'fixture', 'bundle': {
            'member': 'agy', 'archive_sha256': hashlib.sha256(contents).hexdigest(),
            'binary_sha256': hashlib.sha256(payload).hexdigest()}}
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            target = restore.restore(root, harness, io.BytesIO(contents))
            self.assertTrue(all(path.stat().st_mode & 0o222 == 0
                                for path in [target, *target.rglob('*')]))
            output = subprocess.check_output([target / 'bin/agy'], env={}, text=True)
            self.assertEqual(output.strip(), 'true')
            binary = target / 'bin/agy.payload'
            binary.chmod(0o755)
            binary.write_bytes(b'damaged executable')
            restore.restore(root, harness, io.BytesIO(contents))
            self.assertEqual(binary.read_bytes(), payload)
            self.assertEqual(binary.stat().st_mode & 0o777, 0o555)
            hold = root / '.holds' / target.name / 'attempt'
            hold.parent.mkdir(parents=True)
            hold.touch()
            with self.assertRaisesRegex(ValueError, 'held by an attempt'):
                restore.restore(root, harness, io.BytesIO(contents))
            hold.unlink()
            with self.assertRaisesRegex(ValueError, 'archive checksum mismatch'):
                restore.restore(root, harness, io.BytesIO(b'corrupted'))
            self.assertEqual(binary.read_bytes(), payload)
            restore.remove_bundle(target)

    def test_worker_image_expected_versions_use_catalog_offline(self):
        workflow = (ROOT / '.github/workflows/worker-image.yml').read_text()
        lookups = re.findall(r'^\s+(expected\w*)=\$\((.*)\)$', workflow, re.MULTILINE)
        expected_harnesses = {'expected': 'opencode', 'expected_agy': 'antigravity',
                              'expected_opencode': 'opencode'}
        self.assertCountEqual([name for name, _ in lookups], expected_harnesses)
        catalog = json.loads((ROOT / 'crates/aq-harness-catalog/harness-catalog.json').read_text())
        versions = {h['name']: h['cli_version'] for h in catalog['harnesses']}
        for name, command in lookups:
            with self.subTest(lookup=name):
                result = subprocess.run(['bash', '-o', 'pipefail', '-c', command], cwd=ROOT,
                                        text=True, capture_output=True)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(result.stdout.strip(), versions[expected_harnesses[name]])

    def test_worker_image_paths_include_harness_stage_inputs(self):
        workflow = (ROOT / '.github/workflows/worker-image.yml').read_text()
        paths = workflow.split('    paths:\n', 1)[1].split('  workflow_dispatch:', 1)[0]
        paths = {line.strip()[2:] for line in paths.splitlines() if line.strip().startswith('- ')}
        dockerfile = (ROOT / 'packaging/worker/Dockerfile').read_text()
        stage = dockerfile.split(' AS harnesses\n', 1)[1].split('\nFROM ', 1)[0]
        inputs = re.findall(r'^COPY (\S+) ', stage, re.MULTILINE)
        self.assertTrue(inputs)
        self.assertTrue(set(inputs) <= paths, f'missing PR paths: {set(inputs) - paths}')

    def test_worker_harness_stage_materializes_catalog_pins_offline(self):
        dockerfile = (ROOT / 'packaging/worker/Dockerfile').read_text()
        stage = dockerfile.split(' AS harnesses\n', 1)[1].split('\nFROM ', 1)[0]
        instructions = stage.replace('\\\n', '').splitlines()
        harnesses = re.findall(r'python3 /inputs/install-harness.py /inputs/pins.json (\S+)', stage)
        self.assertTrue(harnesses, 'test must cover the worker harness installs')
        with tempfile.TemporaryDirectory() as tmp:
            inputs = Path(tmp) / 'inputs'
            for instruction in instructions:
                if instruction.startswith('COPY '):
                    _, source, destination = shlex.split(instruction)
                    destination = Path(tmp) / destination.lstrip('/')
                    destination.parent.mkdir(parents=True, exist_ok=True)
                    shutil.copyfile(ROOT / source, destination)
                elif instruction.startswith('RUN ') and 'install-harness.py' in instruction:
                    break  # Pins must be complete before the first download.
                elif instruction.startswith('RUN ') and 'catalog_pins.py' in instruction:
                    subprocess.run(instruction[4:].replace('/inputs/', str(inputs) + '/'),
                                   shell=True, check=True)
            pins = json.loads((inputs / 'pins.json').read_text())['inputs']
            catalog = json.loads((ROOT / 'crates/aq-harness-catalog/harness-catalog.json').read_text())
            for name in harnesses:
                with self.subTest(harness=name):
                    harness = next(h for h in catalog['harnesses'] if h['name'] == name)
                    bundle = harness['bundle']
                    self.assertEqual(pins[name], dict(
                        version=harness['cli_version'], url=bundle['url'],
                        archive_member=bundle['member'], archive_sha256=bundle['archive_sha256'],
                        sha256=bundle['binary_sha256']))

    def test_recorded_listing_and_pasteable_pins_without_mutation(self):
        check = load('harness-release-check')
        catalog = json.loads(check.CATALOG.read_text())
        listing = json.loads((Path(__file__).parent / 'fixtures/harness-releases.json').read_text())
        # Force an outdated local pin. No network, while exercising the real archive hashing.
        catalog['harnesses'][1]['cli_version'] = '0.1.0'
        for harness in catalog['harnesses']:
            if harness['name'] not in ('codex', 'antigravity'):
                harness['cli_version'] = check.latest(harness['release_feed'], listing[harness['name']])[0]
        original = copy.deepcopy(catalog)
        payload = b'fixture executable\n'
        packed = io.BytesIO()
        with tarfile.open(fileobj=packed, mode='w:gz') as tar:
            member = tarfile.TarInfo(catalog['harnesses'][1]['bundle']['member'])
            member.size = len(payload)
            tar.addfile(member, io.BytesIO(payload))
        output = io.StringIO()
        with contextlib.redirect_stdout(output):
            updates = check.check(catalog, listing, lambda _: io.BytesIO(packed.getvalue()))
        self.assertEqual(catalog, original)
        self.assertEqual(len(updates), 1)
        self.assertEqual(updates[0][1], check.latest(catalog['harnesses'][1]['release_feed'], listing['codex'])[0])
        self.assertEqual(updates[0][2]['binary_sha256'], hashlib.sha256(payload).hexdigest())
        self.assertEqual(updates[0][2]['archive_sha256'], hashlib.sha256(packed.getvalue()).hexdigest())
        self.assertEqual(updates[0][2]['installed_size_bytes'], len(payload))
        self.assertIn('latest=unavailable', output.getvalue())
        self.assertIn('archive_sha256', output.getvalue())

    def test_default_cli_is_read_only(self):
        check = load('harness-release-check')
        with tempfile.TemporaryDirectory() as tmp:
            catalog = Path(tmp) / 'catalog.json'
            data = json.loads(check.CATALOG.read_text())
            listing = json.loads((Path(__file__).parent / 'fixtures/harness-releases.json').read_text())
            for harness in data['harnesses']:
                if feed := harness.get('release_feed'):
                    harness['cli_version'] = check.latest(feed, listing[harness['name']])[0]
            catalog.write_text(json.dumps(data))
            before = catalog.read_bytes()
            subprocess.run([sys.executable, '-B', str(ROOT / 'scripts/harness-release-check.py'),
                            '--catalog', str(catalog), '--recorded-listing',
                            str(Path(__file__).parent / 'fixtures/harness-releases.json')], check=True)
            self.assertEqual(catalog.read_bytes(), before)

    def test_write_flag_is_explicit_and_updates_only_pins(self):
        check = load('harness-release-check')
        with tempfile.TemporaryDirectory() as tmp:
            tmp = Path(tmp)
            package = tmp / 'release.tar.gz'
            with tarfile.open(package, 'w:gz') as tar:
                entry = tarfile.TarInfo('codex')
                entry.size = 3
                tar.addfile(entry, io.BytesIO(b'cli'))
            catalog = tmp / 'catalog.json'
            data = {'harnesses': [{'name': 'codex', 'cli_version': '0.1.0',
                'bundle': {'member': 'codex', 'platform': 'linux/amd64'},
                'release_feed': {'kind': 'github', 'tag_prefix': 'v', 'asset': 'cli'}}]}
            catalog.write_text(json.dumps(data))
            listing = tmp / 'listing.json'
            listing.write_text(json.dumps({'codex': [{'tag_name': 'v0.2.0',
                'assets': [{'name': 'cli', 'browser_download_url': package.as_uri()}]}]}))
            command = [sys.executable, '-B', str(ROOT / 'scripts/harness-release-check.py'),
                       '--catalog', str(catalog), '--recorded-listing', str(listing)]
            subprocess.run(command, check=True, stdout=subprocess.DEVNULL)
            self.assertEqual(json.loads(catalog.read_text()), data)
            subprocess.run(command + ['--write'], check=True, stdout=subprocess.DEVNULL)
            actual = json.loads(catalog.read_text())['harnesses'][0]
            self.assertEqual(actual['cli_version'], '0.2.0')
            self.assertEqual(actual['bundle']['installed_size_bytes'], 3)
            self.assertEqual(actual['bundle']['member'], 'codex')
            self.assertEqual(actual['bundle']['platform'], 'linux/amd64')
            self.assertEqual(actual['release_feed'], data['harnesses'][0]['release_feed'])

    def test_packaging_materializes_only_catalog_versions_and_binary_pin(self):
        import runpy
        resolve = runpy.run_path(str(ROOT / 'packaging/sandbox/catalog_pins.py'))['resolve']
        catalog = json.loads((ROOT / 'crates/aq-harness-catalog/harness-catalog.json').read_text())
        codex = next(h for h in catalog['harnesses'] if h['name'] == 'codex')
        codex['cli_version'] = '9.10.11'
        codex['bundle']['binary_sha256'] = 'b' * 64
        codex['bundle']['installed_size_bytes'] = 123
        for name in ['sandbox', 'native-runtime']:
            raw = json.loads((ROOT / f'packaging/{name}/pins.json').read_text())
            original = copy.deepcopy(raw)
            resolved = resolve(raw, catalog)['inputs']
            self.assertEqual(resolved['codex']['version'], codex['cli_version'])
            self.assertEqual(resolved['codex']['sha256'], codex['bundle']['binary_sha256'])
            if name == 'native-runtime':
                self.assertEqual(resolved['codex']['bytes'], 123)
                self.assertEqual(resolved['codex-code-mode-host']['version'], codex['cli_version'])
            self.assertEqual(raw, original)

    def test_service_template_validation_uses_catalog_versions(self):
        import types
        spec = importlib.util.spec_from_file_location('prepare', ROOT / 'packaging/service/prepare-worker-install.py')
        module = importlib.util.module_from_spec(spec)
        spec.loader.exec_module(module)
        catalog = json.loads((ROOT / 'crates/aq-harness-catalog/harness-catalog.json').read_text())
        versions = {h['name']: h['cli_version'] for h in catalog['harnesses']}
        digest = 'sha256:' + 'a' * 64
        entry = dict(name='tools', version='2', image_digest=digest, harness_versions=versions)
        native = {'executor': {'settings': {'host': {'docker_local': {
            'templates': [{'digest': 'sha256:' + 'b' * 64}]}}}}}
        with tempfile.TemporaryDirectory() as tmp:
            allowlist = Path(tmp) / 'allowlist.json'
            allowlist.write_text(json.dumps({'schema_version': 1, 'entries': [entry]}))
            args = types.SimpleNamespace(template='tools@2', template_allowlist=allowlist,
                                         template_image='127.0.0.1:5000/aq/tools@' + digest)
            selected, _ = module.replacement_template(args, native)
            self.assertEqual(selected['digest'], digest)
            versions['opencode'] = '0.0.0'
            allowlist.write_text(json.dumps({'schema_version': 1, 'entries': [entry]}))
            with self.assertRaisesRegex(ValueError, 'does not carry opencode'):
                module.replacement_template(args, native)

    def test_vendor_is_complete_and_refuses_overwrite(self):
        tool = load('vendor-harness-catalog')
        source = ROOT / 'crates/aq-harness-catalog'
        with tempfile.TemporaryDirectory() as tmp:
            destination = Path(tmp) / 'vendor'
            tool.vendor(destination)
            for path in source.rglob('*'):
                if path.is_file() and path.name != 'Cargo.lock' and 'target' not in path.parts:
                    self.assertEqual((destination / path.relative_to(source)).read_bytes(), path.read_bytes())
            with self.assertRaises(FileExistsError):
                tool.vendor(destination)
