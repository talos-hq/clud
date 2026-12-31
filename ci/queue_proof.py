# pyright: strict
"""Check the queue evidence independently of the planning job on a main push."""

from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
from dataclasses import dataclass, replace
from datetime import UTC, datetime, timedelta
from enum import Enum
from typing import cast

from ci.ci_ok_attempt import (
    JobConclusion,
    RepoFetcher,
    RepoJsonFetcher,
    WorkflowJob,
    config_from_env,
    paginate_items,
    parse_job,
    parse_jobs_page,
)
from ci.ci_types import JsonObject, parse_object
from ci.workflow_plan_dsl import WorkflowEvent


class QueueJobName(Enum):
    """The checks a merge-group run must have passed, as GitHub names them."""

    RUST = "queue-rust"
    PYTHON = "queue-python"
    POLICY = "queue-policy"
    CI_OK = "CI OK"


def parse_queue_job_name(raw: object) -> QueueJobName | None:
    return next((known for known in QueueJobName if known.value == raw), None)


@dataclass(frozen=True)
class QueueJob:
    name: QueueJobName
    job_id: int


@dataclass(frozen=True)
class ReuseProof:
    """The reuse evidence `ci-lint` records for a push to main.

    `jobs` is None when the document carries no job list.
    """

    reuse: bool = False
    event_name: WorkflowEvent | None = None
    event: WorkflowEvent | None = None
    ref: str | None = None
    sha: str | None = None
    proving_sha: str | None = None
    run_id: int | None = None
    jobs: tuple[WorkflowJob, ...] | None = None


@dataclass(frozen=True)
class QueueRun:
    event: WorkflowEvent
    conclusion: JobConclusion
    head_sha: str | None
    path: str | None
    head_repository: str | None


def parse_proof_job(raw: object) -> WorkflowJob:
    row = parse_object(raw)
    return replace(parse_job(row), job_id=row.integer("job_id"))


def parse_reuse_proof(raw: object) -> ReuseProof:
    """Decode reuse evidence; a payload of another shape proves nothing."""
    doc = parse_object(raw)
    fields = doc.members
    jobs = fields.get("jobs")
    return ReuseProof(
        reuse=fields.get("reuse") is True,
        event_name=WorkflowEvent.from_wire(fields["event_name"])
        if "event_name" in fields
        else None,
        event=WorkflowEvent.from_wire(fields["event"]) if "event" in fields else None,
        ref=doc.text("ref"),
        sha=doc.text("sha"),
        proving_sha=doc.text("proving_sha"),
        run_id=doc.integer("run_id"),
        jobs=tuple(parse_proof_job(row) for row in cast(list[object], jobs))
        if isinstance(jobs, list)
        else None,
    )


def parse_reuse_document(text: str) -> ReuseProof:
    return parse_reuse_proof(json.loads(text))


def parse_queue_run(raw: JsonObject) -> QueueRun:
    return QueueRun(
        event=WorkflowEvent.from_wire(raw.members.get("event")),
        conclusion=JobConclusion.from_wire(raw.members.get("conclusion")),
        head_sha=raw.text("head_sha"),
        path=raw.text("path"),
        head_repository=raw.child("head_repository").text("full_name"),
    )


def _queue_job_ids(rows: Sequence[WorkflowJob], run_id: int, *, live: bool) -> frozenset[QueueJob]:
    ids: dict[QueueJobName, int] = {}
    for row in rows:
        name = parse_queue_job_name(row.name)
        if name is None:
            if live:
                continue
            raise ValueError("unexpected queue job")
        if (
            row.job_id is None
            or row.job_id <= 0
            or row.run_id != run_id
            or row.conclusion is not JobConclusion.SUCCESS
            or name in ids
            or row.job_id in ids.values()
        ):
            raise ValueError(f"invalid or duplicate queue job {row.name}")
        ids[name] = row.job_id
    if ids.keys() != set(QueueJobName):
        raise ValueError("incomplete queue proof")
    return frozenset(QueueJob(name, job_id) for name, job_id in ids.items())


def verify_queue_proof(
    proof: ReuseProof, sha: str, repo: str, fetch: RepoJsonFetcher, now: datetime
) -> None:
    """Bind all four queue results to one current, successful merge-group run."""
    run_id = proof.run_id
    if run_id is None or run_id <= 0 or proof.jobs is None:
        raise ValueError("missing queue run or jobs")
    expected = _queue_job_ids(proof.jobs, run_id, live=False)
    path = f"actions/runs/{run_id}"
    run = fetch(path, parse_queue_run)
    if (
        run.event is not WorkflowEvent.MERGE_GROUP
        or run.head_sha != sha
        or run.conclusion is not JobConclusion.SUCCESS
        or run.path != ".github/workflows/ci.yml"
        or run.head_repository != repo
    ):
        raise ValueError("queue workflow or merge commit mismatch")
    jobs = paginate_items(f"{path}/jobs?filter=latest", parse_jobs_page, fetch)
    if _queue_job_ids(jobs, run_id, live=True) != expected:
        raise ValueError("queue job IDs changed")
    for job in jobs:
        # CI OK checks which suites were required by the queue plan. Confirm
        # every executed job, including each selected native and Linux shard.
        if job.conclusion is not JobConclusion.SKIPPED:
            if job.run_id != run_id or job.conclusion is not JobConclusion.SUCCESS:
                raise ValueError("unsuccessful or mismatched queue job")
            age = now - datetime.fromisoformat(str(job.completed_at))
            if job.head_sha != sha or not timedelta() <= age <= timedelta(hours=12):
                raise ValueError("expired or mismatched queue job")


def verify_main_reuse(proof: ReuseProof, sha: str, env: Mapping[str, str]) -> None:
    config = config_from_env(env)
    verify_queue_proof(
        proof,
        sha,
        config.repo,
        RepoFetcher(config),
        datetime.now(UTC),
    )
