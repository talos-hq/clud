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
from dataclasses import dataclass
from pathlib import Path
from typing import TypedDict, cast
from urllib.error import HTTPError, URLError
from urllib.request import Request, urlopen

from ci.ci_types import JsonValue


class JobAnnotations(dict[int, list[dict[str, JsonValue]]]):
    """Mapping from GitHub check-run ID to its annotation objects."""


PROVISIONING_ANNOTATION_NEEDLES: tuple[str, ...] = (
    "was not acquired by runner of type hosted",
    "due to capacity constraints",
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


def _matches_provisioning_annotations(annotations: list[dict] | None) -> bool:
    if not annotations:
        return True
    messages = [str(item.get("message", "")).lower() for item in annotations]
    return any(
        needle in message for message in messages for needle in PROVISIONING_ANNOTATION_NEEDLES
    )


def is_zero_step_provisioning_cancellation(
    job: dict, annotations: list[dict] | None = None
) -> bool:
    """True iff `job` failed/cancelled before acquiring any runner or running any step."""
    if job.get("conclusion") not in ("cancelled", "failure"):
        return False
    runner_name = str(job.get("runner_name") or "").strip()
    steps = job.get("steps") or []
    if runner_name or len(steps) > 0:
        return False
    return _matches_provisioning_annotations(annotations)


_MAC_PROBE = "Public released native install on macos-15"
_AGGREGATE = "Installer acceptance aggregate"
_COVERAGE = "Reject missing, skipped, or failed coverage"
_FAILED = "failure"


class _Step(TypedDict, total=False):
    name: str
    conclusion: str | None


class _Job(_Step, total=False):
    steps: list[_Step]


def _dependent_coverage(job: _Job, provisioning: list[str]) -> bool:
    """The coverage step checks the Mac result before examining evidence.

    A missing Mac necessarily fails this step. A second attempt must still
    pass the whole matrix and aggregate. Setup and download failures stand.
    """
    parent, _, leaf = str(job.get("name") or "").rpartition(" / ")
    if not parent or leaf != _AGGREGATE or job.get("conclusion") != _FAILED:
        return False
    if f"{parent} / {_MAC_PROBE}" not in provisioning:
        return False
    failures = [
        step.get("name") for step in job.get("steps") or [] if step.get("conclusion") == _FAILED
    ]
    return failures == [_COVERAGE]


def classify_jobs(
    jobs: list[dict],
    *,
    scope_prefix: str = "",
    annotations_by_job_id: dict[int, list[dict]] | None = None,
) -> ProvisioningDiagnosis:
    """Partition non-passing jobs into zero-step provisioning cancellations vs real failures."""
    provisioning: list[str] = []
    failed: list[_Job] = []
    ann_map = annotations_by_job_id or {}
    for job in jobs:
        name = str(job.get("name") or "")
        if scope_prefix and not name.startswith(scope_prefix):
            continue
        conclusion = job.get("conclusion")
        if conclusion in ("success", "skipped", None):
            continue
        job_id = job.get("id")
        annotations = ann_map.get(job_id) if isinstance(job_id, int) else None
        if is_zero_step_provisioning_cancellation(job, annotations):
            provisioning.append(name)
        else:
            failed.append(cast(_Job, job))
    # The API may return the aggregate before the unassigned host.
    real = [
        f"{job.get('name') or ''} ({job.get('conclusion')})"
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


def _github_get(repo: str, path: str, token: str) -> object:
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
        return json.load(response)


def _fetch_attempt_jobs(repo: str, run_id: str, attempt: int, token: str) -> list[dict]:
    jobs: list[dict] = []
    for page in range(1, 11):
        payload = _github_get(
            repo,
            f"actions/runs/{run_id}/attempts/{attempt}/jobs?per_page=100&page={page}",
            token,
        )
        rows = payload.get("jobs", []) if isinstance(payload, dict) else []
        jobs.extend(rows)
        if len(rows) < 100:
            break
    return jobs


def _fetch_annotations(repo: str, jobs: list[dict], token: str) -> JobAnnotations:
    result = JobAnnotations()
    for job in jobs:
        job_id = job.get("id")
        if not isinstance(job_id, int) or not is_zero_step_provisioning_cancellation(job):
            continue
        try:
            payload = _github_get(repo, f"check-runs/{job_id}/annotations", token)
        except (HTTPError, URLError, ValueError):
            continue
        if isinstance(payload, list):
            result[job_id] = payload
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


def gate_command(initial_result: str, retry_eligible: str, retry_result: str) -> int:
    """Final release acceptance verdict after optional zero-step provisioning retry."""
    if initial_result == "success":
        print("Released acceptance passed on initial attempt.")
        return 0
    if retry_eligible == "true" and retry_result == "success":
        print(
            "Released acceptance passed on provisioning-cancellation retry; no rollback required."
        )
        return 0
    print(
        f"::error::Released acceptance did not succeed "
        f"(initial={initial_result!r}, retry_eligible={retry_eligible!r}, "
        f"retry={retry_result!r}); triggering rollback.",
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
    return gate_command(args.initial_result, args.retry_eligible, args.retry_result)


if __name__ == "__main__":
    sys.exit(main())
