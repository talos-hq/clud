#!/usr/bin/env python
"""Read-only, typed Stop-the-Line pipeline health probe for `talos-hq/clud` (PIPE-001).

Evaluates all six fleet circuit-breaker signals (`CB-1..CB-6`):
  - CB-1: Latest completed `ci.yml` push run on `main`.
  - CB-2: `merge_group` runs and 24-hour `RemovedFromMergeQueueEvent` ejections.
  - CB-3: Latest completed non-dry-run `auto-release.yml` run.
  - CB-4: Open PRs carrying `CANCELLED` check runs (0-line annotation traps).
  - CB-5: Scheduled workflows with consecutive failure streaks
          (>= 3 daily or >= 2 weekly -> DEGRADED).
  - CB-6: Release blackout (> 24h red Auto Release) or active emergency
          fleet-patch lease (> 48h).

Exit codes:
  0 - GREEN
  1 - DEGRADED
  2 - RED_STOP_THE_LINE
"""

from __future__ import annotations

import argparse
import json
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NewType, Protocol, TypedDict, cast

import tomllib

from ci import process
from ci.ci_types import parse_object

DEFAULT_REPO = "talos-hq/clud"
DEFAULT_TIMEOUT_SECS = 15.0
FAST_TIMEOUT_SECS = 5.0
MERGE_QUEUE_WINDOW_HOURS = 24
DAILY_DEGRADED_STREAK = 3
WEEKLY_DEGRADED_STREAK = 2
RELEASE_BLACKOUT_RED_HOURS = 24
FLEET_PATCH_LEASE_MAX_HOURS = 48
DRY_RUN_TITLE_PREFIX = "Release dry run"
DEFAULT_LEASE_PATH = Path(__file__).resolve().parent / "fleet-patch-lease.toml"


class PipelineVerdict(Enum):
    """Overall pipeline circuit-breaker verdict."""

    GREEN = "GREEN"
    DEGRADED = "DEGRADED"
    RED_STOP_THE_LINE = "RED_STOP_THE_LINE"


class RunStatus(Enum):
    """GitHub Actions workflow run lifecycle state."""

    COMPLETED = "completed"
    IN_PROGRESS = "in_progress"
    QUEUED = "queued"
    WAITING = "waiting"
    PENDING = "pending"
    UNKNOWN = "unknown"


class RunConclusion(Enum):
    """GitHub Actions workflow run conclusion."""

    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    SKIPPED = "skipped"
    NEUTRAL = "neutral"
    STALE = "stale"
    NONE = ""
    UNKNOWN = "unknown"

    def to_wire(self) -> str:
        return self.value


class Cadence(Enum):
    """Schedule cadence for scheduled GitHub Actions workflows."""

    DAILY = "daily"
    WEEKLY = "weekly"


class SignalCode(Enum):
    """Exhaustive Stop-the-Line circuit-breaker signal identifiers (`CB-1..CB-6`)."""

    CB1_MAIN_CI = "CB-1"
    CB2_MERGE_QUEUE = "CB-2"
    CB3_AUTO_RELEASE = "CB-3"
    CB4_CANCELLED_CHECKS = "CB-4"
    CB5_SCHEDULED_SUITES = "CB-5"
    CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE = "CB-6"

    def to_wire(self) -> str:
        return self.value


class SignalLevel(Enum):
    """Per-signal health level."""

    OK = "OK"
    DEGRADED = "DEGRADED"
    RED = "RED"


FAILING_CONCLUSIONS: frozenset[RunConclusion] = frozenset(
    {
        RunConclusion.FAILURE,
        RunConclusion.TIMED_OUT,
        RunConclusion.STARTUP_FAILURE,
        RunConclusion.ACTION_REQUIRED,
    }
)


@dataclass(frozen=True)
class CommandOutput:
    """Captured stdout/stderr/returncode from an external CLI call."""

    returncode: int
    stdout: str
    stderr: str


CommandRunner = Callable[[Sequence[str], float], CommandOutput]
Clock = Callable[[], datetime]


@dataclass(frozen=True)
class ScheduledWorkflowSpec:
    """One scheduled workflow tracked by CB-5."""

    workflow_file: str
    display_name: str
    cadence: Cadence


SCHEDULED_WORKFLOWS: tuple[ScheduledWorkflowSpec, ...] = (
    ScheduledWorkflowSpec("ci.yml", "CI (scheduled)", Cadence.DAILY),
    ScheduledWorkflowSpec("model-pages.yml", "Model Pages", Cadence.DAILY),
    ScheduledWorkflowSpec("refresh-model-contexts.yml", "Refresh Model Contexts", Cadence.DAILY),
    ScheduledWorkflowSpec(
        "refresh-openrouter-catalog.yml", "Refresh OpenRouter Catalog", Cadence.DAILY
    ),
)


@dataclass(frozen=True)
class WorkflowRun:
    """Typed summary of one GitHub Actions workflow run."""

    run_id: int
    name: str
    workflow_file: str
    event: str
    head_branch: str
    head_sha: str
    status: RunStatus
    conclusion: RunConclusion
    html_url: str
    created_at: str
    display_title: str = ""


@dataclass(frozen=True)
class MergeQueueEjection:
    """One `RemovedFromMergeQueueEvent` on an open or recent PR."""

    pr_number: int
    created_at: str
    detail: str


@dataclass(frozen=True)
class CancelledPrCheck:
    """An open PR whose head check run finished CANCELLED."""

    pr_number: int
    pr_title: str
    check_name: str
    html_url: str


@dataclass(frozen=True)
class ScheduledSuiteHistory:
    """Recent completed scheduled runs for one scheduled workflow."""

    spec: ScheduledWorkflowSpec
    runs: tuple[WorkflowRun, ...]


@dataclass(frozen=True)
class PatchLease:
    """Optional emergency fleet-patch lease file tracked by CB-6."""

    active: bool
    started_at: datetime | None = None
    note: str = ""


@dataclass(frozen=True)
class SignalReport:
    """Evaluated status of one circuit-breaker signal."""

    code: SignalCode
    level: SignalLevel
    summary: str
    urls: tuple[str, ...] = ()


@dataclass(frozen=True)
class PipelineSnapshot:
    """Raw typed inputs gathered from GitHub APIs prior to evaluation."""

    repo: str
    main_ci_runs: tuple[WorkflowRun, ...] = ()
    merge_group_runs: tuple[WorkflowRun, ...] = ()
    merge_queue_ejections: tuple[MergeQueueEjection, ...] = ()
    auto_release_runs: tuple[WorkflowRun, ...] = ()
    cancelled_pr_checks: tuple[CancelledPrCheck, ...] = ()
    scheduled_runs: tuple[ScheduledSuiteHistory, ...] = ()
    patch_lease: PatchLease | None = None
    probe_errors: tuple[str, ...] = ()


@dataclass(frozen=True)
class PipelineHealthReport:
    """Complete evaluated pipeline health report."""

    repo: str
    verdict: PipelineVerdict
    signals: tuple[SignalReport, ...]
    failing_urls: tuple[str, ...]
    summary: str
    probe_error: str | None = None


def default_clock() -> datetime:
    """Return current UTC time."""
    return datetime.now(timezone.utc)


def default_runner(args: Sequence[str], timeout: float) -> CommandOutput:
    """Execute a CLI command through `ci.process.run` with bounded timeout."""
    try:
        res = process.run(
            list(args),
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except TimeoutError:
        return CommandOutput(
            returncode=124,
            stdout="",
            stderr=f"command timed out after {timeout:.1f}s",
        )
    except OSError as exc:
        return CommandOutput(returncode=127, stdout="", stderr=str(exc))
    return CommandOutput(
        returncode=res.returncode,
        stdout=res.stdout or "",
        stderr=res.stderr or "",
    )


def parse_run_status(raw: object) -> RunStatus:
    if not isinstance(raw, str):
        return RunStatus.UNKNOWN
    cleaned = raw.strip().lower()
    return next((m for m in RunStatus if m.value == cleaned), RunStatus.UNKNOWN)


def parse_run_conclusion(raw: object) -> RunConclusion:
    if raw is None:
        return RunConclusion.NONE
    if not isinstance(raw, str):
        return RunConclusion.UNKNOWN
    cleaned = raw.strip().lower()
    return next((m for m in RunConclusion if m.value == cleaned), RunConclusion.UNKNOWN)


def parse_timestamp(raw: str) -> datetime | None:
    text = raw.strip()
    if not text:
        return None
    try:
        parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    return parsed.replace(tzinfo=timezone.utc) if parsed.tzinfo is None else parsed


class _JsonRecord(Protocol):
    def __getitem__(self, key: str, /) -> object: ...

    def __contains__(self, key: object, /) -> bool: ...


def _json_str(obj: _JsonRecord, key: str) -> str:
    value = obj[key] if key in obj else None
    return value if isinstance(value, str) else ""


def _json_int(obj: _JsonRecord, key: str) -> int:
    value = obj[key] if key in obj else None
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def parse_workflow_runs(payload: str, workflow_file: str) -> tuple[WorkflowRun, ...] | None:
    """Parse GitHub Actions workflow runs JSON, returning None on malformed payloads."""
    if not payload.strip():
        return None
    try:
        root: object = json.loads(payload)
    except json.JSONDecodeError:
        return None
    raw_items: object
    if isinstance(root, list):
        raw_items = root
    elif isinstance(root, dict) and isinstance(root.get("workflow_runs"), list):
        raw_items = root["workflow_runs"]
    else:
        return None
    runs: list[WorkflowRun] = []
    for item in cast(list[object], raw_items):
        if not isinstance(item, dict):
            return None
        mapping = cast(dict[str, object], item)
        run_id = _json_int(mapping, "id") or _json_int(mapping, "databaseId")
        status = parse_run_status(mapping.get("status"))
        if run_id <= 0 or status is RunStatus.UNKNOWN:
            return None
        runs.append(
            WorkflowRun(
                run_id=run_id,
                name=_json_str(mapping, "name"),
                workflow_file=workflow_file,
                event=_json_str(mapping, "event"),
                head_branch=_json_str(mapping, "head_branch") or _json_str(mapping, "headBranch"),
                head_sha=_json_str(mapping, "head_sha") or _json_str(mapping, "headSha"),
                status=status,
                conclusion=parse_run_conclusion(mapping.get("conclusion")),
                html_url=_json_str(mapping, "html_url") or _json_str(mapping, "url"),
                created_at=_json_str(mapping, "created_at") or _json_str(mapping, "createdAt"),
                display_title=(
                    _json_str(mapping, "display_title") or _json_str(mapping, "displayTitle")
                ),
            )
        )
    return tuple(runs)


def parse_patch_lease(text: str) -> PatchLease:
    doc = parse_object(tomllib.loads(text))
    return PatchLease(
        active=bool(doc.members.get("active", False)),
        started_at=parse_timestamp(doc.text("started_at") or ""),
        note=doc.text("reason") or "",
    )


def load_patch_lease(path: Path) -> PatchLease | None:
    """Read an optional emergency fleet-patch lease TOML file for CB-6."""
    if not path.is_file():
        return None
    try:
        return parse_patch_lease(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, tomllib.TOMLDecodeError):
        return None


def _latest_completed(runs: Sequence[WorkflowRun]) -> WorkflowRun | None:
    return next((r for r in runs if r.status is RunStatus.COMPLETED), None)


def _is_non_dry_release(run: WorkflowRun) -> bool:
    return not run.display_title.lower().startswith(DRY_RUN_TITLE_PREFIX.lower())


def evaluate_cb1_main_ci(runs: Sequence[WorkflowRun]) -> SignalReport:
    """CB-1: Latest completed `ci.yml` push run on `main`."""
    latest = _latest_completed(runs)
    if latest is None:
        return SignalReport(SignalCode.CB1_MAIN_CI, SignalLevel.OK, "no completed main CI run yet")
    if latest.conclusion in FAILING_CONCLUSIONS:
        urls = (latest.html_url,) if latest.html_url else ()
        return SignalReport(
            SignalCode.CB1_MAIN_CI,
            SignalLevel.RED,
            f"main CI run #{latest.run_id} finished {latest.conclusion.to_wire()}",
            urls=urls,
        )
    return SignalReport(
        SignalCode.CB1_MAIN_CI,
        SignalLevel.OK,
        f"main CI run #{latest.run_id} is {latest.conclusion.to_wire() or 'ok'}",
    )


def evaluate_cb2_merge_queue(
    merge_group_runs: Sequence[WorkflowRun],
    ejections: Sequence[MergeQueueEjection],
    now: datetime,
) -> SignalReport:
    """CB-2: `merge_group` runs and 24-hour merge-queue ejections."""
    latest = _latest_completed(merge_group_runs)
    if latest is not None and latest.conclusion in FAILING_CONCLUSIONS:
        urls = (latest.html_url,) if latest.html_url else ()
        return SignalReport(
            SignalCode.CB2_MERGE_QUEUE,
            SignalLevel.RED,
            f"merge_group run #{latest.run_id} finished {latest.conclusion.to_wire()}",
            urls=urls,
        )
    cutoff = now - timedelta(hours=MERGE_QUEUE_WINDOW_HOURS)
    recent = [
        ej
        for ej in ejections
        if (ts := parse_timestamp(ej.created_at)) is not None and ts >= cutoff
    ]
    if recent:
        return SignalReport(
            SignalCode.CB2_MERGE_QUEUE,
            SignalLevel.DEGRADED,
            f"{len(recent)} merge-queue ejection(s) in the last {MERGE_QUEUE_WINDOW_HOURS}h",
        )
    return SignalReport(SignalCode.CB2_MERGE_QUEUE, SignalLevel.OK, "merge queue healthy")


def evaluate_cb3_auto_release(runs: Sequence[WorkflowRun]) -> SignalReport:
    """CB-3: Latest completed non-dry-run `auto-release.yml` run."""
    applicable = [r for r in runs if _is_non_dry_release(r)]
    latest = _latest_completed(applicable)
    if latest is None:
        return SignalReport(
            SignalCode.CB3_AUTO_RELEASE, SignalLevel.OK, "no completed Auto Release run"
        )
    if latest.conclusion in FAILING_CONCLUSIONS:
        urls = (latest.html_url,) if latest.html_url else ()
        return SignalReport(
            SignalCode.CB3_AUTO_RELEASE,
            SignalLevel.RED,
            f"Auto Release run #{latest.run_id} finished {latest.conclusion.to_wire()}",
            urls=urls,
        )
    return SignalReport(
        SignalCode.CB3_AUTO_RELEASE,
        SignalLevel.OK,
        f"Auto Release run #{latest.run_id} is {latest.conclusion.to_wire() or 'ok'}",
    )


def evaluate_cb4_cancelled_checks(cancelled: Sequence[CancelledPrCheck]) -> SignalReport:
    """CB-4: Open PRs carrying `CANCELLED` check runs (0-line annotation traps)."""
    if not cancelled:
        return SignalReport(
            SignalCode.CB4_CANCELLED_CHECKS, SignalLevel.OK, "no cancelled PR check runs"
        )
    urls = tuple(c.html_url for c in cancelled if c.html_url)
    return SignalReport(
        SignalCode.CB4_CANCELLED_CHECKS,
        SignalLevel.DEGRADED,
        f"{len(cancelled)} open PR check run(s) finished CANCELLED",
        urls=urls,
    )


def _failure_streak(runs: Sequence[WorkflowRun]) -> int:
    streak = 0
    for run in runs:
        if run.status is not RunStatus.COMPLETED:
            continue
        if run.conclusion in FAILING_CONCLUSIONS:
            streak += 1
        else:
            break
    return streak


def evaluate_cb5_scheduled_suites(histories: Sequence[ScheduledSuiteHistory]) -> SignalReport:
    """CB-5: Scheduled workflows with consecutive failure streaks."""
    failing: list[str] = []
    urls: list[str] = []
    for hist in histories:
        streak = _failure_streak(hist.runs)
        limit = (
            DAILY_DEGRADED_STREAK if hist.spec.cadence is Cadence.DAILY else WEEKLY_DEGRADED_STREAK
        )
        if streak >= limit:
            failing.append(f"{hist.spec.display_name} ({streak} consecutive failures)")
            if hist.runs and hist.runs[0].html_url:
                urls.append(hist.runs[0].html_url)
    if failing:
        return SignalReport(
            SignalCode.CB5_SCHEDULED_SUITES,
            SignalLevel.DEGRADED,
            "; ".join(failing),
            urls=tuple(urls),
        )
    return SignalReport(SignalCode.CB5_SCHEDULED_SUITES, SignalLevel.OK, "scheduled suites healthy")


def evaluate_cb6_blackout_or_lease(
    auto_release_runs: Sequence[WorkflowRun],
    lease: PatchLease | None,
    now: datetime,
) -> SignalReport:
    """CB-6: Release blackout (> 24h red Auto Release) or > 48h emergency patch lease."""
    if lease is not None and lease.active and lease.started_at is not None:
        age = now - lease.started_at
        if age > timedelta(hours=FLEET_PATCH_LEASE_MAX_HOURS):
            hours = int(age.total_seconds() // 3600)
            return SignalReport(
                SignalCode.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE,
                SignalLevel.RED,
                f"emergency fleet-patch lease exceeded {FLEET_PATCH_LEASE_MAX_HOURS}h ({hours}h)",
            )
    applicable = [r for r in auto_release_runs if _is_non_dry_release(r)]
    latest = _latest_completed(applicable)
    if latest is not None and latest.conclusion in FAILING_CONCLUSIONS:
        created = parse_timestamp(latest.created_at)
        if created is not None and (now - created) >= timedelta(hours=RELEASE_BLACKOUT_RED_HOURS):
            urls = (latest.html_url,) if latest.html_url else ()
            return SignalReport(
                SignalCode.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE,
                SignalLevel.RED,
                f"Auto Release has remained red for >= {RELEASE_BLACKOUT_RED_HOURS}h",
                urls=urls,
            )
    return SignalReport(
        SignalCode.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE,
        SignalLevel.OK,
        "no release blackout or expired patch lease",
    )


def evaluate_snapshot(
    snapshot: PipelineSnapshot,
    *,
    now: datetime | None = None,
) -> PipelineHealthReport:
    """Pure aggregator over all six `CB-1..CB-6` circuit-breaker signals."""
    current = default_clock() if now is None else now
    signals = (
        evaluate_cb1_main_ci(snapshot.main_ci_runs),
        evaluate_cb2_merge_queue(
            snapshot.merge_group_runs, snapshot.merge_queue_ejections, current
        ),
        evaluate_cb3_auto_release(snapshot.auto_release_runs),
        evaluate_cb4_cancelled_checks(snapshot.cancelled_pr_checks),
        evaluate_cb5_scheduled_suites(snapshot.scheduled_runs),
        evaluate_cb6_blackout_or_lease(snapshot.auto_release_runs, snapshot.patch_lease, current),
    )
    return aggregate_signals(snapshot.repo, signals, probe_errors=snapshot.probe_errors)


def aggregate_signals(
    repo: str,
    signals: Sequence[SignalReport],
    *,
    probe_errors: Sequence[str] = (),
) -> PipelineHealthReport:
    """Combine per-signal evaluations and probe errors into a PipelineHealthReport."""
    red = [s for s in signals if s.level is SignalLevel.RED]
    degraded = [s for s in signals if s.level is SignalLevel.DEGRADED]
    urls = tuple(dict.fromkeys(u for s in (*red, *degraded) for u in s.urls))
    probe_error = "; ".join(probe_errors) if probe_errors else None
    if red:
        summary = "; ".join(f"{s.code.to_wire()}: {s.summary}" for s in red)
        return PipelineHealthReport(
            repo=repo,
            verdict=PipelineVerdict.RED_STOP_THE_LINE,
            signals=tuple(signals),
            failing_urls=urls,
            summary=summary,
            probe_error=probe_error,
        )
    if degraded or probe_error is not None:
        parts = [f"{s.code.to_wire()}: {s.summary}" for s in degraded]
        if probe_error is not None:
            parts.append(f"probe error: {probe_error}")
        return PipelineHealthReport(
            repo=repo,
            verdict=PipelineVerdict.DEGRADED,
            signals=tuple(signals),
            failing_urls=urls,
            summary="; ".join(parts),
            probe_error=probe_error,
        )
    return PipelineHealthReport(
        repo=repo,
        verdict=PipelineVerdict.GREEN,
        signals=tuple(signals),
        failing_urls=(),
        summary="all circuit-breaker signals green",
    )


class _FetchedRuns(NamedTuple):
    runs: tuple[WorkflowRun, ...]
    error: str | None


def _fetch_workflow_runs(
    *,
    repo: str,
    workflow_file: str,
    query: str,
    runner: CommandRunner,
    timeout: float,
) -> _FetchedRuns:
    endpoint = f"repos/{repo}/actions/workflows/{workflow_file}/runs?{query}"
    out = runner(("gh", "api", endpoint), timeout)
    if out.returncode != 0:
        detail = (out.stderr or out.stdout).strip() or f"exit {out.returncode}"
        return _FetchedRuns((), f"{workflow_file}: {detail}")
    parsed = parse_workflow_runs(out.stdout, workflow_file)
    if parsed is None:
        return _FetchedRuns((), f"{workflow_file}: malformed workflow runs payload")
    return _FetchedRuns(parsed, None)


def probe_stop_the_line_fast(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = FAST_TIMEOUT_SECS,
    lease_path: Path = DEFAULT_LEASE_PATH,
    clock: Clock = default_clock,
) -> PipelineHealthReport:
    """Fast bounded pre-push Stop-the-Line check (CB-1, CB-2, CB-3, CB-6)."""
    errors: list[str] = []
    main_runs, err = _fetch_workflow_runs(
        repo=repo,
        workflow_file="ci.yml",
        query="branch=main&event=push&status=completed&per_page=3",
        runner=runner,
        timeout=timeout,
    )
    if err:
        errors.append(err)
    mg_runs, err = _fetch_workflow_runs(
        repo=repo,
        workflow_file="ci.yml",
        query="event=merge_group&status=completed&per_page=3",
        runner=runner,
        timeout=timeout,
    )
    if err:
        errors.append(err)
    rel_runs, err = _fetch_workflow_runs(
        repo=repo,
        workflow_file="auto-release.yml",
        query="status=completed&per_page=5",
        runner=runner,
        timeout=timeout,
    )
    if err:
        errors.append(err)
    snapshot = PipelineSnapshot(
        repo=repo,
        main_ci_runs=main_runs,
        merge_group_runs=mg_runs,
        auto_release_runs=rel_runs,
        patch_lease=load_patch_lease(lease_path),
        probe_errors=tuple(errors),
    )
    return evaluate_snapshot(snapshot, now=clock())


#: An enum member as the `--json` document spells it.
WireTag = NewType("WireTag", str)


class SignalWire(TypedDict):
    code: WireTag
    level: WireTag
    summary: str


class ReportWire(TypedDict):
    """The `--json` document."""

    repo: str
    verdict: WireTag
    summary: str
    failing_urls: list[str]
    signals: list[SignalWire]


def report_to_wire(report: PipelineHealthReport) -> ReportWire:
    return {
        "repo": report.repo,
        "verdict": WireTag(report.verdict.value),
        "summary": report.summary,
        "failing_urls": list(report.failing_urls),
        "signals": [
            {
                "code": WireTag(s.code.value),
                "level": WireTag(s.level.value),
                "summary": s.summary,
            }
            for s in report.signals
        ],
    }


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: CommandRunner = default_runner,
) -> int:
    parser = argparse.ArgumentParser(description="Probe clud CI pipeline health (CB-1..CB-6).")
    parser.add_argument("--repo", default=DEFAULT_REPO)
    parser.add_argument("--timeout", type=float, default=DEFAULT_TIMEOUT_SECS)
    parser.add_argument("--json", action="store_true", dest="as_json")
    args = parser.parse_args(list(argv) if argv is not None else None)

    report = probe_stop_the_line_fast(repo=args.repo, runner=runner, timeout=args.timeout)
    if args.as_json:
        print(json.dumps(report_to_wire(report), indent=2))
    else:
        print(f"pipeline-health ({report.repo}): {report.verdict.value} — {report.summary}")
    if report.verdict is PipelineVerdict.RED_STOP_THE_LINE:
        return 2
    if report.verdict is PipelineVerdict.DEGRADED:
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
