#!/usr/bin/env python3
"""Check the worker fixture with a supplied server checkout's actual Ready schema.

No server source is changed. Compile its schema, validator and schema unit tests
verbatim in a temporary crate, avoiding unrelated database/runtime dependencies.
The caller must separately establish that the checkout is the deployed revision.
"""
import argparse
import hashlib
import json
import os
import shutil
from pathlib import Path
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("server_checkout", type=Path)
args = parser.parse_args()
server = args.server_checkout.resolve()
source = server / "crates/aq-environments/src/worker.rs"
text = source.read_text()
start = text.index("#[derive(Deserialize)]\n#[serde(deny_unknown_fields)]\nstruct Ready")
end = text.index("async fn ready<", start)
schema = text[start:end]
tests = text[text.index("#[cfg(test)]\nmod tests {", end):]
root = Path(__file__).resolve().parents[1]
fixture = root / "crates/aq-worker/tests/fixtures/environments-ready.json"
print(f"Server schema: {source}:{text[:start].count(chr(10)) + 1}", flush=True)
print(f"Schema SHA256: {hashlib.sha256(schema.encode()).hexdigest()}", flush=True)
print(f"Worker fixture: {fixture}", flush=True)
with tempfile.TemporaryDirectory(prefix="aq-ready-contract-") as temp:
    crate = Path(temp)
    (crate / "src").mkdir()
    shutil.copyfile(server / "Cargo.lock", crate / "Cargo.lock")
    (crate / "Cargo.toml").write_text('''[package]
name = "aq-ready-server-contract"
version = "0.0.0"
edition = "2024"
[dependencies]
serde = { version = "1", features = ["derive"] }
serde_json = "1"
''')
    fixture_test = '''
#[test]
fn worker_request_fixture_passes_deployed_ready_schema_and_validator() {
    let body = include_str!(FIXTURE);
    let report: Ready = serde_json::from_str(body).unwrap();
    assert_eq!(valid_checks(&report.checks), Ok(()));
    assert_eq!(report.ready, vec![report.checks[0].digest.clone()]);
    assert_eq!(report.checks.len(), 3);
    assert_eq!(report.checks[0].state, CheckState::Pulled);
    assert_eq!(report.checks[1].state, CheckState::Absent);
    assert_eq!(report.checks[2].state, CheckState::Uncertain);
    assert_eq!(report.checks[2].error_category, Some(ErrorCategory::BackendFailure));
}
'''.replace("FIXTURE", json.dumps(str(fixture)))
    (crate / "src/lib.rs").write_text(
        "#![allow(dead_code)]\nuse serde::Deserialize;\n#[cfg(test)]\nuse serde_json::json;\n"
        + schema + tests + fixture_test)
    env = dict(os.environ)
    env["CARGO_TARGET_DIR"] = str(crate / "target")
    result = subprocess.run(
        ["cargo", "test", "--offline", "--manifest-path", str(crate / "Cargo.toml")],
        cwd=server, env=env, check=False)
    raise SystemExit(result.returncode)
