#!/usr/bin/env python3
"""Skip duplicate branch push checks when the PR is already covered.

This selects work, never transfers a successful check to another commit/tree.
API uncertainty deliberately costs a duplicate build rather than lost coverage.
"""

import json
import os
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


def main():
    try:
        event = json.loads(Path(os.environ["GITHUB_EVENT_PATH"]).read_text())
        run, reason = select(os.environ["GITHUB_EVENT_NAME"], event,
                             os.environ["GITHUB_REF"], os.environ["GITHUB_SHA"],
                             os.environ.get("GITHUB_REF_PROTECTED") == "true")
    except Exception:
        # Do not log API responses, tokens or branch-controlled exception text.
        run, reason = True, "policy lookup unavailable: keep full coverage"
    decision = f"run-heavy={str(run).lower()}"
    with open(os.environ["GITHUB_OUTPUT"], "a") as output:
        output.write(decision + "\n")
    print(f"{decision}: {reason}")


if __name__ == "__main__":
    main()
