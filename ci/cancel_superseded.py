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
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from enum import Enum
from http import HTTPMethod
from http.client import HTTPException
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import Request, urlopen

from ci.ci_types import JsonObject, parse_object

QUEUE_RE = re.compile(r"(?:^|/)gh-readonly-queue/[^/]+/pr-(\d+)-[0-9a-f]+$")
QUEUE_PREFIX = "gh-readonly-queue/"


class RunStatus(Enum):
    """The in-flight statuses of a workflow run; every finished one is OTHER."""

    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    WAITING = "waiting"
    PENDING = "pending"
    REQUESTED = "requested"
    OTHER = "other"

    def to_wire(self) -> str:
        return self.value


LIVE = tuple(status for status in RunStatus if status is not RunStatus.OTHER)
_MERGE_GROUP_EVENT = "merge_group"


@dataclass(frozen=True)
class QueueRun:
    """One row of GitHub's workflow-run list."""

    run_id: int
    head_branch: str
    created_at: str
    progress: RunStatus
    merge_group: bool


def parse_run_status(raw: str | None) -> RunStatus:
    return next((status for status in LIVE if status.value == raw), RunStatus.OTHER)


def parse_run(raw: JsonObject) -> QueueRun:
    run_id, created_at = raw.integer("id"), raw.text("created_at")
    if run_id is None or created_at is None:
        raise ValueError("workflow run without an id or created_at")
    return QueueRun(
        run_id=run_id,
        head_branch=raw.text("head_branch") or "",
        created_at=created_at,
        progress=parse_run_status(raw.text("status")),
        merge_group=raw.members.get("event", _MERGE_GROUP_EVENT) == _MERGE_GROUP_EVENT,
    )


def parse_run_list(raw: JsonObject) -> list[QueueRun]:
    rows = raw.rows("workflow_runs")
    if rows is None:
        raise ValueError("workflow run listing without workflow_runs")
    return [parse_run(row) for row in rows]


def parse_workflow_id(raw: JsonObject) -> int:
    workflow_id = raw.integer("workflow_id")
    if workflow_id is None:
        raise ValueError("workflow run without a workflow_id")
    return workflow_id


def parse_reply(body: bytes) -> JsonObject:
    return parse_object(json.loads(body)) if body else JsonObject()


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


def superseded(runs: Sequence[QueueRun], current: QueueRun) -> list[int]:
    """Ids of in-flight queue runs for current's PR that started before it."""
    pr = queue_pr(current.head_branch)
    if pr is None:
        return []
    return sorted(
        {
            run.run_id
            for run in runs
            if run.run_id != current.run_id
            and run.progress in LIVE
            and queue_pr(run.head_branch) == pr
            and run.created_at < current.created_at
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
    runs: Sequence[QueueRun],
    current: QueueRun,
    is_ref_missing: Callable[[str], bool],
    *,
    skip: set[int] | None = None,
) -> list[int]:
    """Ids of live `merge_group` runs whose `gh-readonly-queue/...` ref is gone."""
    excluded = set(skip or ())
    excluded.add(current.run_id)
    missing_by_branch: dict[str, bool] = {}
    found: set[int] = set()
    for run in runs:
        if run.run_id in excluded or run.progress not in LIVE:
            continue
        if not run.merge_group:
            continue
        branch = queue_branch(run.head_branch)
        if branch is None:
            continue
        if branch not in missing_by_branch:
            missing_by_branch[branch] = is_ref_missing(branch)
        if missing_by_branch[branch]:
            found.add(run.run_id)
    return sorted(found)


def api(path: str, method: HTTPMethod = HTTPMethod.GET) -> JsonObject:
    request = Request(
        f"https://api.github.com/{path}",
        method=method,
        headers={
            "Authorization": f"Bearer {os.environ['GH_TOKEN']}",
            "Accept": "application/vnd.github+json",
        },
    )
    with urlopen(request, timeout=30) as response:
        return parse_reply(response.read())


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--dry-run", action="store_true")
    args = parser.parse_args(argv)
    repo = os.environ["GITHUB_REPOSITORY"]
    reply = api(f"repos/{repo}/actions/runs/{os.environ['GITHUB_RUN_ID']}")
    current = parse_run(reply)
    workflow = parse_workflow_id(reply)
    runs: list[QueueRun] = []
    for status in LIVE:
        listing = api(
            f"repos/{repo}/actions/workflows/{workflow}/runs"
            f"?event=merge_group&status={status.to_wire()}&per_page=100"
        )
        runs += parse_run_list(listing)
    stale = superseded(runs, current)
    orphaned = evicted(
        runs,
        current,
        lambda branch: ref_missing(repo, branch),
        skip=set(stale),
    )
    to_cancel = sorted(set(stale) | set(orphaned))
    pr = queue_pr(current.head_branch)
    print(
        f"PR #{pr}: cancelling {len(stale)} superseded queue run(s): {stale}; "
        f"{len(orphaned)} evicted queue run(s): {orphaned}"
    )
    for run_id in to_cancel:
        if args.dry_run:
            continue
        try:
            api(f"repos/{repo}/actions/runs/{run_id}/cancel", method=HTTPMethod.POST)
        except HTTPError as error:
            # A run that finished meanwhile can no longer be cancelled (409).
            print(f"run {run_id}: cancel returned {error.code}; leaving it")
    return 0


if __name__ == "__main__":
    sys.exit(main())
