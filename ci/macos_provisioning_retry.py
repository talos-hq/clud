"""Detect zero-step GitHub hosted provisioning cancellations and gate retries (#3423).

When GitHub's hosted macOS pool hits capacity limits, jobs cancel at ~15m 01s
with `runner_name == ""` and `steps == []` (zero steps executed) and the check-run
annotation:
    `The job was not acquired by Runner of type hosted even after multiple attempts`

Auto Release must distinguish these unstarted provisioning cancellations from
real binary/installer test failures:
- Real failures (`runner_name != ""` or `len(steps) > 0`) trigger immediate
  `rollback-public` with zero retry delay.
- Zero-step provisioning cancellations are eligible for bounded retry before
  triggering `rollback-public`.
"""

from __future__ import annotations

import argparse
import json
import os
import sys
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from ci.release_wire import parse_int

PROVISIONING_ANNOTATION_NEEDLES: tuple[str, ...] = (
    "was not acquired by runner of type hosted",
    "due to capacity constraints",
)


class JobConclusion(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    SKIPPED = "skipped"
    PENDING = "pending"
    OTHER = "other"


@dataclass(frozen=True)
class JobStep:
    name: str | None
    conclusion: JobConclusion


@dataclass(frozen=True)
class HostedJob:
    """One Actions job; ``conclusion_text`` is GitHub's wording for reports."""

    job_id: int | None
    name: str
    runner_name: str
    conclusion: JobConclusion
    conclusion_text: str
    steps: tuple[JobStep, ...]


@dataclass(frozen=True)
class CheckAnnotations:
    """Annotation messages of one check run."""

    messages: tuple[str, ...]


@dataclass(frozen=True)
class AcceptanceGate:
    """`needs` results of the released acceptance and its retry.

    The ``*_text`` fields repeat the workflow's raw values in the failure message.
    """

    initial: JobConclusion
    initial_text: str
    retry: JobConclusion
    retry_text: str
    retry_eligible: bool
    retry_eligible_text: str


def parse_conclusion(raw: object) -> JobConclusion:
    """Classify a job, step, or `needs` result; null means still running."""
    if raw is None:
        return JobConclusion.PENDING
    known = (item for item in JobConclusion if item is not JobConclusion.PENDING)
    return next((item for item in known if item.value == raw), JobConclusion.OTHER)


def parse_step(raw: object) -> JobStep:
    """Decode one job step."""
    step = raw if isinstance(raw, Mapping) else {}
    name = step.get("name")
    return JobStep(
        name=name if isinstance(name, str) else None,
        conclusion=parse_conclusion(step.get("conclusion")),
    )


def parse_job(raw: object) -> HostedJob:
    """Decode one job of a workflow run attempt."""
    if not isinstance(raw, Mapping):
        raise ValueError("workflow job must be a mapping")
    steps = raw.get("steps") or []
    if not isinstance(steps, list):
        raise ValueError("workflow job steps must be a list")
    return HostedJob(
        job_id=parse_int(raw.get("id")),
        name=str(raw.get("name") or ""),
        runner_name=str(raw.get("runner_name") or "").strip(),
        conclusion=parse_conclusion(raw.get("conclusion")),
        conclusion_text=str(raw.get("conclusion")),
        steps=tuple(map(parse_step, steps)),
    )


def parse_jobs(raw: bytes) -> list[HostedJob]:
    """Decode one page of jobs; a page without a job list is empty."""
    payload: object = json.loads(raw)
    rows = payload.get("jobs") if isinstance(payload, Mapping) else None
    return [parse_job(row) for row in rows] if isinstance(rows, list) else []


def parse_annotations(raw: bytes) -> CheckAnnotations | None:
    """Decode a check run's annotation messages; None when it is not a list."""
    rows: object = json.loads(raw)
    if not isinstance(rows, list):
        return None
    return CheckAnnotations(
        tuple(str(row.get("message", "")) if isinstance(row, Mapping) else "" for row in rows)
    )


def parse_acceptance_gate(
    initial_result: str, retry_eligible: str, retry_result: str
) -> AcceptanceGate:
    """Decode the acceptance gate's workflow arguments."""
    return AcceptanceGate(
        initial=parse_conclusion(initial_result),
        initial_text=initial_result,
        retry=parse_conclusion(retry_result),
        retry_text=retry_result,
        retry_eligible=retry_eligible == "true",
        retry_eligible_text=retry_eligible,
    )


@dataclass(frozen=True)
class ProvisioningDiagnosis:
    """Result of inspecting failed/cancelled jobs in a workflow run attempt."""

    provisioning_cancellations: tuple[str, ...]
    real_failures: tuple[str, ...]

    @property
    def retry_eligible(self) -> bool:
        return bool(self.provisioning_cancellations) and not self.real_failures


@dataclass(frozen=True)
class RetryDecision:
    """Bounded retry decision for post-promotion release acceptance."""

    should_retry: bool
    should_rollback: bool
    detail: str

    @property
    def reason(self) -> str:
        return self.detail


def _matches_provisioning_annotations(annotations: CheckAnnotations | None) -> bool:
    if annotations is None or not annotations.messages:
        return True
    messages = [message.lower() for message in annotations.messages]
    return any(
        needle in message for message in messages for needle in PROVISIONING_ANNOTATION_NEEDLES
    )


def is_zero_step_provisioning_cancellation(
    job: HostedJob, annotations: CheckAnnotations | None = None
) -> bool:
    """True iff `job` failed/cancelled before acquiring any runner or running any step."""
    if job.conclusion not in (JobConclusion.CANCELLED, JobConclusion.FAILURE):
        return False
    if job.runner_name or job.steps:
        return False
    return _matches_provisioning_annotations(annotations)


_MAC_PROBE = "Public released native install on macos-15"
_AGGREGATE = "Installer acceptance aggregate"
_COVERAGE = "Reject missing, skipped, or failed coverage"


def _dependent_coverage(job: HostedJob, provisioning: list[str]) -> bool:
    """The coverage step checks the Mac result before examining evidence.

    A missing Mac necessarily fails this step. A second attempt must still
    pass the whole matrix and aggregate. Setup and download failures stand.
    """
    parent, _, leaf = job.name.rpartition(" / ")
    if not parent or leaf != _AGGREGATE or job.conclusion is not JobConclusion.FAILURE:
        return False
    if f"{parent} / {_MAC_PROBE}" not in provisioning:
        return False
    failures = [step.name for step in job.steps if step.conclusion is JobConclusion.FAILURE]
    return failures == [_COVERAGE]


def classify_jobs(
    jobs: Sequence[HostedJob],
    *,
    scope_prefix: str = "",
    annotations_by_job_id: dict[int, CheckAnnotations] | None = None,
) -> ProvisioningDiagnosis:
    """Partition non-passing jobs into zero-step provisioning cancellations vs real failures."""
    provisioning: list[str] = []
    failed: list[HostedJob] = []
    ann_map = annotations_by_job_id or {}
    for job in jobs:
        if scope_prefix and not job.name.startswith(scope_prefix):
            continue
        if job.conclusion in (
            JobConclusion.SUCCESS,
            JobConclusion.SKIPPED,
            JobConclusion.PENDING,
        ):
            continue
        annotations = ann_map.get(job.job_id) if job.job_id is not None else None
        if is_zero_step_provisioning_cancellation(job, annotations):
            provisioning.append(job.name)
        else:
            failed.append(job)
    # The API may return the aggregate before the unassigned host.
    real = [
        f"{job.name} ({job.conclusion_text})"
        for job in failed
        if not _dependent_coverage(job, provisioning)
    ]
    return ProvisioningDiagnosis(
        provisioning_cancellations=tuple(provisioning),
        real_failures=tuple(real),
    )


def decide_retry(
    diagnosis: ProvisioningDiagnosis, *, attempt: int, max_attempts: int = 2
) -> RetryDecision:
    """Decide whether to retry a zero-step provisioning failure or proceed to rollback."""
    if diagnosis.real_failures:
        joined = ", ".join(diagnosis.real_failures)
        return RetryDecision(
            should_retry=False,
            should_rollback=True,
            detail=f"real acceptance failure(s): {joined}",
        )
    if not diagnosis.provisioning_cancellations:
        return RetryDecision(
            should_retry=False,
            should_rollback=True,
            detail="no zero-step provisioning cancellations detected; failing closed",
        )
    if attempt >= max_attempts:
        return RetryDecision(
            should_retry=False,
            should_rollback=True,
            detail=(
                f"bounded provisioning retry budget exhausted (attempt {attempt}/{max_attempts})"
            ),
        )
    joined = ", ".join(diagnosis.provisioning_cancellations)
    return RetryDecision(
        should_retry=True,
        should_rollback=False,
        detail=f"zero-step hosted provisioning cancellation(s): {joined}",
    )


def _github_get(repo: str, path: str, token: str) -> bytes:
    request = Request(
        f"https://api.github.com/repos/{repo}/{path}",
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
            "User-Agent": "clud-macos-provisioning-retry",
        },
    )
    with urlopen(request, timeout=60) as response:
        return response.read()


def _fetch_attempt_jobs(repo: str, run_id: str, attempt: int, token: str) -> list[HostedJob]:
    jobs: list[HostedJob] = []
    for page in range(1, 11):
        rows = parse_jobs(
            _github_get(
                repo,
                f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page={page}",
                token,
            )
        )
        jobs.extend(rows)
        if len(rows) < 100:
            break
    return jobs


def _fetch_annotations(repo: str, jobs: list[HostedJob], token: str) -> dict[int, CheckAnnotations]:
    result: dict[int, CheckAnnotations] = {}
    for job in jobs:
        job_id = job.job_id
        if job_id is None or not is_zero_step_provisioning_cancellation(job):
            continue
        try:
            annotations = parse_annotations(
                _github_get(repo, f"check-runs/{job_id}/annotations", token)
            )
        except (HTTPError, URLError, ValueError):
            continue
        if annotations is not None:
            result[job_id] = annotations
    return result


def _emit_outputs(path: Path | None, values: dict[str, str]) -> None:
    lines = [f"{key}={value}" for key, value in values.items()]
    if path is not None:
        with path.open("a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    for line in lines:
        print(line)


def inspect_command(
    repo: str,
    run_id: str,
    attempt: int,
    scope_prefix: str,
    max_attempts: int,
    github_output: Path | None,
) -> int:
    """Inspect a failed run attempt and emit `retry_eligible=true|false`."""
    token = os.environ.get("GH_TOKEN") or os.environ.get("GITHUB_TOKEN") or ""
    if not token or not repo:
        _emit_outputs(
            github_output,
            {
                "retry_eligible": "false",
                "reason": "missing GH_TOKEN or GITHUB_REPOSITORY; failing closed",
            },
        )
        return 0
    try:
        jobs = _fetch_attempt_jobs(repo, run_id, attempt, token)
        annotations = _fetch_annotations(repo, jobs, token)
    except (HTTPError, URLError, ValueError) as exc:
        _emit_outputs(
            github_output,
            {
                "retry_eligible": "false",
                "reason": f"failed to inspect run jobs ({exc}); failing closed",
            },
        )
        return 0

    diagnosis = classify_jobs(jobs, scope_prefix=scope_prefix, annotations_by_job_id=annotations)
    decision = decide_retry(diagnosis, attempt=attempt, max_attempts=max_attempts)
    _emit_outputs(
        github_output,
        {
            "retry_eligible": "true" if decision.should_retry else "false",
            "provisioning_cancellations": str(len(diagnosis.provisioning_cancellations)),
            "real_failures": str(len(diagnosis.real_failures)),
            "reason": decision.reason.replace("\n", " "),
        },
    )
    return 0


def gate_command(gate: AcceptanceGate) -> int:
    """Final release acceptance verdict after optional zero-step provisioning retry."""
    if gate.initial is JobConclusion.SUCCESS:
        print("Released acceptance passed on initial attempt.")
        return 0
    if gate.retry_eligible and gate.retry is JobConclusion.SUCCESS:
        print(
            "Released acceptance passed on provisioning-cancellation retry; no rollback required."
        )
        return 0
    print(
        f"::error::Released acceptance did not succeed "
        f"(initial={gate.initial_text!r}, retry_eligible={gate.retry_eligible_text!r}, "
        f"retry={gate.retry_text!r}); triggering rollback.",
        file=sys.stderr,
    )
    return 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    sub = parser.add_subparsers(dest="command", required=True)

    inspect_p = sub.add_parser("inspect")
    inspect_p.add_argument("--repo", default=os.environ.get("GITHUB_REPOSITORY", ""))
    inspect_p.add_argument("--run-id", required=True)
    inspect_p.add_argument("--attempt", type=int, default=1)
    inspect_p.add_argument("--scope", default="")
    inspect_p.add_argument("--max-attempts", type=int, default=2)
    inspect_p.add_argument("--github-output", type=Path, default=None)

    gate_p = sub.add_parser("gate")
    gate_p.add_argument("--initial-result", required=True)
    gate_p.add_argument("--retry-eligible", default="false")
    gate_p.add_argument("--retry-result", default="skipped")

    args = parser.parse_args(argv)
    if args.command == "inspect":
        return inspect_command(
            args.repo,
            args.run_id,
            args.attempt,
            args.scope,
            args.max_attempts,
            args.github_output,
        )
    return gate_command(
        parse_acceptance_gate(args.initial_result, args.retry_eligible, args.retry_result)
    )


if __name__ == "__main__":
    sys.exit(main())
