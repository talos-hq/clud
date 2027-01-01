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
from enum import Enum
from http.client import HTTPException
from typing import Generic, Protocol, TypeVar, cast
from urllib.error import HTTPError, URLError
from urllib.parse import quote
from urllib.request import Request, urlopen

from ci.ci_types import JsonObject, parse_object

T = TypeVar("T")


class JobConclusion(Enum):
    """GitHub Actions job conclusions relevant to attempt verification."""

    SUCCESS = "success"
    SKIPPED = "skipped"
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


@dataclass(frozen=True)
class WorkflowJob:
    """One job row of a workflow run; identifiers GitHub omitted are None."""

    name: str
    conclusion: JobConclusion
    html_url: str = ""
    job_id: int | None = None
    run_id: int | None = None
    head_sha: str | None = None
    completed_at: str | None = None


@dataclass(frozen=True)
class ApiPage(Generic[T]):
    """One page of a list endpoint; `size` counts every row GitHub returned."""

    items: tuple[T, ...]
    size: int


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
    def __call__(self, path: str, parse: Callable[[JsonObject], T], /) -> T: ...


def parse_job(row: JsonObject) -> WorkflowJob:
    return WorkflowJob(
        name=str(row.members.get("name", "<unknown>")),
        conclusion=JobConclusion.from_wire(row.members.get("conclusion")),
        html_url=str(row.members.get("html_url", "")),
        job_id=row.integer("id"),
        run_id=row.integer("run_id"),
        head_sha=row.text("head_sha"),
        completed_at=row.text("completed_at"),
    )


def parse_page_size(raw_items: object) -> int:
    return len(cast(list[object], raw_items)) if isinstance(raw_items, list) else 0


def parse_jobs_page(payload: JsonObject) -> ApiPage[WorkflowJob]:
    rows = payload.rows("jobs") or ()
    size = parse_page_size(payload.members.get("jobs"))
    return ApiPage(items=tuple(parse_job(row) for row in rows), size=size)


def parse_run_ids_page(payload: JsonObject) -> ApiPage[int | None]:
    rows = payload.rows("workflow_runs") or ()
    size = parse_page_size(payload.members.get("workflow_runs"))
    return ApiPage(items=tuple(row.integer("id") for row in rows), size=size)


def parse_workflow_id(run: JsonObject) -> str | None:
    workflow_id = run.members.get("workflow_id")
    return None if workflow_id is None else str(workflow_id)


def parse_response(url: str, body: bytes, parse: Callable[[JsonObject], T]) -> T:
    payload: object = json.loads(body) if body else {}
    if not isinstance(payload, dict):
        raise ValueError(f"Expected JSON object from {url}, got {type(payload).__name__}")
    return parse(parse_object(cast(object, payload)))


def _is_retryable(error: Exception) -> bool:
    if isinstance(error, HTTPError):
        return error.code in RETRYABLE_STATUS_CODES
    return isinstance(error, (URLError, HTTPException, TimeoutError, OSError))


def fetch_repo_json(
    config: AttemptConfig,
    repo_path: str,
    parse: Callable[[JsonObject], T],
    *,
    retries: int = DEFAULT_RETRIES,
    sleep_fn: Callable[[float], None] = time.sleep,
) -> T:
    """GET and parse a repo-scoped GitHub REST API JSON object with bounded retries."""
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
            return parse_response(url, body, parse)
        except Exception as error:
            if attempt > retries or not _is_retryable(error):
                raise
            sleep_fn(float(2 ** (attempt - 1)))


@dataclass(frozen=True)
class RepoFetcher:
    """`fetch_repo_json` bound to one repository and token."""

    config: AttemptConfig

    def __call__(self, path: str, parse: Callable[[JsonObject], T], /) -> T:
        return fetch_repo_json(self.config, path, parse)


def paginate_items(
    repo_path: str,
    parse: Callable[[JsonObject], ApiPage[T]],
    fetch: RepoJsonFetcher,
) -> list[T]:
    """Paginate a repo-scoped GitHub Actions list endpoint until exhausted."""
    sep = "&" if "?" in repo_path else "?"
    collected: list[T] = []
    page = 1
    while True:
        result = fetch(f"{repo_path}{sep}per_page={PER_PAGE}&page={page}", parse)
        collected.extend(result.items)
        if result.size < PER_PAGE:
            break
        page += 1
    return collected


def _find_newer_run_ids(
    config: AttemptConfig,
    fetch: RepoJsonFetcher,
) -> list[int]:
    if not config.allow_superseded or not config.head_sha:
        return []
    workflow_id = fetch(f"actions/runs/{config.run_id}", parse_workflow_id)
    if workflow_id is None:
        return []
    encoded_sha = quote(config.head_sha, safe="")
    runs_path = f"actions/workflows/{workflow_id}/runs?head_sha={encoded_sha}"
    run_ids = paginate_items(runs_path, parse_run_ids_page, fetch)
    return [run_id for run_id in run_ids if run_id is not None and run_id > config.run_id]


def _classify_cancelled_jobs(
    config: AttemptConfig,
    cancelled_jobs: list[WorkflowJob],
    fetch: RepoJsonFetcher,
) -> CancelledOutcome:
    errors: list[str] = []
    notices: list[str] = []
    newer_ids = _find_newer_run_ids(config, fetch)
    if newer_ids:
        newer_list = ", ".join(str(run_id) for run_id in newer_ids)
        for job in cancelled_jobs:
            notices.append(
                f"{job.name}: cancelled in run {config.run_id} attempt {config.attempt}, "
                f"superseded by newer run(s) [{newer_list}] on {config.head_sha}"
            )
    else:
        for job in cancelled_jobs:
            errors.append(
                f"{job.name}: uncovered (cancelled in run {config.run_id} attempt "
                f"{config.attempt}; {job.html_url})"
            )
    return CancelledOutcome(errors=tuple(errors), notices=tuple(notices))


def evaluate_attempt(config: AttemptConfig, fetch: RepoJsonFetcher) -> AttemptVerdict:
    """Evaluate all jobs in `config`'s run attempt and return errors/notices."""
    jobs_path = f"actions/runs/{config.run_id}/attempts/{config.attempt}/jobs"
    jobs = paginate_items(jobs_path, parse_jobs_page, fetch)
    errors: list[str] = []
    notices: list[str] = []
    if not jobs:
        errors.append(f"No jobs returned for run {config.run_id} attempt {config.attempt}")
        return AttemptVerdict(tuple(errors), tuple(notices))

    cancelled_jobs: list[WorkflowJob] = []
    for job in jobs:
        if job.conclusion in HARD_FAILURES:
            errors.append(
                f"{job.name}: {job.conclusion.to_wire()} "
                f"(run {config.run_id} attempt {config.attempt}; {job.html_url})"
            )
        elif job.conclusion is JobConclusion.CANCELLED:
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


def main(env: Mapping[str, str] | None = None) -> int:
    """CLI entrypoint for `python -m ci.ci_ok_attempt`."""
    config = config_from_env(os.environ if env is None else env)
    verdict = evaluate_attempt(
        config,
        RepoFetcher(config),
    )
    for notice in verdict.notices:
        print(f"::notice::{notice}")
    for error in verdict.errors:
        print(f"::error::{error}")
    return 0 if verdict.ok else 1


if __name__ == "__main__":
    sys.exit(main())
