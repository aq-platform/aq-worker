# Headless Chromium for UI tasks

The opt-in project environment recipe
[`.aq/environments/playwright.md`](../../.aq/environments/playwright.md)
provides `node`, `playwright`, and `chromium`. It uses the existing project
environment admission and node readiness protocol; it does not change the
default sandbox or require a new route protocol.

To use it for a UI project, add this recipe to that project's
`.aq/environments/playwright.md`, build and admit it with the project's existing
environment workflow, and select the admitted **playwright** environment in the
task route. The recipe's `provides` labels describe its capabilities in the
build result. Route by the admitted environment identity/version, rather than
by a free-form task label. The worker must be built with
`project_environments`. Nodes pull the admitted digest from
`GET /v1/worker/environments`, then advertise readiness through
`POST /v1/worker/environments/ready`. Until a node holds that digest, the route
cannot run there. See [task environment operations](task-postgres.md) for the
shared admission/readiness lifecycle (the PostgreSQL service setup does not
apply to browsers).

The configured `base_template` must be an AQ Debian bookworm linux/amd64
template with the normal runner, agent, Git, tmux and runtime bundle. The recipe
installs Node **24.11.0** from its SHA-256-verified upstream archive and
`@playwright/test`, `playwright`, and `playwright-core` **1.64.1** under
`/opt/aq-browser`. Playwright's versioned browser manifest pins Chromium and
headless shell **156.0.8078.4 / revision 1248**, and FFmpeg **revision 1013**;
`playwright install --with-deps chromium`
downloads them **during image construction**, to
`/opt/aq-browser/browsers`, readable/executable by all sandbox users.
The same command installs Playwright's Debian dependencies, including GLib,
NSS/NSPR, ATK/AT-SPI, CUPS, DRM/GBM, X11 libraries, Pango/Cairo, ALSA and fonts.
System packages use the base image's configured Debian snapshot (the sandbox
OS currently pins `20261030T000000Z` in `packaging/sandbox/pins.json`). The
admitted OCI digest pins the resulting image bytes. Bump the recipe/admitted
version when updating Node, Playwright, browsers or the base snapshot.

Every project recipe declaring `playwright` now gets a mandatory builder check:
`npx --offline --prefix /opt/aq-browser playwright test` with a headless
`chromium` project. It renders local HTML, verifies the heading, and writes a
nonempty PNG in temporary storage. That BuildKit check uses `--network=none`
and an empty temporary npm cache. A missing package, browser or shared library
fails admission at `check`; a `playwright --version` check alone is insufficient.
Existing recipes declaring `playwright` must install it at the same paths or
adopt the shipped recipe before rebuilding. The builder smoke screenshot is
temporary and is not dashboard evidence. The ordinary image credential scan
still runs; this change adds no scan exceptions.

Run the following from a prepared UI checkout in the admitted environment:

```sh
export PLAYWRIGHT_BROWSERS_PATH=/opt/aq-browser/browsers
export npm_config_cache=/tmp/aq-ui-npm
npx --offline playwright test --project chromium
```

Set these variables explicitly in harness tool commands, because some harnesses
clear the image environment. The project's Playwright config must define a
`chromium` project with `headless: true`; import `@playwright/test` from the
project's prepared dependencies at **1.64.1**. Use the project's local CLI with
its local test imports; the builder's isolated probe uses the profile's CLI
and imports together. A different project Playwright
version can require a different browser revision. The profile preinstalls the
test runner and browsers, not arbitrary dashboard application dependencies:
prepare the project's locked dependencies and assets during its environment
build/warm workflow. Offline tests must serve the app on sandbox loopback and
use local assets or mocked external requests. No runtime `playwright install`
or npm fetch is needed for the browser capability itself.

For dashboard visual evidence, run the dashboard's existing server and tests
with this route, save `page.screenshot({ path: 'artifacts/dashboard.png',
fullPage: true })` in the authorized workspace, and retain that PNG using the
task's artifact workflow. Record the task, source revision, admitted image
digest, command, test result and screenshot path together.

## Qualification boundary for task 96236aff

This source workspace has no Docker or Podman executable, so the new image
cannot be built/scanned/admitted here and its BuildKit network isolation cannot
be exercised here. It also has no dashboard checkout. `aq task workspace
targets` lists only aq-server, not aq-dashboard: a run of dashboard task
30034cff is outside this attempt's workspace grants. Criterion 4 therefore
needs an authorized dashboard attempt after this builder change is released,
its recipe is admitted, and a worker advertises the resulting digest. No
dashboard screenshot artifact or deployed worker qualification is claimed.
