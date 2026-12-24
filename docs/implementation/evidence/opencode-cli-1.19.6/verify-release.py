import hashlib, importlib.util, json, subprocess, tarfile
from pathlib import Path
root=Path('/aq/work')
scratch=Path('/tmp/opencode-recheck')
def module(name,path):
    spec=importlib.util.spec_from_file_location(name,root/path)
    obj=importlib.util.module_from_spec(spec)
    spec.loader.exec_module(obj)
    return obj
catalog=json.loads((root/'crates/aq-harness-catalog/harness-catalog.json').read_text())
harnesses={h['name']:h for h in catalog['harnesses']}
main=json.loads(Path('/aq/main/crates/aq-harness-catalog/harness-catalog.json').read_text())
for old in main['harnesses']:
    new=harnesses[old['name']]
    if old['name']!='opencode':
        assert old==new,old['name']
    else:
        before=json.loads(json.dumps(old))
        after=json.loads(json.dumps(new))
        for obj in (before,after):
            obj.pop('cli_version')
            for key in ['url','archive_sha256','binary_sha256','installed_size_bytes']:
                obj['bundle'].pop(key)
            for key in ['recipe','bundle_recipe']:
                obj[key].pop('digest')
        assert before==after
pin=harnesses['opencode']['bundle']
assert harnesses['opencode']['cli_version']=='1.19.6'
with (scratch/'opencode.tgz').open('rb') as archive:
    assert hashlib.file_digest(archive,'sha256').hexdigest()==pin['archive_sha256']
with tarfile.open(scratch/'opencode.tgz','r:gz') as tar:
    print('OpenCode archive members:',tar.getnames())
    binary=tar.getmember(pin['member'])
    assert binary.isfile() and binary.size==pin['installed_size_bytes']
    assert hashlib.file_digest(tar.extractfile(binary),'sha256').hexdigest()==pin['binary_sha256']
    assert set(tar.getnames())=={'package/bin/opencode','package/package.json'}
materializer=module('catalog_pins','packaging/sandbox/catalog_pins.py')
installer=module('install_harness','packaging/worker/install-harness.py')
pins=json.loads((root/'packaging/sandbox/pins.json').read_text())
resolved=materializer.resolve(pins,catalog)['inputs']['opencode']
with (scratch/'opencode.tgz').open('rb') as archive:
    installer.install(resolved,archive,scratch/'installed/opencode')
for args,name in [(['--version'],'version.txt'),(['--help'],'help.txt'),(['run','--help'],'run-help.txt')]:
    result=subprocess.run([str(scratch/'installed/opencode')]+args,stdout=subprocess.PIPE,stderr=subprocess.STDOUT,env={'HOME':str(scratch/'home'),'PATH':'/usr/local/bin:/usr/bin:/bin','OPENCODE_DISABLE_AUTOUPDATE':'1','OPENCODE_DISABLE_MODELS_FETCH':'1'})
    assert result.returncode==0,(args,result.stdout)
    (scratch/name).write_bytes(result.stdout)
    print('opencode '+' '.join(args)+': exit 0')
assert (scratch/'version.txt').read_text().strip()=='1.19.6'
help=(scratch/'run-help.txt').read_text()
for flag in ['--format','--pure','--model']:
    assert flag in help,flag
assert 'json' in help
print('Mapper flags: run --format json --pure --model verified')
native=materializer.resolve(json.loads((root/'packaging/native-runtime/pins.json').read_text()),catalog)
version=harnesses['codex']['cli_version']
with tarfile.open(scratch/'codex-companions.tgz','r:gz') as tar:
    package=json.load(tar.extractfile('package/package.json'))
    assert package['version']==version+'-linux-x64' and version=='0.180.0'
    for name in ['codex-code-mode-host','codex-path/rg','codex-resources/bwrap']:
        helper=native['inputs'][name]
        assert helper['version']==version
        path='package/vendor/'+helper['target']+'/'+helper.get('source_path',name)
        member=tar.getmember(path)
        assert member.isfile() and member.size==helper['bytes'],name
        digest=hashlib.file_digest(tar.extractfile(member),'sha256').hexdigest()
        assert digest==helper['sha256'],name
        print(f'{name}: {member.size} bytes, sha256={digest}, matches Codex {version}')
for path in Path('/aq/main/protocol/releases').iterdir():
    if path.is_file():
        assert path.read_bytes()==(root/'protocol/releases'/path.name).read_bytes(),path.name
print('All historical publications byte-identical to supplied main')
for name in ['aq-harness-catalog-0.1.6','aq-admission-0.3.11']:
    publication=root/'protocol/releases'/name
    manifest=json.loads(publication.with_suffix(publication.suffix+'.json').read_text())
    archive=root/'protocol/releases'/manifest['archive']
    assert hashlib.sha256(archive.read_bytes()).hexdigest()==manifest['sha256']
    with tarfile.open(archive,'r:gz') as tar:
        assert len(tar.getmembers())==len(manifest['files'])
        for relative,digest in manifest['files'].items():
            data=tar.extractfile(name+'/'+relative).read()
            assert hashlib.sha256(data).hexdigest()==digest
            assert (root/manifest['source_path']/relative).read_bytes()==data
            if name.startswith('aq-harness-catalog'):
                assert (Path('/tmp/aq-server-vendor')/name/relative).read_bytes()==data
    for path in [archive,root/'protocol/releases'/(name+'.json')]:
        data=path.read_bytes()
        print(f'{path.name}: {len(data)} bytes, sha256={hashlib.sha256(data).hexdigest()}')
print('Catalog metadata, verified installer, packaging materialization, helpers, manifests and standalone vendor: PASS')
