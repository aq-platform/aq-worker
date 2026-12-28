#!/usr/bin/env python3
"""Describe installed bytes and require the pinned agent CLI."""
import hashlib
import json
import stat
from pathlib import Path
import sys


def artifact(root, name, version, relative):
    path = root / relative
    with path.open('rb') as stream:
        digest = hashlib.file_digest(stream, 'sha256').hexdigest()
    return {'name': name, 'version': version, 'path': '/opt/aq/' + relative,
            'sha256': digest, 'bytes': path.stat().st_size}


def manifest(root):
    pins = json.loads((root / 'pins.json').read_text())
    source = json.loads((root / 'source.json').read_text())
    inputs = pins['inputs']
    mode = stat.S_IMODE((root / 'bin/aq').stat().st_mode)
    if mode != 0o755 or (root / 'bin/aq').is_symlink():
        raise ValueError('bin/aq: expected a regular executable with mode 0755')
    aq = artifact(root, 'aq', inputs['aqv2']['version'], 'bin/aq')
    if aq['sha256'] != inputs['aqv2']['sha256']:
        raise ValueError('bin/aq: aqv2 pin mismatch')
    aq['mode'] = '0755'
    result = {
        'schema_version': 1,
        'platform': pins['platform'],
        'source': source,
        'runner': artifact(root, 'aq-worker', source['runner_version'], 'bin/aq-worker'),
        'session_host': artifact(root, 'aq-session-host', source['session_host_version'], 'bin/aq-session-host'),
        # The agent's CLI (aq-server aqv2, spec 0006 section 4); aq-agent is a
        # deprecated wrapper that execs it, kept for one template generation.
        'agent_client': aq,
        'agent_client_wrapper': artifact(root, 'aq-agent', inputs['aqv2']['version'], 'bin/aq-agent'),
        'aq_git': artifact(root, 'aq-git', inputs['aq-git']['version'], 'bin/aq-git'),
        'harnesses': [],
        'proxies': {'responses': 'in-process:aq-worker', 'gemini': 'in-process:aq-worker',
                    'aq_loopback': 'in-process:aq-worker'},
    }
    if pins.get('runtime_variant') == 'slim':
        result['runtime_variant'] = 'slim'
    else:
        result.update({
            'node': artifact(root, 'node', inputs['node.tar.xz']['version'], 'node/bin/node'),
            'harnesses': [artifact(root, 'codex', inputs['codex']['version'], 'harnesses/codex/codex'),
                          artifact(root, 'claude', inputs['claude']['version'], 'harnesses/claude/claude'),
                          artifact(root, 'opencode', inputs['opencode']['version'], 'harnesses/opencode/opencode'),
                          artifact(root, 'antigravity', inputs['antigravity']['version'], 'harnesses/antigravity/agy'),
                          # npm bundle run only by the bundle Node (/opt/aq/node).
                          artifact(root, 'gemini', inputs['gemini.tgz']['version'], 'harnesses/gemini/bundle/gemini.js')],
        })
    return result


if __name__ == '__main__':
    root = Path(sys.argv[1])
    (root / 'manifest.json').write_text(json.dumps(manifest(root), indent=2, sort_keys=True) + '\n')
