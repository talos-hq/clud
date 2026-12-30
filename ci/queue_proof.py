# pyright: strict
"""Check the queue evidence independently of the planning job on a main push."""

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from datetime import UTC, datetime, timedelta

from ci.ci_ok_attempt import (
    ApiObject,
    RepoJsonFetcher,
    as_api_object,
    config_from_env,
    fetch_repo_json,
    paginate_items,
)
from ci.workflow_plan_dsl import NeedResult, WorkflowEvent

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
    proof = as_api_object(evidence)
    run_id = proof.get("run_id")
    rows = proof.get("jobs")
    if type(run_id) is not int or run_id <= 0 or not isinstance(rows, list):
        raise ValueError("missing queue run or jobs")
    expected = _queue_job_ids([as_api_object(item) for item in rows], run_id, live=False)
    path = f"actions/runs/{run_id}"
    run = as_api_object(fetch(path))
    if (
        WorkflowEvent(run.get("event")) is not WorkflowEvent.MERGE_GROUP
        or run.get("head_sha") != sha
        or NeedResult(run.get("conclusion")) is not NeedResult.SUCCESS
        or run.get("path") != ".github/workflows/ci.yml"
        or as_api_object(run.get("head_repository")).get("full_name") != repo
    ):
        raise ValueError("queue workflow or merge commit mismatch")
    jobs = paginate_items(f"{path}/jobs?filter=latest", "jobs", fetch)
    if _queue_job_ids(jobs, run_id, live=True) != expected:
        raise ValueError("queue job IDs changed")
    for job in jobs:
        # CI OK checks which suites were required by the queue plan. Confirm
        # every executed job, including each selected native and Linux shard.
        result = NeedResult(job.get("conclusion"))
        if result is not NeedResult.SKIPPED:
            if job.get("run_id") != run_id or result is not NeedResult.SUCCESS:
                raise ValueError("unsuccessful or mismatched queue job")
            age = now - datetime.fromisoformat(str(job.get("completed_at")))
            if job.get("head_sha") != sha or not timedelta() <= age <= timedelta(hours=12):
                raise ValueError("expired or mismatched queue job")


def verify_main_reuse(evidence: object, sha: str, env: Mapping[str, str]) -> None:
    config = config_from_env(env)
    verify_queue_proof(
        evidence, sha, config.repo, lambda path: fetch_repo_json(config, path), datetime.now(UTC)
    )
