# Browser capability source evidence

Task: `96236aff-db72-4e46-8605-72cc2435aa95`. Baseline supplied by the runner:
`05b2ca9af3b95f723471131e47a7b1be6e66d89f`, read-only `/aq/main`.

Changes: an opt-in `.aq/environments/playwright.md` project environment,
mandatory Chromium test/screenshot admission check in `template_tool.py`,
regressions in the existing Python test modules, and the
[operator guide](../operations/task-browser.md). The check runs with BuildKit
`--network=none` and npm `--offline`. The environment uses the existing
`provides`/admitted-digest/readiness path for UI task routing. No deployed
environment, new routing API, worker release or dashboard result is claimed.

Checks run in this sandbox:

| Command | Outcome |
| --- | --- |
| `python3 -B -m unittest discover -s scripts/tests -p test_environment_recipe.py -v` | Exit 0; 35 tests, 34 passed, one skipped because `AQ_TEMPLATE_BINARY` was unset. |
| `python3 -B -m unittest discover -s scripts/tests -p test_template_tool.py -k playwright -v` | Exit 0; one passed. Covers unconditional browser check, network-disabled Dockerfile command and refusal on launch failure. |
| `python3 -B -m unittest discover -s scripts/tests -p test_template_tool.py -k postgres -v` | Exit 0; one passed. Existing PostgreSQL check unchanged. |
| `AQ_TEMPLATE_BINARY=/opt/aq/bin/aq-worker python3 -B -m unittest discover -s scripts/tests -p test_template_tool.py -v` | Exit 0; 30 passed. Source tool tests use the modified Python; the embedded-tool CLI test uses the preinstalled worker binary, not a newly built release. |
| `python3 scripts/build-budget.py --base-dir /aq/main` | Exit 0; full comparison against `/aq/main`, 105 integration binaries (limit 105), 66677 aq-worker library lines (limit 66677). |
| `npm_config_cache=/tmp/aq-npm-cache npm view @playwright/test@1.64.1 version` | Exit 0; returned `1.64.1`. |
| `npm_config_cache=/tmp/aq-npm-cache npm install --prefix /tmp/aq-browser --save-exact --no-audit --no-fund @playwright/test@1.64.1` | Exit 0; installed three packages outside the worktree. |
| `PLAYWRIGHT_BROWSERS_PATH=/tmp/aq-browser/browsers /tmp/aq-browser/node_modules/.bin/playwright install chromium` | Exit 0; downloaded Chromium/headless shell revision 1248 and FFmpeg revision 1013 outside the worktree. This is diagnostic setup, not evidence of a preinstalled worker image. |
| `aq task workspace targets` | Exit 0; only aq-server is available, no aq-dashboard workspace. |

The following exact command exercised the actual smoke script against the
temporary installation. It exited **1**, with one failed Chromium test:
`libglib-2.0.so.0` is absent from this current sandbox. The script reached
`npx --offline ... playwright test` and attempted the installed headless shell;
it did not produce a screenshot. This diagnostic run did not have BuildKit
network isolation or the recipe's system-library install.

```sh
python3 -B - <<'PY'
import importlib.util
import subprocess
s = importlib.util.spec_from_file_location('template_tool', 'packaging/sandbox/template_tool.py')
m = importlib.util.module_from_spec(s)
s.loader.exec_module(m)
command = m.PLAYWRIGHT_CHECK.replace('/opt/aq-browser', '/tmp/aq-browser')
result = subprocess.run(['sh', '-c', command], cwd='/tmp')
raise SystemExit(result.returncode)
PY
```

Unrun: OCI image construction, real BuildKit offline check, credential scan of
that image, admission/publication, deployed routing and a dashboard screenshot.
There is no Docker/Podman executable here, and this workspace does not contain
aq-dashboard or grant it as a workspace target. Criterion 4 requires an
authorized dashboard attempt after deployment/admission; no substitute
dashboard image has been fabricated. Source diffs against `/aq/main` were
read before completion. No commit, push or result-client submission was made.
