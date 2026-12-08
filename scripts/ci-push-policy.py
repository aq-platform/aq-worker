#!/usr/bin/env python3
"""Select worker CI jobs for branch pushes and installer-only PRs.

This selects work, never transfers a successful check to another commit/tree.
API uncertainty deliberately costs a duplicate build rather than lost coverage.
"""

import json
import os
import subprocess
import time
from pathlib import Path
from urllib.parse import urlencode
from urllib.request import Request, urlopen


def api(path, query=None):
    url = f"{os.environ['GITHUB_API_URL']}/repos/{os.environ['GITHUB_REPOSITORY']}/{path}"
    if query:
        url += "?" + urlencode(query)
    request = Request(url, headers={
        "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
    })
    with urlopen(request, timeout=15) as response:
        return json.load(response)


def select(event_name, event, ref, sha, protected, get=api, wait=time.sleep):
    if event_name != "push" or not ref.startswith("refs/heads/"):
        return True, "PR, tag or manual run: keep full coverage"
    branch = ref.removeprefix("refs/heads/")
    repo = event["repository"]
    if protected or branch == repo["default_branch"] or event.get("deleted"):
        return True, "default/protected branch or deleted ref"

    reason = confirmed_pr_run(repo, branch, sha, get)
    if reason is None:
        # The push can reach Actions before the PR is opened or synchronized.
        # Recheck its branch, head and run together after event propagation.
        wait(10)
        reason = confirmed_pr_run(repo, branch, sha, get)
    if reason is not None:
        return False, reason
    return True, "no confirmed open PR integration run for this exact head"


def confirmed_pr_run(repo, branch, sha, get):
    # An exact repository AND branch match excludes forks with the same name.
    pulls = get("pulls", {"state": "open", "head": f"{repo['owner']['login']}:{branch}",
                          "per_page": 100})
    for pull in pulls:
        head = pull["head"]
        if (head.get("repo") or {}).get("full_name") != repo["full_name"]:
            continue
        if head["ref"] != branch or head["sha"] != sha:
            continue
        pull = get(f"pulls/{pull['number']}")
        # Conflicting PRs do not receive pull_request runs. Unknown mergeability
        # and PR updates/closure during lookup must also keep the push build.
        if (pull["state"] != "open" or pull.get("mergeable") is not True
                or pull["head"]["sha"] != sha):
            continue
        runs = get("actions/workflows/check.yml/runs", {
            "event": "pull_request", "head_sha": sha, "per_page": 100,
        })["workflow_runs"]
        for run in runs:
            associated = any(p["number"] == pull["number"]
                             and p["head"]["sha"] == sha for p in run["pull_requests"])
            available = (run["status"] in ("queued", "in_progress")
                         or (run["status"] == "completed" and run["conclusion"] == "success"))
            if (associated and available and run["event"] == "pull_request"
                    and run["head_sha"] == sha
                    and run["path"] == ".github/workflows/check.yml"):
                return f"PR #{pull['number']} has integration run {run['id']} for this head"
    return None


# These existing files are exercised by the installer and deployment Python jobs.
INSTALLER_FILES = {
    b"docs/operations/install-service.md",
    b"packaging/service/tests/test_install.py",
    b"packaging/service/worker-install-config.py",
    b"scripts/ms1-worker-deploy.py",
    b"scripts/tests/test_ms1_worker_deploy.py",
}


def installer_only(event, sha):
    # Compare the integration tree to its actual base. An outdated event, an
    # unmerged checkout or a different parent must keep the Rust checks.
    pull = event["pull_request"]
    parents = subprocess.check_output(["git", "rev-list", "--parents", "-1", "HEAD"])
    if parents.decode().split() != [sha, pull["base"]["sha"], pull["head"]["sha"]]:
        return False
    changes = subprocess.check_output([
        "git", "diff", "--no-renames", "--name-status", "-z", "HEAD^1", "HEAD",
    ]).split(b"\0")
    return (len(changes) >= 3 and len(changes) % 2 == 1 and changes[-1] == b""
            and all(status == b"M" and path in INSTALLER_FILES
                    for status, path in zip(changes[:-1:2], changes[1:-1:2])))


def main():
    try:
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
        run, reason = select(os.environ["GITHUB_EVENT_NAME"], event,
                             os.environ["GITHUB_REF"], os.environ["GITHUB_SHA"],
                             os.environ.get("GITHUB_REF_PROTECTED") == "true")
        rust = run
        if (run and os.environ["GITHUB_EVENT_NAME"] == "pull_request"
                and installer_only(event, os.environ["GITHUB_SHA"])):
            rust = False
            reason = "only installer, deployer or operations guide edits in this PR"
    except Exception:
        # Do not log API responses, tokens or branch-controlled exception text.
        run, rust, reason = True, True, "policy lookup unavailable: keep full coverage"
    decision = f"run-heavy={str(run).lower()}"
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        output.write(decision + f"\nrun-rust={str(rust).lower()}\n")
    print(f"{decision}, run-rust={rust}: {reason}")


if __name__ == "__main__":
    main()
