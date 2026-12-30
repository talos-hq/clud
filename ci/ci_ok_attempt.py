# pyright: strict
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
from datetime import UTC, datetime, timedelta
from enum import Enum
from http.client import HTTPException
from typing import Protocol, cast
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import Request, urlopen

from ci.ci_types import JsonValue
from ci.workflow_plan_dsl import NeedResult, WorkflowEvent


class JobConclusion(Enum):
    """GitHub Actions job conclusions relevant to attempt verification."""

    FAILURE = "failure"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    CANCELLED = "cancelled"
    OTHER = ""

    # stringly: edge
    @classmethod
    def from_wire(cls, raw: object) -> JobConclusion:
        if not isinstance(raw, str):
            return cls.OTHER
        for member in cls:
            if member is not cls.OTHER and member.value == raw:
                return member
        return cls.OTHER

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


HARD_FAILURES: frozenset[JobConclusion] = frozenset(
    {
        JobConclusion.FAILURE,
        JobConclusion.TIMED_OUT,
        JobConclusion.STARTUP_FAILURE,
        JobConclusion.ACTION_REQUIRED,
    }
)
RETRYABLE_STATUS_CODES: frozenset[int] = frozenset({429, 500, 502, 503, 504})
DEFAULT_RETRIES = 3
PER_PAGE = 100


class ApiObject(dict[str, JsonValue]):
    """JSON object returned by a repo-scoped GitHub REST API endpoint."""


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


@dataclass(frozen=True)
class CancelledOutcome:
    """Classified errors and supersession notices for cancelled jobs."""

    errors: tuple[str, ...]
    notices: tuple[str, ...]


class RepoJsonFetcher(Protocol):
    def __call__(self, path: str, /) -> JsonValue: ...


def _as_api_object(raw: JsonValue) -> ApiObject:
    if isinstance(raw, dict):
        return ApiObject(raw)
    return ApiObject()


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
) -> ApiObject:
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
            payload: JsonValue = cast(JsonValue, json.loads(body)) if body else {}
            if not isinstance(payload, dict):
                raise ValueError(f"Expected JSON object from {url}, got {type(payload).__name__}")
            return ApiObject(payload)
        except Exception as error:
            if attempt > retries or not _is_retryable(error):
                raise
            sleep_fn(float(2 ** (attempt - 1)))


def paginate_items(
    repo_path: str,
    item_key: str,
    fetch: RepoJsonFetcher,
) -> list[ApiObject]:
    """Paginate a repo-scoped GitHub Actions list endpoint until exhausted."""
    sep = "&" if "?" in repo_path else "?"
    collected: list[ApiObject] = []
    page = 1
    while True:
        payload = _as_api_object(fetch(f"{repo_path}{sep}per_page={PER_PAGE}&page={page}"))
        raw_items = payload.get(item_key)
        if not isinstance(raw_items, list) or not raw_items:
            break
        batch = [ApiObject(item) for item in raw_items if isinstance(item, dict)]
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
    current_run = _as_api_object(fetch(f"actions/runs/{config.run_id}"))
    workflow_id = current_run.get("workflow_id")
    if workflow_id is None:
        return []
    encoded_sha = quote(config.head_sha, safe="")
    runs_path = f"actions/workflows/{workflow_id}/runs?head_sha={encoded_sha}"
    runs = paginate_items(runs_path, "workflow_runs", fetch)
    newer: list[int] = []
    for run in runs:
        run_id = run.get("id")
        if isinstance(run_id, int) and not isinstance(run_id, bool) and run_id > config.run_id:
            newer.append(run_id)
    return newer


def _classify_cancelled_jobs(
    config: AttemptConfig,
    cancelled_jobs: list[ApiObject],
    fetch: RepoJsonFetcher,
) -> CancelledOutcome:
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
    return CancelledOutcome(errors=tuple(errors), notices=tuple(notices))


def evaluate_attempt(config: AttemptConfig, fetch: RepoJsonFetcher) -> AttemptVerdict:
    """Evaluate all jobs in `config`'s run attempt and return errors/notices."""
    jobs_path = f"actions/runs/{config.run_id}/attempts/{config.attempt}/jobs"
    jobs = paginate_items(jobs_path, "jobs", fetch)
    errors: list[str] = []
    notices: list[str] = []
    if not jobs:
        errors.append(f"No jobs returned for run {config.run_id} attempt {config.attempt}")
        return AttemptVerdict(tuple(errors), tuple(notices))

    cancelled_jobs: list[ApiObject] = []
    for job in jobs:
        conclusion = JobConclusion.from_wire(job.get("conclusion"))
        if conclusion in HARD_FAILURES:
            name = str(job.get("name", "<unknown>"))
            html_url = str(job.get("html_url", ""))
            errors.append(
                f"{name}: {conclusion.to_wire()} "
                f"(run {config.run_id} attempt {config.attempt}; {html_url})"
            )
        elif conclusion is JobConclusion.CANCELLED:
            cancelled_jobs.append(job)

    if cancelled_jobs:
        outcome = _classify_cancelled_jobs(config, cancelled_jobs, fetch)
        errors.extend(outcome.errors)
        notices.extend(outcome.notices)

    return AttemptVerdict(tuple(errors), tuple(notices))


def _is_explicit_off(value: str | None) -> bool:
    """True iff `value` is a canonical explicit-off spelling (`clud._env.is_off_value`).

    Inlined because `CI OK` checks out only `ci/` in a sparse checkout with
    system Python and no `src/clud/` on `PYTHONPATH`.
    """
    off = {"0", "false", "no", "off"}  # env-flag-ok: sparse CI OK checkout has no src/clud
    return value is not None and value.strip().lower() in off


# stringly: edge
def config_from_env(env: Mapping[str, str]) -> AttemptConfig:
    """Build `AttemptConfig` from GitHub Actions environment variables."""
    repo = env["GITHUB_REPOSITORY"]
    run_id = int(env["GITHUB_RUN_ID"])
    attempt = int(env["GITHUB_RUN_ATTEMPT"])
    head_sha = env.get("HEAD_SHA", "")
    token = env.get("GH_TOKEN") or env.get("GITHUB_TOKEN") or ""
    allow_superseded = not _is_explicit_off(env.get("ALLOW_SUPERSEDED"))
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


_QUEUE_JOBS = frozenset({"queue-rust", "queue-python", "queue-policy", "CI OK"})


@dataclass(frozen=True)
class QueueJob:
    name: str
    job_id: int


def _queue_job_ids(rows: list[ApiObject], run_id: int, *, live: bool) -> frozenset[QueueJob]:
    ids: dict[str, int] = {}
    for row in rows:
        name = row.get("name")
        if not isinstance(name, str) or name not in _QUEUE_JOBS:
            if live:
                continue
            raise ValueError("unexpected queue job")
        job_id = row.get("id" if live else "job_id")
        if (
            type(job_id) is not int
            or job_id <= 0
            or row.get("run_id") != run_id
            or NeedResult(row.get("conclusion")) is not NeedResult.SUCCESS
            or name in ids
            or job_id in ids.values()
        ):
            raise ValueError(f"invalid or duplicate queue job {name}")
        ids[name] = job_id
    if ids.keys() != _QUEUE_JOBS:
        raise ValueError("incomplete queue proof")
    return frozenset(QueueJob(name, job_id) for name, job_id in ids.items())


def verify_queue_proof(
    evidence: object, sha: str, repo: str, fetch: RepoJsonFetcher, now: datetime
) -> None:
    """Bind all four queue results to one current, successful merge-group run."""
    proof = _as_api_object(cast(JsonValue, evidence))
    run_id = proof.get("run_id")
    rows = proof.get("jobs")
    if type(run_id) is not int or run_id <= 0 or not isinstance(rows, list):
        raise ValueError("missing queue run or jobs")
    expected = _queue_job_ids([_as_api_object(item) for item in rows], run_id, live=False)
    path = f"actions/runs/{run_id}"
    run = _as_api_object(fetch(path))
    if (
        WorkflowEvent(run.get("event")) is not WorkflowEvent.MERGE_GROUP
        or run.get("head_sha") != sha
        or NeedResult(run.get("conclusion")) is not NeedResult.SUCCESS
        or run.get("path") != ".github/workflows/ci.yml"
        or _as_api_object(run.get("head_repository")).get("full_name") != repo
    ):
        raise ValueError("queue workflow or merge commit mismatch")
    jobs = paginate_items(f"{path}/jobs?filter=latest", "jobs", fetch)
    if _queue_job_ids(jobs, run_id, live=True) != expected:
        raise ValueError("queue job IDs changed")
    expected_ids = {entry.job_id for entry in expected}
    for job in jobs:
        if job.get("id") in expected_ids:
            age = now - datetime.fromisoformat(str(job.get("completed_at")))
            if job.get("head_sha") != sha or not timedelta() <= age <= timedelta(hours=12):
                raise ValueError("expired or mismatched queue job")


def verify_main_reuse(evidence: object, sha: str, env: Mapping[str, str]) -> None:
    config = config_from_env(env)
    verify_queue_proof(
        evidence, sha, config.repo, lambda path: fetch_repo_json(config, path), datetime.now(UTC)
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
