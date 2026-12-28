"""Verify all jobs in the current GitHub Actions run attempt for `CI OK`.

    python -m ci.ci_ok_attempt

Replaces the unallowlisted `actions/github-script` step in `.github/workflows/ci.yml`
so `ci-ok` can run on `forge-quick` (`RUN-004` / `RUN-006`).

Inspects every job in the current run attempt (including jobs absent from
`needs:`). Hard failures (`failure`, `timed_out`, `startup_failure`,
`action_required`) always fail even on a superseded run. Cancelled jobs are
treated as no-evidence (`::notice::`) when `ALLOW_SUPERSEDED` is enabled and a
newer run of the same workflow exists on the same `HEAD_SHA` (#3305), and fail
as `uncovered` otherwise. Release runs (`inputs.candidate_sha != ''`) disable
`ALLOW_SUPERSEDED` so they never inspect any other workflow run (REL-007).
"""

from __future__ import annotations

import json
import os
import sys
import time
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from http.client import HTTPException
from typing import Any
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import Request, urlopen

HARD_FAILURES: frozenset[str] = frozenset(
    {"failure", "timed_out", "startup_failure", "action_required"}
)
RETRYABLE_STATUS_CODES: frozenset[int] = frozenset({429, 500, 502, 503, 504})
DEFAULT_RETRIES = 3
PER_PAGE = 100


@dataclass(frozen=True)
class AttemptConfig:
    """Runtime coordinates for evaluating one workflow run attempt."""

    repo: str
    run_id: int
    attempt: int
    head_sha: str
    token: str
    allow_superseded: bool = True
    api_base: str = "https://api.github.com"


@dataclass(frozen=True)
class AttemptVerdict:
    """Structured result of evaluating a workflow run attempt."""

    errors: tuple[str, ...]
    notices: tuple[str, ...]

    @property
    def ok(self) -> bool:
        return not self.errors


RepoJsonFetcher = Callable[[str], dict[str, Any]]


def _is_retryable(error: Exception) -> bool:
    if isinstance(error, HTTPError):
        return error.code in RETRYABLE_STATUS_CODES
    return isinstance(error, (URLError, HTTPException, TimeoutError, OSError))


def fetch_repo_json(
    config: AttemptConfig,
    repo_path: str,
    *,
    retries: int = DEFAULT_RETRIES,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> dict[str, Any]:
    """GET a repo-scoped GitHub REST API JSON object with bounded retries."""
    url = f"{config.api_base}/repos/{config.repo}/{repo_path.lstrip('/')}"
    headers = {
        "Accept": "application/vnd.github+json",
        "X-GitHub-Api-Version": "2022-11-28",
    }
    if config.token:
        headers["Authorization"] = f"Bearer {config.token}"

    attempt = 0
    while True:
        attempt += 1
        request = Request(url, method="GET", headers=headers)
        try:
            with urlopen(request, timeout=30) as response:
                body = response.read()
            payload: Any = json.loads(body) if body else {}
            if not isinstance(payload, dict):
                raise ValueError(f"Expected JSON object from {url}, got {type(payload).__name__}")
            return payload
        except Exception as error:
            if attempt > retries or not _is_retryable(error):
                raise
            sleep_fn(float(2 ** (attempt - 1)))


def paginate_items(
    repo_path: str,
    item_key: str,
    fetch: RepoJsonFetcher,
) -> list[dict[str, Any]]:
    """Paginate a repo-scoped GitHub Actions list endpoint until exhausted."""
    sep = "&" if "?" in repo_path else "?"
    collected: list[dict[str, Any]] = []
    page = 1
    while True:
        payload = fetch(f"{repo_path}{sep}per_page={PER_PAGE}&page={page}")
        raw_items = payload.get(item_key)
        if not isinstance(raw_items, list) or not raw_items:
            break
        batch = [item for item in raw_items if isinstance(item, dict)]
        collected.extend(batch)
        if len(raw_items) < PER_PAGE:
            break
        page += 1
    return collected


def _find_newer_run_ids(
    config: AttemptConfig,
    fetch: RepoJsonFetcher,
) -> list[int]:
    if not config.allow_superseded or not config.head_sha:
        return []
    current_run = fetch(f"actions/runs/{config.run_id}")
    workflow_id = current_run.get("workflow_id")
    if workflow_id is None:
        return []
    encoded_sha = quote(config.head_sha, safe="")
    runs_path = f"actions/workflows/{workflow_id}/runs?head_sha={encoded_sha}"
    runs = paginate_items(runs_path, "workflow_runs", fetch)
    return [
        int(run["id"])
        for run in runs
        if isinstance(run.get("id"), int) and run["id"] > config.run_id
    ]


def _classify_cancelled_jobs(
    config: AttemptConfig,
    cancelled_jobs: list[dict[str, Any]],
    fetch: RepoJsonFetcher,
) -> tuple[list[str], list[str]]:
    errors: list[str] = []
    notices: list[str] = []
    newer_ids = _find_newer_run_ids(config, fetch)
    if newer_ids:
        newer_list = ", ".join(str(run_id) for run_id in newer_ids)
        for job in cancelled_jobs:
            name = str(job.get("name", "<unknown>"))
            notices.append(
                f"{name}: cancelled in run {config.run_id} attempt {config.attempt}, "
                f"superseded by newer run(s) [{newer_list}] on {config.head_sha}"
            )
    else:
        for job in cancelled_jobs:
            name = str(job.get("name", "<unknown>"))
            html_url = str(job.get("html_url", ""))
            errors.append(
                f"{name}: uncovered (cancelled in run {config.run_id} attempt "
                f"{config.attempt}; {html_url})"
            )
    return errors, notices


def evaluate_attempt(config: AttemptConfig, fetch: RepoJsonFetcher) -> AttemptVerdict:
    """Evaluate all jobs in `config`'s run attempt and return errors/notices."""
    jobs_path = f"actions/runs/{config.run_id}/attempts/{config.attempt}/jobs"
    jobs = paginate_items(jobs_path, "jobs", fetch)
    errors: list[str] = []
    notices: list[str] = []
    if not jobs:
        errors.append(f"No jobs returned for run {config.run_id} attempt {config.attempt}")
        return AttemptVerdict(tuple(errors), tuple(notices))

    cancelled_jobs: list[dict[str, Any]] = []
    for job in jobs:
        conclusion = job.get("conclusion")
        if conclusion in HARD_FAILURES:
            name = str(job.get("name", "<unknown>"))
            html_url = str(job.get("html_url", ""))
            errors.append(
                f"{name}: {conclusion} (run {config.run_id} attempt {config.attempt}; {html_url})"
            )
        elif conclusion == "cancelled":
            cancelled_jobs.append(job)

    if cancelled_jobs:
        cancel_errors, cancel_notices = _classify_cancelled_jobs(config, cancelled_jobs, fetch)
        errors.extend(cancel_errors)
        notices.extend(cancel_notices)

    return AttemptVerdict(tuple(errors), tuple(notices))


def config_from_env(env: Mapping[str, str]) -> AttemptConfig:
    """Build `AttemptConfig` from GitHub Actions environment variables."""
    repo = env["GITHUB_REPOSITORY"]
    run_id = int(env["GITHUB_RUN_ID"])
    attempt = int(env["GITHUB_RUN_ATTEMPT"])
    head_sha = env.get("HEAD_SHA", "")
    token = env.get("GH_TOKEN") or env.get("GITHUB_TOKEN") or ""
    allow_superseded = env.get("ALLOW_SUPERSEDED", "true").strip().lower() != "false"
    api_base = env.get("GITHUB_API_URL", "https://api.github.com").rstrip("/")
    return AttemptConfig(
        repo=repo,
        run_id=run_id,
        attempt=attempt,
        head_sha=head_sha,
        token=token,
        allow_superseded=allow_superseded,
        api_base=api_base,
    )


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entrypoint for `python -m ci.ci_ok_attempt`."""
    config = config_from_env(os.environ if env is None else env)
    verdict = evaluate_attempt(
        config,
        lambda path: fetch_repo_json(config, path),
    )
    for notice in verdict.notices:
        print(f"::notice::{notice}")
    for error in verdict.errors:
        print(f"::error::{error}")
    return 0 if verdict.ok else 1


if __name__ == "__main__":
    sys.exit(main())
