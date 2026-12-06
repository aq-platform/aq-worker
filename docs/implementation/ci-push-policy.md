# Push and pull request CI coverage

The `check` workflow keeps its three required names: `worker installer`,
`fmt, clippy and contracts`, and `tests`. Their existing steps, tool versions,
timeouts and quality gates remain; lint additionally tests the selector.
The small `select CI coverage` job decides whether a branch push needs those
three jobs. It does not publish checks for another revision or reuse a push
result as PR integration evidence.

## Event-to-checkout matrix

All checkouts retain the defaults of `actions/checkout`; no `ref` override is
introduced. “Run” below means all three existing jobs execute their full steps.

| Event / situation | Default checkout | Existing jobs |
| --- | --- | --- |
| Push to branch with no open PR | Pushed commit (`github.sha`) | Run |
| Push to default branch (`main`) | Pushed commit | Run, even with an open PR |
| Push to another protected branch | Pushed commit | Run |
| Push to any tag, including release tags | Tagged commit | Run; no tag filter was added |
| Push with open, mergeable, same-repository PR at this exact head, and a matching PR `check` run queued, running or successful | Pushed commit in selector only | Skip existing jobs on this push; PR run owns integration coverage |
| Push with stale/different head, conflicting/unknown PR mergeability, missing/failed/cancelled PR run, API error or incomplete lookup | Pushed commit | Run |
| PR `opened`, `synchronize`, `reopened` | `refs/pull/<number>/merge`, GitHub's synthetic merge commit | Run |
| Fork PR, including update/reopen | Base repository's PR merge ref, with read-only permissions | Run; no secrets or `pull_request_target` needed |
| Fork branch push | Fork's pushed commit, if Actions is enabled there | Run unless the fork independently satisfies the same local PR policy; a fork PR cannot suppress a same-named branch in this repository |
| Manual `workflow_dispatch`, branch or tag | Selected ref's commit | Run regardless of open PR |

The selector queries open PRs with the repository owner and branch, checks the
head repository, branch and exact SHA, then refreshes the PR's state and
mergeability. It requires an associated `pull_request` run of `check.yml` at
that same source head before suppressing the push jobs. Reads are bounded to
100 results; missing an entry causes extra coverage. Read permissions for PRs
and Actions are confined to the selector job. Existing jobs retain
`contents: read` and disabled persisted checkout credentials.

An early push may precede PR creation or scheduling: it runs normally. Opening
or reopening the PR schedules full integration checks even without another
push. Updates always schedule full PR checks. An unavailable API, rate limit,
unknown mergeability, approval delay without an eligible run, or failed
selector job keeps the push jobs. There is no cross-event cancellation group.

These reads are not transactional. A PR may close, advance or have its run
cancelled after selection. The push can then remain skipped; reopening or
updating schedules new integration checks, and manual dispatch provides an
unconditional branch check. Cancellation/failure of the PR run never grants a
successful integration result. A conflict prevents ordinary PR workflows;
the mergeability guard preserves push checks when that is known at selection.
This policy reduces duplicate work when coverage is established, but does not
promise to eliminate duplicates during event races.

## Inspected runs and merge rules

The retained [API evidence](ci-push-policy-evidence.json) was read on
2026-12-06. For PR #162:

| Property | Push 47666326953 | PR 47666331598 |
| --- | --- | --- |
| API source `head_sha` | `d4b440bf6ac164cc91695a874f0e617eb94697d9` | Same source head |
| Expected checkout commit | `d4b440bf6ac164cc91695a874f0e617eb94697d9` | `233503a267389f95c87c3e7d2566f5927c413b3e` (PR API merge commit) |
| Commit tree | `8484b47d29bc89bbb1dc12309341fce9cca5e57b` | Same tree |
| `check.yml` blob | `058946fc3a77932aa16d2cf2f0d018629bb70e64` | Same workflow blob |

The merge commit's parents are main
`aae470d4d18d374022f52e51b87cc5659cd96268` and the source head.
Thus identical API source heads do not mean identical checkout commits. Here
the commit API proves that the expected checkout commits have identical trees;
that is not an assumption applicable to other PRs. Job logs returned HTTP 403,
so the actual runner checkout SHA/tree could not be independently confirmed
from logs; the PR merge ref could also advance after a run is scheduled.

The active main ruleset `27756133` requires all three names from GitHub Actions
(integration ID 15368), with `strict_required_status_checks_policy: true`.
Its only rule is required status checks; it does not impose a merge method or
merge queue. The classic protection endpoint returned HTTP 401. Repository
metadata did not expose allowed merge-method settings, so squash/rebase/merge
availability remains unverified. No protection or merge setting is changed.
Skipped push checks are not evidence that a different merge tree passed:
PR checks still execute against GitHub's merge ref. Strict checks require an
up-to-date branch before merging; a branch-tip success must not be copied to
the merge ref. This change does not add merge-queue support.

## Measured runner cost

Use the sum of each completed job's `completed_at - started_at`, not workflow
elapsed time (jobs run concurrently). The earlier completed same-head pair,
push **47648529925** and PR **47648533954**, provides a full measurement:

| Job | Push seconds | PR seconds |
| --- | ---: | ---: |
| worker installer | 21 | 15 |
| fmt, clippy and contracts | 80 | 101 |
| tests | 335 | 406 |
| Total runner seconds | **436** | **522** |

Suppressing that push's three jobs would avoid **436 runner-seconds (7m16s)**,
or **45.5%** of the pair's 958 runner-seconds, before the new selector overhead.
This is a measured historical workload and a counterfactual saving, not an
observed saving from the new policy. It is not a wall-clock reduction and is
not extrapolated across the 19 same-head pairs in the task's 50-run sample.
For the newer pair, only completed jobs are counted: push installer 20s + lint
97s = 117s; PR installer 17s + lint 65s = 82s. Both test jobs were still running
at inspection, so no total or extrapolated test duration is claimed for them.

Reproduce the duration calculation from GitHub (network access required;
no token is included in these commands):

```sh
python3 - <<'PY'
import json
from datetime import datetime
from urllib.request import urlopen
base = 'https://api.github.com/repos/aq-platform/aq-worker'
for run in (47648529925, 47648533954, 47666326953, 47666331598):
    data = json.load(urlopen(f'{base}/actions/runs/{run}/jobs?per_page=100'))
    total = 0
    for job in data['jobs']:
        if job['completed_at'] is None:
            print(run, job['name'], 'incomplete; excluded')
            continue
        seconds = (datetime.fromisoformat(job['completed_at']) -
                   datetime.fromisoformat(job['started_at'])).total_seconds()
        total += seconds
        print(run, job['name'], seconds)
    print(run, 'completed runner-seconds', total)
PY
```

Tree/workflow comparisons are reproducible with GitHub's
`/repos/aq-platform/aq-worker/git/commits/<commit>` (`tree.sha`) and
`/repos/aq-platform/aq-worker/contents/.github/workflows/check.yml?ref=<commit>`
(`sha`) endpoints for both commits above. Inspect merge rules with
`/repos/aq-platform/aq-worker/rules/branches/main` and `/rulesets/27756133`.

## Local checks and remaining live verification

Run the offline event matrix and workflow wiring assertions with:

```sh
python3 -B -m unittest discover -s scripts/tests -p test_ci_push_policy.py -v
actionlint .github/workflows/check.yml
```

The tests cover events, repository/head identity, PR races, unavailable runs,
lookup failures and preserved required job names. Actionlint checks workflow
syntax and expressions. Neither executes GitHub's scheduler or branch rules.

Sandbox results: the policy command above passed 9 tests (exit 0), and
`python3 -B -m unittest discover -s scripts/tests -p test_build_budget.py -v`
passed 10 tests (exit 0). Actionlint v1.7.12, installed outside the worktree,
passed `/tmp/aq-actionlint/actionlint .github/workflows/check.yml` (exit 0).
After `export CARGO_TARGET_DIR=/tmp/aq-target`,
`python3 scripts/build-budget.py --base-dir /aq/main` passed (exit 0), printing
`full comparison with checkout /aq/main`: 105 integration test binaries
(limit 105), aq-worker library 67,938 lines (limit 67,938). The runner supplied
that read-only baseline as main revision
`aae470d4d18d374022f52e51b87cc5659cd96268`. No Rust code changed and the Rust
build, clippy and workspace test suite were not run locally.

After deployment, GitHub must confirm that a PR-covered push skips the three
jobs while the PR merge checks run and remain required; branch-only pushes,
main, release tags and manual dispatch still run them; fork approval and
reopen/update behavior match the matrix; failures block merging against a
different integration tree. Record selector runner durations and actual
avoided jobs to measure net savings. These live behaviors and net savings
remain unverified here. No workflow was dispatched and no repository settings
were modified in this sandbox.
