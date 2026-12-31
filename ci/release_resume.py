"""Resume acceptance of immutable public prerelease bytes after a harness repair."""

from __future__ import annotations

import argparse
import json
import os
from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from ci.public_release import (
    PrereleaseSnapshot,
    Release,
    api,
    asset_snapshot,
    load,
    release_by_tag,
    require_prior_public,
)
from ci.release_wire import (
    WorkflowEvent,
    parse_required_str,
    parse_str,
    parse_workflow_event,
)

REQUIRED = {
    "Exact SHA full CI / CI OK": 1,
    "Build wheels (": 6,
    "Build static musl clud (": 2,
    "Install-smoke release wheels (": 2,
    "Verify Authenticode (": 2,
    "Sign macOS (": 2,
    "Notarize, package, and attest macOS release": 1,
    "Execute release static musl ARM64": 1,
    "Attach versioned public candidate catalog": 1,
    "Verify anonymous final bytes and prerelease asset identity": 1,
}


class RunStatus(Enum):
    COMPLETED = "completed"
    OTHER = "other"


class Conclusion(Enum):
    SUCCESS = "success"
    FAILURE = "failure"
    OTHER = "other"


class Ancestry(Enum):
    """GitHub compare `status`; only these two keep the source an ancestor."""

    AHEAD = "ahead"
    IDENTICAL = "identical"
    OTHER = "other"


@dataclass(frozen=True)
class WorkflowRun:
    path: str | None
    event: WorkflowEvent
    head_branch: str | None
    head_sha: str | None
    status: RunStatus
    conclusion: Conclusion


@dataclass(frozen=True)
class WorkflowJob:
    name: str
    conclusion: Conclusion


@dataclass(frozen=True)
class Comparison:
    """GitHub compare response; ``files`` is None when the list is missing."""

    merge_base_sha: str | None
    ancestry: Ancestry
    files: tuple[ChangedFile, ...] | None


@dataclass(frozen=True)
class ChangedFile:
    filename: str
    previous_filename: str | None


def parse_conclusion(raw: object) -> Conclusion:
    """Classify a run or job conclusion; null means it has not finished."""
    return next((item for item in Conclusion if item.value == raw), Conclusion.OTHER)


def parse_run(raw: str | bytes) -> WorkflowRun:
    """Decode an Actions workflow run response."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("workflow run payload must be a mapping")
    status = doc.get("status")
    return WorkflowRun(
        path=parse_str(doc.get("path")),
        event=parse_workflow_event(doc.get("event")),
        head_branch=parse_str(doc.get("head_branch")),
        head_sha=parse_str(doc.get("head_sha")),
        status=next((item for item in RunStatus if item.value == status), RunStatus.OTHER),
        conclusion=parse_conclusion(doc.get("conclusion")),
    )


def parse_jobs(raw: str | bytes) -> list[WorkflowJob]:
    """Decode one page of an Actions run's jobs."""
    doc: object = json.loads(raw)
    rows = doc.get("jobs") if isinstance(doc, Mapping) else None
    if not isinstance(rows, list) or not all(isinstance(row, Mapping) for row in rows):
        raise ValueError("workflow job list is unavailable")
    return [
        WorkflowJob(
            name=parse_str(row.get("name")) or "",
            conclusion=parse_conclusion(row.get("conclusion")),
        )
        for row in rows
    ]


def parse_changed_file(raw: object) -> ChangedFile:
    """Decode one changed file; an unnamed one cannot prove anything."""
    if not isinstance(raw, Mapping):
        raise ValueError("changed file must be a mapping")
    return ChangedFile(
        filename=parse_required_str(raw.get("filename"), "changed file name"),
        previous_filename=parse_str(raw.get("previous_filename")),
    )


def parse_comparison(raw: str | bytes) -> Comparison:
    """Decode a GitHub compare response."""
    doc: object = json.loads(raw)
    if not isinstance(doc, Mapping):
        raise ValueError("comparison payload must be a mapping")
    base, status, files = doc.get("merge_base_commit"), doc.get("status"), doc.get("files")
    return Comparison(
        merge_base_sha=parse_str(base.get("sha")) if isinstance(base, Mapping) else None,
        ancestry=next((item for item in Ancestry if item.value == status), Ancestry.OTHER),
        files=tuple(map(parse_changed_file, files)) if isinstance(files, list) else None,
    )


def require_run(run: WorkflowRun, jobs: list[WorkflowJob], tag: str, sha: str) -> None:
    """Require the original tag build and every prepublication proof."""
    if (
        run.path != ".github/workflows/auto-release.yml"
        or run.event not in (WorkflowEvent.PUSH, WorkflowEvent.WORKFLOW_DISPATCH)
        or run.head_branch != tag
        or run.head_sha != sha
        or run.status is not RunStatus.COMPLETED
        or run.conclusion is not Conclusion.FAILURE
    ):
        raise ValueError("resume requires a completed failed release run for the unchanged tag")
    # Reusable build workflows report a separate runner selection job. Only
    # the jobs that actually build the artifacts are release proof.
    builds = ("Build wheels (", "Build static musl clud (")
    proof_jobs = [
        job
        for job in jobs
        if not (
            job.name.startswith(builds)
            and job.name.partition(" / ")[2].startswith("Select runner (")
        )
    ]
    for prefix, count in REQUIRED.items():
        rows = [job for job in proof_jobs if job.name.startswith(prefix)]
        if len(rows) != count or any(job.conclusion is not Conclusion.SUCCESS for job in rows):
            raise ValueError(f"original release proof is incomplete: {prefix}")


def validate_run(run_id: str, tag: str, sha: str) -> None:
    if (
        not run_id.isdecimal()
        or int(run_id) <= 0
        or parse_workflow_event(os.environ.get("GITHUB_EVENT_NAME"))
        is not WorkflowEvent.WORKFLOW_DISPATCH
        or os.environ.get("GITHUB_REF") != "refs/heads/main"
    ):
        raise ValueError("resume must be dispatched from main with a positive original run ID")
    run = parse_run(api(f"actions/runs/{run_id}"))
    jobs: list[WorkflowJob] = []
    for page in range(1, 11):
        rows = parse_jobs(api(f"actions/runs/{run_id}/jobs?filter=latest&per_page=100&page={page}"))
        jobs.extend(rows)
        if len(rows) < 100:
            break
    else:
        raise ValueError("release job list exceeded the bounded proof limit")
    require_run(run, jobs, tag, sha)


def require_snapshot(release: Release, snapshot: PrereleaseSnapshot, tag: str) -> None:
    if (
        release.tag_name != tag
        or snapshot.tag != tag
        or release.release_id != snapshot.release_id
        or release.draft
        or release.prerelease is not True
        or asset_snapshot(release) != snapshot.assets
    ):
        raise ValueError("public prerelease identity or bytes changed since the original proof")


def require_recovery_changes(paths: list[str]) -> None:
    allowed = ("ci/", ".github/workflows/", ".github/actions/", "tests/", "docs/")
    # These independently refreshed data files are not read from the harness:
    # full CI and all shipped artifacts still use the immutable original tag.
    model_data = {
        "crates/clud-bin/assets/codex-models.json",
        "crates/clud-bin/assets/openrouter-catalog.json",
        "crates/clud-bin/assets/server-settings.json",
        "models/selection-policy.json",
    }
    # The Pages verifier checks generated output. It changes neither the
    # catalog schema nor the bytes installed by the release.
    verifier = "installer/verify_site.py"
    if any(
        path != verifier and path not in model_data and not path.startswith(allowed)
        for path in paths
    ):
        raise ValueError("production inputs changed since the immutable release tag")


def validate_harness(source_sha: str, harness_sha: str) -> None:
    comparison = parse_comparison(api(f"compare/{source_sha}...{harness_sha}"))
    files = comparison.files
    if (
        comparison.merge_base_sha != source_sha
        or comparison.ancestry is Ancestry.OTHER
        or files is None
        or len(files) >= 300
    ):
        raise ValueError("harness ancestry or complete changed-file proof is unavailable")
    paths: list[str] = []
    for row in files:
        paths.append(row.filename)
        if row.previous_filename:
            paths.append(row.previous_filename)
    require_recovery_changes(paths)


def require_same_proof(original: PrereleaseSnapshot, current: PrereleaseSnapshot) -> None:
    if original != current:
        raise ValueError("fresh anonymous proof differs from the original asset identity")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("tag")
    parser.add_argument("snapshot", type=Path)
    parser.add_argument("--current-snapshot", type=Path)
    args = parser.parse_args()
    snapshot = load(args.snapshot)
    if args.current_snapshot:
        require_same_proof(snapshot.candidate, load(args.current_snapshot).candidate)
    require_snapshot(release_by_tag(args.tag), snapshot.candidate, args.tag)
    require_prior_public(snapshot.prior)


if __name__ == "__main__":
    main()
