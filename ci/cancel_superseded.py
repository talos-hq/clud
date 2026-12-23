"""Cancel superseded and evicted merge-queue runs (#2048).

    python -m ci.cancel_superseded [--dry-run]

Runs as a job of every `merge_group` CI run (GITHUB_RUN_ID, GITHUB_REPOSITORY
and a GH_TOKEN with contents: read and actions: write). A queue ref carries the
base commit, `gh-readonly-queue/main/pr-<N>-<sha>`, so the workflow's
concurrency group never pairs a PR's rebuilt queue run with its old one. When
main moves, GitHub starts a new run per queued PR and the old ones keep holding
runners. The newest queue run for a PR is the live one, so every older
in-flight queue run for the same PR is cancelled.

When GitHub evicts a PR from the merge queue (for example after a timeout or
failed required check), it deletes that entry's `gh-readonly-queue/...` ref
without cancelling the in-flight workflow run. Other PRs' subsequent queue runs
would never match the evicted PR number, leaving the evicted run stranded on
runners. Any live `merge_group` run (other than the current run) whose
`gh-readonly-queue/...` ref returns HTTP 404 is therefore also cancelled;
non-404 errors fail closed.

Ported from obs-rust/obs-studio's `ci/cancel_superseded.py` (#986 there).
"""

from __future__ import annotations

import argparse
import json
import os
import re
import sys
from collections.abc import Callable
from http.client import HTTPException
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import Request, urlopen

QUEUE_RE = re.compile(r"(?:^|/)gh-readonly-queue/[^/]+/pr-(\d+)-[0-9a-f]+$")
QUEUE_PREFIX = "gh-readonly-queue/"
LIVE = ("queued", "in_progress", "waiting", "pending", "requested")


def queue_pr(ref: str) -> int | None:
    """The PR number of a merge-queue ref, else None."""
    match = QUEUE_RE.search(ref)
    return int(match.group(1)) if match else None


def queue_branch(ref: str) -> str | None:
    """The `gh-readonly-queue/...` branch name for a queue ref, else None."""
    branch = ref.removeprefix("refs/heads/")
    if branch.startswith(QUEUE_PREFIX) and len(branch) > len(QUEUE_PREFIX):
        return branch
    return None


def superseded(runs: list[dict], current: dict) -> list[int]:
    """Ids of in-flight queue runs for current's PR that started before it."""
    pr = queue_pr(current.get("head_branch") or "")
    if pr is None:
        return []
    return sorted(
        {
            run["id"]
            for run in runs
            if run["id"] != current["id"]
            and run.get("status") in LIVE
            and queue_pr(run.get("head_branch") or "") == pr
            and run["created_at"] < current["created_at"]
        }
    )


def ref_missing(repo: str, branch: str) -> bool:
    """True only when GitHub confirms `refs/heads/<branch>` is deleted (404)."""
    encoded = quote(branch, safe="/")
    try:
        api(f"repos/{repo}/git/ref/heads/{encoded}")
    except HTTPError as error:
        if error.code == 404:
            return True
        print(
            f"ref {branch}: lookup returned {error.code}; leaving runs untouched",
            file=sys.stderr,
        )
        return False
    except (URLError, HTTPException, OSError, ValueError) as error:
        print(
            f"ref {branch}: lookup failed ({error}); leaving runs untouched",
            file=sys.stderr,
        )
        return False
    return False


def evicted(
    runs: list[dict],
    current: dict,
    is_ref_missing: Callable[[str], bool],
    *,
    skip: set[int] | None = None,
) -> list[int]:
    """Ids of live `merge_group` runs whose `gh-readonly-queue/...` ref is gone."""
    excluded = set(skip or ())
    excluded.add(current["id"])
    missing_by_branch: dict[str, bool] = {}
    found: set[int] = set()
    for run in runs:
        run_id = run["id"]
        if run_id in excluded or run.get("status") not in LIVE:
            continue
        if run.get("event", "merge_group") != "merge_group":
            continue
        branch = queue_branch(run.get("head_branch") or "")
        if branch is None:
            continue
        if branch not in missing_by_branch:
            missing_by_branch[branch] = is_ref_missing(branch)
        if missing_by_branch[branch]:
            found.add(run_id)
    return sorted(found)


def api(path: str, method: str = "GET") -> dict:
    request = Request(
        f"https://api.github.com/{path}",
        method=method,
        headers={
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "Accept": "application/vnd.github+json",
        },
    )
    with urlopen(request, timeout=30) as response:
        body = response.read()
    return json.loads(body) if body else {}


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    repo = os.environ["GITHUB_REPOSITORY"]
    current = api(f"repos/{repo}/actions/runs/{os.environ['GITHUB_RUN_ID']}")
    workflow = current["workflow_id"]
    runs: list[dict] = []
    for status in LIVE:
        listing = api(
            f"repos/{repo}/actions/workflows/{workflow}/runs"
            f"?event=merge_group&status={status}&per_page=100"
        )
        runs += listing["workflow_runs"]
    stale = superseded(runs, current)
    orphaned = evicted(
        runs,
        current,
        lambda branch: ref_missing(repo, branch),
        skip=set(stale),
    )
    to_cancel = sorted(set(stale) | set(orphaned))
    pr = queue_pr(current.get("head_branch") or "")
    print(
        f"PR #{pr}: cancelling {len(stale)} superseded queue run(s): {stale}; "
        f"{len(orphaned)} evicted queue run(s): {orphaned}"
    )
    for run_id in to_cancel:
        if args.dry_run:
            continue
        try:
            api(f"repos/{repo}/actions/runs/{run_id}/cancel", method="POST")
        except HTTPError as error:
            # A run that finished meanwhile can no longer be cancelled (409).
            print(f"run {run_id}: cancel returned {error.code}; leaving it")
    return 0


if __name__ == "__main__":
    sys.exit(main())
