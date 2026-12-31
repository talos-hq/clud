#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = ["running-process==4.10.1"]
# ///
# managed-by: clud
"""Scan recent GitHub Actions runs via ghd and cluster recurring CI failures.

  "$CLUD_EXE" tool run github/ci_flake_scan.py -- --repo OWNER/REPO [--workflow ci.yml] [--limit 15]
  "$CLUD_EXE" tool run github/ci_flake_scan.py -- --repo OWNER/REPO --branch main --json

Queries recent workflow runs and non-green jobs through ``ghd gh`` when ``ghd``
is on PATH (falling back to ``gh`` when ``ghd`` is absent), groups failures,
cancellations, timeouts, and zero-step/startup_failure anomalies by normalized
job name and conclusion, and emits a bounded summary with exact follow-up
commands for ``github/ci_failure_report.py``.

Exit codes:
  0  scan completed (whether or not recurring clusters were found)
  1  usage error or GitHub/ghd query failure
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import sys
from collections import defaultdict
from dataclasses import dataclass, field
from enum import Enum
from typing import TypeAlias, TypedDict

from running_process import PIPE, RunningProcess, TimeoutExpired

GH_TIMEOUT = 30.0
DEFAULT_LIMIT = 15
MAX_LIMIT = 50
DEFAULT_MAX_CLUSTERS = 15
MAX_CLUSTERS = 50
DEFAULT_MIN_COUNT = 2
MAX_OUTPUT_BYTES = 8192
MAX_JSON_BYTES = 16384
MAX_JOB_COL = 46

REPO_RE = re.compile(r"^(?:[A-Za-z0-9_.:-]+/)?[A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+$")
ORIGIN_RE = re.compile(r"github\.com[:/]([A-Za-z0-9_.-]+/[A-Za-z0-9_.-]+?)(?:\.git)?$")

SHARD_PATTERNS = (
    re.compile(
        r"\s*\((?P<shard>[A-Za-z_-]*\d+\s*(?:of|/)\s*\d+|shard[-_\s]*\d+(?:\s*(?:of|/)\s*\d+)?)\)\s*$",
        re.IGNORECASE,
    ),
    re.compile(
        r"\s*\[(?P<shard>[A-Za-z_-]*\d+\s*(?:of|/)\s*\d+|shard[-_\s]*\d+(?:\s*(?:of|/)\s*\d+)?)\]\s*$",
        re.IGNORECASE,
    ),
    re.compile(
        r"\s*[-/]\s*(?P<shard>shard[-_\s]*\d+(?:\s*(?:of|/)\s*\d+)?)\s*$",
        re.IGNORECASE,
    ),
)

# GitHub's own text, decoded once by the `parse_*` functions.
WireSpelling: TypeAlias = str

RUN_LIST_FIELDS = (
    "databaseId,workflowName,displayTitle,status,conclusion,createdAt,headBranch,event"
)
RUN_VIEW_FIELDS = "databaseId,workflowName,status,conclusion,createdAt,jobs"


class RunStatus(Enum):
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    COMPLETED = "completed"
    WAITING = "waiting"
    REQUESTED = "requested"
    PENDING = "pending"
    UNKNOWN = "unknown"

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str) -> RunStatus:
        try:
            return cls(value.lower())
        except ValueError:
            return cls.UNKNOWN


class ConclusionKind(Enum):
    SUCCESS = "success"
    NEUTRAL = "neutral"
    SKIPPED = "skipped"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    STALE = "stale"
    OTHER = "other"


NON_GREEN_CONCLUSIONS = frozenset(
    {
        ConclusionKind.FAILURE,
        ConclusionKind.CANCELLED,
        ConclusionKind.TIMED_OUT,
        ConclusionKind.STARTUP_FAILURE,
        ConclusionKind.ACTION_REQUIRED,
        ConclusionKind.STALE,
    }
)


@dataclass(frozen=True)
class Conclusion:
    kind: ConclusionKind
    text: str  # GitHub's word for it, printed back unchanged

    @property
    def non_green(self) -> bool:
        return self.kind in NON_GREEN_CONCLUSIONS


class Backend(Enum):
    GHD = "ghd"
    GH = "gh"

    def to_wire(self) -> str:
        return self.value


def parse_conclusion(raw: WireSpelling | None) -> Conclusion:
    text = raw.lower() if isinstance(raw, str) else ""
    for member in ConclusionKind:
        if member.value == text:
            return Conclusion(member, text)
    return Conclusion(ConclusionKind.OTHER, text)


# `gh run --json` output, unvalidated: a field may be missing or mistyped.
class RunWire(TypedDict, total=False):
    databaseId: int | str
    workflowName: str
    status: WireSpelling
    conclusion: WireSpelling
    createdAt: str
    headBranch: str
    event: str


class StepWire(TypedDict, total=False):
    name: str


class JobWire(TypedDict, total=False):
    databaseId: int | str
    name: str
    conclusion: WireSpelling
    steps: list[StepWire] | None


class RunViewWire(TypedDict, total=False):
    conclusion: WireSpelling
    total_count: int
    jobs: list[JobWire] | None


class ClusterWire(TypedDict):
    job: str
    conclusion: WireSpelling
    runs: int
    hits: int
    max_shards_in_run: int
    zero_step_count: int
    flagged: bool
    flags: list[str]
    latest_run_id: int
    latest_job_id: int | None
    latest_job_name: str
    latest_created_at: str
    run_ids: list[int]
    follow_up: str


class ReportWire(TypedDict):
    repo: str
    workflow: str | None
    branch: str | None
    backend: str
    runs_scanned: int
    non_green_runs: int
    total_clusters: int
    flagged_clusters: int
    truncated: bool
    clusters: list[ClusterWire]


@dataclass(frozen=True)
class RunSummary:
    database_id: int
    workflow_name: str
    status: RunStatus
    conclusion: Conclusion
    created_at: str
    head_branch: str
    event: str


@dataclass(frozen=True)
class JobFailure:
    run_id: int
    job_id: int | None
    workflow_name: str
    raw_name: str
    normalized_name: str
    conclusion: Conclusion
    created_at: str
    zero_step: bool
    shard_label: str | None


@dataclass(frozen=True)
class FailureCluster:
    job: str
    conclusion: Conclusion
    runs: int
    hits: int
    max_shards_in_run: int
    zero_step_count: int
    flagged: bool
    flags: tuple[str, ...]
    latest_run_id: int
    latest_job_id: int | None
    latest_job_name: str
    latest_created_at: str
    run_ids: tuple[int, ...]
    follow_up: str


@dataclass(frozen=True)
class ScanReport:
    repo: str
    workflow: str | None
    branch: str | None
    backend: Backend
    runs_scanned: int
    non_green_runs: int
    flagged_clusters: int
    clusters: list[FailureCluster] = field(default_factory=list)


def clean(text: str) -> str:
    return "".join(ch if ch.isprintable() else " " for ch in text).strip()


def clip(text: str, limit: int) -> str:
    compact = " ".join(clean(text).split())
    return compact if len(compact) <= limit else compact[: max(1, limit - 1)] + "…"


@dataclass(frozen=True)
class BackendSpec:
    backend: Backend
    prefix: tuple[str, ...]


@dataclass(frozen=True)
class NormalizedJob:
    base: str
    shard: str | None


@dataclass(frozen=True)
class ClusterKey:
    normalized_name: str
    conclusion: Conclusion


def resolve_backend() -> BackendSpec:
    """Prefer ``ghd gh`` when ``ghd`` is on PATH, falling back to ``gh``."""
    if shutil.which("ghd"):
        return BackendSpec(backend=Backend.GHD, prefix=("ghd", "gh"))
    return BackendSpec(backend=Backend.GH, prefix=("gh",))


def resolve_repo(explicit: str | None) -> str:
    """Validate explicit ``--repo`` or derive ``OWNER/REPO`` from origin."""
    if explicit is not None:
        candidate = explicit.strip()
        if not REPO_RE.fullmatch(candidate):
            raise ValueError("repository must be OWNER/REPO or HOST/OWNER/REPO")
        return candidate
    try:
        res = RunningProcess.run(
            ["git", "remote", "get-url", "origin"],
            capture_output=True,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=GH_TIMEOUT,
        )
    except (OSError, TimeoutError, TimeoutExpired) as exc:
        raise ValueError(f"--repo OWNER/REPO is required ({exc})") from exc
    if res.returncode != 0:
        raise ValueError("--repo OWNER/REPO is required (no origin remote found)")
    match = ORIGIN_RE.search((res.stdout or "").strip())
    if not match:
        raise ValueError("--repo OWNER/REPO is required (origin is not a GitHub remote)")
    return match.group(1)


def run_gh(prefix: tuple[str, ...] | list[str], args: list[str]) -> str:
    """Execute a ``ghd gh`` or ``gh`` read command and return its JSON stdout."""
    cmd = [*prefix, *args]
    try:
        res = RunningProcess.run(
            cmd,
            capture_output=True,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=GH_TIMEOUT,
        )
    except (OSError, TimeoutError, TimeoutExpired) as exc:
        raise RuntimeError(f"GitHub query failed: {exc}") from exc
    stderr: str = res.stderr or ""
    if "clud: gh read broker: rate-limit reserve" in stderr:
        raise RuntimeError("GitHub broker returned stale data; retry later")
    if res.returncode != 0:
        detail = clean(stderr or (res.stdout or ""))[:500]
        raise RuntimeError(f"GitHub query failed (exit {res.returncode}): {detail}")
    raw = (res.stdout or "").strip()
    if not raw:
        raise RuntimeError("GitHub query returned empty output")
    return raw


def parse_run_list(raw: str) -> list[RunWire]:
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"GitHub query returned invalid JSON: {exc}") from exc


def parse_run_view(raw: str) -> RunViewWire:
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise RuntimeError(f"GitHub query returned invalid JSON: {exc}") from exc


def normalize_job_name(name: str) -> NormalizedJob:
    """Strip trailing shard suffixes while preserving lane/suite qualifiers."""
    trimmed = " ".join(clean(name).split())
    for pattern in SHARD_PATTERNS:
        match = pattern.search(trimmed)
        if match:
            base = trimmed[: match.start()].strip()
            shard = match.group("shard").strip()
            if base:
                return NormalizedJob(base=base, shard=shard)
    return NormalizedJob(base=trimmed or "<unnamed job>", shard=None)


def _as_int(value: int | str | None) -> int | None:
    if isinstance(value, bool):
        return None
    if isinstance(value, int):
        return value
    if isinstance(value, str) and value.isdigit():
        return int(value)
    return None


def _as_str(value: str | None, default: str = "") -> str:
    return value if isinstance(value, str) else default


def parse_runs(raw: str) -> list[RunSummary]:
    payload = parse_run_list(raw)
    if not isinstance(payload, list):
        raise RuntimeError("expected JSON list from run list")
    runs: list[RunSummary] = []
    for item in payload:
        if not isinstance(item, dict):
            continue
        run_id = _as_int(item.get("databaseId"))
        if run_id is None:
            continue
        runs.append(
            RunSummary(
                database_id=run_id,
                workflow_name=_as_str(item.get("workflowName"), "workflow"),
                status=RunStatus.from_wire(_as_str(item.get("status"))),
                conclusion=parse_conclusion(item.get("conclusion")),
                created_at=_as_str(item.get("createdAt")),
                head_branch=_as_str(item.get("headBranch")),
                event=_as_str(item.get("event")),
            )
        )
    return runs


def _run_level_anomaly(run: RunSummary, conclusion: Conclusion) -> JobFailure:
    label = (
        f"{run.workflow_name} (startup_failure)"
        if conclusion.kind is ConclusionKind.STARTUP_FAILURE
        else f"{run.workflow_name} (0 jobs)"
    )
    return JobFailure(
        run_id=run.database_id,
        job_id=None,
        workflow_name=run.workflow_name,
        raw_name=label,
        normalized_name=label,
        conclusion=conclusion,
        created_at=run.created_at,
        zero_step=True,
        shard_label=None,
    )


def _job_has_zero_steps(job: JobWire, conclusion: Conclusion) -> bool:
    if conclusion.kind is ConclusionKind.STARTUP_FAILURE:
        return True
    steps = job.get("steps")
    return isinstance(steps, list) and len(steps) == 0


def extract_failures(run: RunSummary, view_payload: RunViewWire) -> list[JobFailure]:
    """Extract non-green job failures and zero-step/startup_failure anomalies."""
    if not isinstance(view_payload, dict):
        return [_run_level_anomaly(run, run.conclusion)]
    jobs = view_payload.get("jobs")
    total_count = _as_int(view_payload.get("total_count"))
    viewed = parse_conclusion(view_payload.get("conclusion"))
    run_conclusion = viewed if viewed.text else run.conclusion
    if (
        run_conclusion.kind is ConclusionKind.STARTUP_FAILURE
        or total_count == 0
        or not isinstance(jobs, list)
        or len(jobs) == 0
    ):
        return [_run_level_anomaly(run, run_conclusion)]

    failures: list[JobFailure] = []
    for job in jobs:
        if not isinstance(job, dict):
            continue
        conclusion = parse_conclusion(job.get("conclusion"))
        if not conclusion.non_green:
            continue
        raw_name = _as_str(job.get("name"), "<unnamed job>")
        normalized = normalize_job_name(raw_name)
        failures.append(
            JobFailure(
                run_id=run.database_id,
                job_id=_as_int(job.get("databaseId")),
                workflow_name=run.workflow_name,
                raw_name=raw_name,
                normalized_name=normalized.base,
                conclusion=conclusion,
                created_at=run.created_at,
                zero_step=_job_has_zero_steps(job, conclusion),
                shard_label=normalized.shard,
            )
        )
    if not failures and run_conclusion.non_green:
        return [_run_level_anomaly(run, run_conclusion)]
    return failures


def follow_up_command(repo: str, backend: Backend, run_id: int, job_id: int | None) -> str:
    """Build the exact follow-up diagnostic command for a cluster's latest hit."""
    if job_id is not None:
        exe = '"$CLUD_EXE"' if os.environ.get("CLUD_EXE") else "clud"
        return (
            f"{exe} tool run github/ci_failure_report.py -- "
            f"--repo {repo} --run {run_id} --job {job_id}"
        )
    prefix = "ghd gh" if backend is Backend.GHD else "gh"
    return f"{prefix} run view {run_id} --repo {repo}"


def _build_cluster(
    repo: str,
    backend: Backend,
    normalized_name: str,
    conclusion: Conclusion,
    items: list[JobFailure],
    min_count: int,
) -> FailureCluster:
    ordered = sorted(
        items,
        key=lambda item: (item.created_at, item.run_id, item.job_id or 0),
        reverse=True,
    )
    latest = ordered[0]
    per_run_counts: defaultdict[int, int] = defaultdict(int)
    run_ids: list[int] = []
    for item in ordered:
        per_run_counts[item.run_id] += 1
        if item.run_id not in run_ids:
            run_ids.append(item.run_id)

    distinct_runs = len(run_ids)
    max_shards = max(per_run_counts.values())
    zero_step_count = sum(1 for item in ordered if item.zero_step)

    flags: list[str] = []
    if distinct_runs >= min_count:
        flags.append("recurring")
    if max_shards >= min_count:
        flags.append("parallel-shards")
    if conclusion.kind is ConclusionKind.STARTUP_FAILURE:
        flags.append("startup-failure")
    elif zero_step_count > 0:
        flags.append("zero-step")

    return FailureCluster(
        job=normalized_name,
        conclusion=conclusion,
        runs=distinct_runs,
        hits=len(ordered),
        max_shards_in_run=max_shards,
        zero_step_count=zero_step_count,
        flagged=bool(flags),
        flags=tuple(flags),
        latest_run_id=latest.run_id,
        latest_job_id=latest.job_id,
        latest_job_name=latest.raw_name,
        latest_created_at=latest.created_at,
        run_ids=tuple(run_ids[:10]),
        follow_up=follow_up_command(repo, backend, latest.run_id, latest.job_id),
    )


def cluster_failures(
    repo: str,
    backend: Backend,
    failures: list[JobFailure],
    *,
    min_count: int = DEFAULT_MIN_COUNT,
) -> list[FailureCluster]:
    grouped: defaultdict[ClusterKey, list[JobFailure]] = defaultdict(list)
    for item in failures:
        grouped[ClusterKey(item.normalized_name, item.conclusion)].append(item)
    clusters = [
        _build_cluster(repo, backend, key.normalized_name, key.conclusion, items, min_count)
        for key, items in grouped.items()
    ]
    clusters.sort(
        key=lambda c: (
            not c.flagged,
            -c.hits,
            -c.runs,
            -c.latest_run_id,
            c.job,
        )
    )
    return clusters


def scan_runs(
    repo: str,
    *,
    workflow: str | None = None,
    branch: str | None = None,
    limit: int = DEFAULT_LIMIT,
    min_count: int = DEFAULT_MIN_COUNT,
) -> ScanReport:
    resolved = resolve_backend()
    backend, prefix = resolved.backend, resolved.prefix
    list_args = ["run", "list", "--repo", repo, "--limit", str(limit), "--json", RUN_LIST_FIELDS]
    if workflow:
        list_args.extend(["--workflow", workflow])
    if branch:
        list_args.extend(["--branch", branch])
    runs = parse_runs(run_gh(prefix, list_args))
    non_green = [run for run in runs if run.conclusion.non_green]

    failures: list[JobFailure] = []
    for run in non_green:
        view_args = ["run", "view", str(run.database_id), "--repo", repo, "--json", RUN_VIEW_FIELDS]
        payload = parse_run_view(run_gh(prefix, view_args))
        failures.extend(extract_failures(run, payload))

    clusters = cluster_failures(repo, backend, failures, min_count=min_count)
    flagged_count = sum(1 for cluster in clusters if cluster.flagged)
    return ScanReport(
        repo=repo,
        workflow=workflow,
        branch=branch,
        backend=backend,
        runs_scanned=len(runs),
        non_green_runs=len(non_green),
        flagged_clusters=flagged_count,
        clusters=clusters,
    )


def _cluster_to_wire(cluster: FailureCluster) -> ClusterWire:
    return {
        "job": cluster.job,
        "conclusion": cluster.conclusion.text,
        "runs": cluster.runs,
        "hits": cluster.hits,
        "max_shards_in_run": cluster.max_shards_in_run,
        "zero_step_count": cluster.zero_step_count,
        "flagged": cluster.flagged,
        "flags": list(cluster.flags),
        "latest_run_id": cluster.latest_run_id,
        "latest_job_id": cluster.latest_job_id,
        "latest_job_name": cluster.latest_job_name,
        "latest_created_at": cluster.latest_created_at,
        "run_ids": list(cluster.run_ids),
        "follow_up": cluster.follow_up,
    }


def render_json(report: ScanReport, max_clusters: int) -> str:
    shown = report.clusters[:max_clusters]
    truncated = len(report.clusters) > len(shown)
    while True:
        payload: ReportWire = {
            "repo": report.repo,
            "workflow": report.workflow,
            "branch": report.branch,
            "backend": report.backend.to_wire(),
            "runs_scanned": report.runs_scanned,
            "non_green_runs": report.non_green_runs,
            "total_clusters": len(report.clusters),
            "flagged_clusters": report.flagged_clusters,
            "truncated": truncated,
            "clusters": [_cluster_to_wire(cluster) for cluster in shown],
        }
        encoded = json.dumps(payload, indent=2)
        if len(encoded.encode("utf-8")) <= MAX_JSON_BYTES or len(shown) <= 1:
            return encoded
        shown = shown[:-1]
        truncated = True


def _truncate_lines(lines: list[str], budget: int) -> str:
    full = "\n".join(lines)
    raw_len = len(full.encode("utf-8"))
    if raw_len <= budget:
        return full
    notice_reserve = 110
    kept: list[str] = []
    used = 0
    for line in lines:
        size = len(line.encode("utf-8")) + (1 if kept else 0)
        if used + size > budget - notice_reserve:
            break
        kept.append(line)
        used += size
    kept.append(f"[truncated: showed {used} of {raw_len} bytes; pass --max-clusters N or --json]")
    return "\n".join(kept)


def render_table(report: ScanReport, max_clusters: int) -> str:
    filters: list[str] = []
    if report.workflow:
        filters.append(f"workflow={report.workflow}")
    if report.branch:
        filters.append(f"branch={report.branch}")
    filter_text = f" [{' '.join(filters)}]" if filters else ""
    header = (
        f"CI Flake Scan: {report.repo}{filter_text} "
        f"(runs={report.runs_scanned}, non_green={report.non_green_runs}, "
        f"clusters={len(report.clusters)}, flagged={report.flagged_clusters}, "
        f"backend={report.backend.to_wire()})"
    )
    if not report.clusters:
        return f"{header}\nNo failing, cancelled, or timed-out runs found."

    shown = report.clusters[:max_clusters]
    lines: list[str] = [
        header,
        f"{'STATUS':<8} {'JOB':<{MAX_JOB_COL}} {'CONCLUSION':<15} {'RUNS':>4} {'HITS':>4}  FLAGS",
    ]
    for cluster in shown:
        status = "FLAGGED" if cluster.flagged else "isolated"
        flags_text = ",".join(cluster.flags) if cluster.flags else "-"
        lines.append(
            f"{status:<8} {clip(cluster.job, MAX_JOB_COL):<{MAX_JOB_COL}} "
            f"{cluster.conclusion.text:<15} {cluster.runs:>4} {cluster.hits:>4}  {flags_text}"
        )
    omitted = len(report.clusters) - len(shown)
    if omitted > 0:
        lines.append(f"[+{omitted} more clusters omitted; pass --max-clusters N]")

    follow_targets = [c for c in shown if c.flagged] or shown[:3]
    lines.append("")
    lines.append("Follow-up commands (latest failing instance per cluster):")
    for cluster in follow_targets:
        lines.append(f"  - {clip(cluster.job, MAX_JOB_COL)}: {cluster.follow_up}")

    return _truncate_lines(lines, MAX_OUTPUT_BYTES)


class BoundedParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:
        raise ValueError(clean(message)[:500])


def build_parser() -> BoundedParser:
    parser = BoundedParser(prog="ci_flake_scan", description=__doc__)
    parser.add_argument("--repo", help="OWNER/REPO or HOST/OWNER/REPO (default: origin remote)")
    parser.add_argument("--workflow", help="Filter runs by workflow filename or name (e.g. ci.yml)")
    parser.add_argument("--branch", help="Filter runs by head branch")
    parser.add_argument(
        "--limit",
        type=int,
        default=DEFAULT_LIMIT,
        help=f"Recent runs to scan (1..{MAX_LIMIT}, default {DEFAULT_LIMIT})",
    )
    parser.add_argument(
        "--min-count",
        type=int,
        default=DEFAULT_MIN_COUNT,
        help=f"Threshold for flagging recurring/shard clusters (default {DEFAULT_MIN_COUNT})",
    )
    parser.add_argument(
        "--max-clusters",
        type=int,
        default=DEFAULT_MAX_CLUSTERS,
        help=f"Max clusters rendered (1..{MAX_CLUSTERS}, default {DEFAULT_MAX_CLUSTERS})",
    )
    parser.add_argument("--json", action="store_true", help="Emit bounded JSON output")
    return parser


def main(argv: list[str] | None = None) -> int:
    parser = build_parser()
    try:
        args = parser.parse_args(argv)
        repo = resolve_repo(args.repo)
        if args.limit < 1 or args.limit > MAX_LIMIT:
            raise ValueError(f"--limit must be between 1 and {MAX_LIMIT}")
        if args.min_count < 1:
            raise ValueError("--min-count must be at least 1")
        if args.max_clusters < 1 or args.max_clusters > MAX_CLUSTERS:
            raise ValueError(f"--max-clusters must be between 1 and {MAX_CLUSTERS}")
        report = scan_runs(
            repo,
            workflow=args.workflow,
            branch=args.branch,
            limit=args.limit,
            min_count=args.min_count,
        )
        if args.json:
            print(render_json(report, args.max_clusters))
        else:
            print(render_table(report, args.max_clusters))
        return 0
    except (RuntimeError, ValueError, OSError) as exc:
        print(f"ci_flake_scan: {clean(str(exc))[:500]}", file=sys.stderr)
        return 1


if __name__ == "__main__":
    raise SystemExit(main())
