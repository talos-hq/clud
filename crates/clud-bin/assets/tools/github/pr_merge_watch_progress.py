#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""Workflow trigger, progress reporting, exit handlers, and ghd helpers for pr_merge_watch.py."""

from __future__ import annotations

import argparse
import base64
import fnmatch
import json
import math
import os
import re
import shlex
import shutil
import signal
import sys
import time
from collections.abc import Sequence
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime
from enum import Enum
from pathlib import Path
from typing import TYPE_CHECKING, Any, NamedTuple, NoReturn, TextIO, TypedDict

from running_process import PIPE, RunningProcess, TimeoutExpired

_HOST: Any = None


def bind_host(mod: Any) -> None:
    global _HOST
    _HOST = mod


def _w() -> Any:
    return _HOST

if TYPE_CHECKING:
    from pr_merge_watch import PRSnapshot
    from pr_merge_watch_models import (
        CheckItemWire, GhdDocumentWire, LogFieldsWire, MergeFieldsWire, NoChecksReason, QueuedJobWire,
        StepWire, StuckJobWire, WireSpelling,
        ACTIVE_RUN_STATUSES, BrokerOutcome, CANCEL_MODE_CHOICES, CANCEL_ON_CHOICES,
        CANCEL_ON_DEFAULTS, CARGO_TEST_OUTCOME, CLASSIFIERS, CODERABBIT_ABSENT_GRACE_SEC,
        CODERABBIT_CONFIG_FILES, CODERABBIT_RECHECK_POLLS, CODERABBIT_STATUS_CONTEXT, CancelTrigger,
        CheckBucket, CheckConclusion, CheckCounts, CheckRow,
        CheckRowState, CheckRunStatus, ClassifierRule, CodeRabbitOutcome,
        CommitStatusState, DEFAULT_CODERABBIT_WAIT_SEC, DEFAULT_NO_CHECKS_GRACE_SEC, DEFAULT_TIMEOUT_SEC,
        EXIT_APPROVAL_REQUIRED, EXIT_CONFLICT, EXIT_EJECTED, EXIT_GITHUB_UNREACHABLE,
        EXIT_GREEN, EXIT_NEVER_REPORTED, EXIT_NOT_ENQUEUED, EXIT_NO_CHECKS,
        EXIT_PR_CLOSED, EXIT_QUEUED, EXIT_REQUIRED_FAIL, EXIT_REVIEW_ACTIVITY,
        EXIT_STALE, EXIT_TIMEOUT, EXIT_UNMERGEABLE, EXIT_USAGE,
        EnqueueRefusal, EnvKey, GENERIC_STEP_EXIT, GHA_ANNOTATION,
        GH_CALL_TIMEOUT_SEC, GhBackend, GhResult, GhSubcmd,
        GhdOutcome, HeadBranchAction, HeadBranchView,
        JudgmentState, LOG_LINE_PREFIX, LegacyCommitStatus,
        MAX_CONSECUTIVE_API_FAILURES, MAX_LOG_LINES, MERGEABLE_UNKNOWN_MAX_POLLS, MergeMethodKind,
        MergeState, NO_CHECKS_SETTLE_SEC, PRState, QUEUED_STATUSES,
        QueueDropReason, RulesetEnforcement, RulesetRuleType, RulesetTarget,
        RunIdMap, RunStatus, SKIP_CI_MARKER, VerdictState,
        WatchExit, WatchLog, WatchLogEvent, WorkflowEvent,
        _LEGACY_STATUS_WORKFLOW, _TIMEOUT_DROP_RE, _UsageParser,
        _parse_bucket, _print_triggers, _repo_slug,
        _resolve_cancel_options, _utc_now, _utc_text, _watch_root,
        check_counts, normalize_log, parse_args,
        parse_broker_outcome, parse_cancel_triggers, parse_check_status, parse_coderabbit_outcome,
        parse_commit_status, parse_commit_status_state, parse_conclusion, parse_enqueue_refusal,
        parse_gh_subcmd, parse_ghd_outcome, parse_head_branch_action, parse_is_legacy_status_workflow,
        parse_merge_methods, parse_queue_drop_reason, parse_raw_status_text, parse_ruleset_enforcement,
        parse_ruleset_rule_type, parse_ruleset_target, parse_run_head_sha, parse_watch_log_event,
        parse_workflow_event,
    )
    from pr_merge_watch_checks import (
        ANSI_ESCAPE, CARGO_TEST_OK, CheckGroupKey, CheckJudgment,
        CheckRunEntry, FIRST_ERROR_CAP_CHARS, FIRST_ERROR_PATTERNS, FailureClassification,
        FailureClassificationExplained, FailureLogResult, FailureReport, HeadChecks,
        LOG_EMPTY_RETRY_DELAY_SEC, LOG_PROBE_TIMEOUT_SEC, MAX_PAGES, PANIC_THREAD,
        PASSING_CONCLUSIONS, PER_PAGE, ROOT_CAUSE_REPORTS, RunAttemptKey,
        RunOrderKey, Verdict, _as_int, _created_before,
        _effective, _find_zero_step_cancelled_ids, _from_older_attempt, _is_cancelled,
        _is_head_workflow_run, _is_skipped, _log_failure_reason, _lower,
        _matching_job, _parse_classic_required_checks, _parse_ruleset_required_checks, _pass_is_superseded,
        _ruleset_rule_contexts, _run_order, _run_succeeded, _step_ran,
        _workflow_key, classify_failure, classify_failure_explained, fetch_checks,
        fetch_failure_log, fetch_failure_log_explained, fetch_head_checks, fetch_head_workflow_runs,
        fetch_required_check_names, first_error_line, has_active_head_workflow_run, is_zero_step_cancelled_job,
        judge_check_runs, root_cause_reports, strip_ansi,
    )
    from pr_merge_watch_reviews import (
        CODERABBIT_LOGINS, CancelMode, CancelOptions, CodeRabbitObservation,
        CodeRabbitProbe, CodeRabbitProbeState, CodeRabbitSignature, CodeRabbitState,
        CodeRabbitStatusRead, GateSnapshot, PrUrlRef, ReviewState,
        SelectorError, WatchKilled, YamlPathEntry, _GITHUB_PR_URL,
        _GITHUB_REMOTE, _MAX_ROLLUP_PAGES, _REVIEWS_PAGE_QUERY, _ROLLUP_PAGE_QUERY,
        _THREADS_PAGE_QUERY, _THREAD_COMMENTS_PAGE_QUERY, _YAML_FALSE, _all_node_connection,
        _all_rollup_contexts, _cancel_for_exit, _connection_truncated, _exit_after_cancel,
        _exit_unreachable, _finish_exit, _git_line, _git_origin_url,
        _is_coderabbit, _is_coderabbit_context, _keep_failing_run, _report_cancel,
        _resolve_origin_repo, _rollup_check, _snapshot_gap, cancel_pr_runs,
        classify_coderabbit, coderabbit_config_disables_auto_review, coderabbit_gate_note, coderabbit_status_age,
        coderabbit_status_outcome, fetch_coderabbit, fetch_coderabbit_status, fetch_coderabbit_suppressed,
        fetch_gate_snapshot, github_pr_from_url, github_repo_from_url, install_kill_handlers,
        newest_coderabbit_status, probe_coderabbit, resolve_pr_selector,
    )
    from pr_merge_watch_land import (
        ENQUEUE_GRACE_POLLS, ENQUEUE_MUTATION, FailedMergeGroupJob, FollowBudget,
        HeadBranchDecision, MERGE_GROUP_FAILURES, MERGE_QUEUE_PROBE, MERGE_QUEUE_QUERY,
        MergeFollow, MergeGroupRunJobs, MergeMethodChoice, QueueEntryState,
        QueueExit, QueuePosition, QueueRemoval, QueueState,
        READY_QUERY, Readiness, ReadinessProblem, RemovalCandidate,
        Strategy, StrategyKey, StrategyKind, _GREEN_CONCLUSIONS,
        _METHOD_FLAGS, _PENDING_STATUS_STATES, _STATE_CODES, _UNTIL_MERGED_LABELS,
        _drop_allows_requeue, _enqueue_step, _history_uses_merge_commits,
        _id_text, _merge_group_verdict, _merge_rejected, _poll_queue,
        _pr_gate_problem, _queue_probe, _queue_rulesets, _queue_verdict,
        _read_queue, _refuse, _removal, _required_check_problem,
        _ruleset_targets, _stacked_pr_numbers, _stamp, _status_problem,
        after_merge_branch, cached_strategy, choose_merge_method, current_attempt_runs,
        detect_strategy, enqueue_pr, failed_merge_group_job, fetch_merge_group_jobs,
        fetch_merged_at, fetch_queue_state, fetch_readiness, follow_merge,
        head_branch_decision, is_timeout_drop, judge_readiness, maybe_enqueue,
        maybe_merge_direct, merge_group_cause, merge_group_failure, merge_pr_direct,
        parse_queue_state,
    )

# pyrighter: edge
def fetch_workflow_presence(repo: str, ref: str) -> bool | None:
    """True/False when the base branch does/doesn't have workflow files;
    None when GitHub could not be asked."""
    res = _w().gh("api", f"repos/{repo}/contents/.github/workflows?ref={ref}")
    if not res.ok:
        return False if "HTTP 404" in res.stderr else None
    try:
        entries = json.loads(res.stdout)
    except json.JSONDecodeError:
        return None
    if not isinstance(entries, list):
        return None
    return any(
        isinstance(e, dict) and str(e.get("name", "")).endswith((".yml", ".yaml")) for e in entries
    )

# pyrighter: edge
def fetch_head_commit_message(repo: str, sha: str) -> str | None:
    data = _w().gh_json("api", f"repos/{repo}/commits/{sha}")
    if not isinstance(data, dict):
        return None
    message = (data.get("commit") or {}).get("message")
    return message if isinstance(message, str) else None

PR_TRIGGER_EVENTS = ("pull_request", "pull_request_target")

def _branch_glob(pattern: str) -> re.Pattern[str]:
    """GitHub's branch filter glob: `**` crosses `/`, `*` does not."""
    out = []
    i = 0
    while i < len(pattern):
        if pattern.startswith("**", i):
            out.append(".*")
            i += 2
        elif pattern[i] == "*":
            out.append("[^/]*")
            i += 1
        elif pattern[i] == "?":
            out.append(".?")
            i += 1
        else:
            out.append(re.escape(pattern[i]))
            i += 1
    return re.compile("".join(out) + r"\Z")

def branch_filter_matches(branches: list[str] | None, ignore: list[str] | None, base: str) -> bool:
    """Does a `pull_request` filter admit a PR into `base`?

    `branches` patterns apply in order, a `!` pattern excluding what earlier
    ones matched; `branches-ignore` excludes any match."""
    if ignore is not None:
        return not any(_branch_glob(p).match(base) for p in ignore)
    if branches is None:
        return True
    admitted = False
    for pattern in branches:
        if pattern.startswith("!"):
            if _branch_glob(pattern[1:]).match(base):
                admitted = False
        elif _branch_glob(pattern).match(base):
            admitted = True
    return admitted

def _yaml_scalar(text: str) -> str:
    return text.strip().strip("'\"")

def _yaml_list(rest: str, lines: list[str], start: int, indent: int) -> list[str]:
    """An inline `[a, b]` list, or the `- item` lines indented under a key."""
    rest = rest.split(" #", 1)[0].strip()
    if rest.startswith("["):
        return [_yaml_scalar(item) for item in rest.strip("[]").split(",") if item.strip()]
    if rest:
        return [_yaml_scalar(rest)]
    items = []
    for line in lines[start:]:
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        if len(line) - len(line.lstrip()) <= indent:
            break
        if stripped.startswith("- "):
            items.append(_yaml_scalar(stripped[2:]))
    return items

@dataclass(frozen=True)
class YamlChildLine:
    index: int
    key: str
    rest: str

@dataclass
class TriggerBranchFilter:
    branches: list[str] | None = None
    branches_ignore: list[str] | None = None

class BaseTriggers(dict[str, list[str]]):
    """Workflows triggered by a PR or manually dispatchable for a base branch."""

class WorkflowTexts(dict[str, str]):
    """Workflow filename -> decoded YAML text."""

def _block_children(lines: list[str], start: int, indent: int) -> list[YamlChildLine]:
    """Child lines one level under the line at `start`."""
    children: list[YamlChildLine] = []
    child_indent = None
    for index in range(start + 1, len(lines)):
        line = lines[index]
        stripped = line.strip()
        if not stripped or stripped.startswith("#"):
            continue
        current = len(line) - len(line.lstrip())
        if current <= indent:
            break
        if child_indent is None:
            child_indent = current
        if current == child_indent and stripped.find(":") >= 0 and not stripped.startswith("- "):
            key, _, rest = stripped.partition(":")
            children.append(YamlChildLine(index, _yaml_scalar(key), rest))
    return children

_BRANCH_FILTER_ATTRS = {"branches": "branches", "branches-ignore": "branches_ignore"}

def workflow_triggers(text: str) -> dict[str, TriggerBranchFilter] | None:
    """`{event: TriggerBranchFilter(branches, branches_ignore)}`.

    A line scanner for the common `on:` shapes; `None` when the shape is not
    recognized, which callers treat as "may trigger" so an odd workflow can
    never produce a false `no_trigger_for_base`."""
    lines = text.splitlines()
    for index, line in enumerate(lines):
        match = re.match(r"""^(['"]?)(on|true)\1\s*:(.*)$""", line)
        if not match:
            continue
        rest = match.group(3).split(" #", 1)[0].strip()
        if rest:
            names = _yaml_list(rest, lines, index + 1, 0)
            return {name: TriggerBranchFilter() for name in names}
        events: dict[str, TriggerBranchFilter] = {}
        for child_entry in _block_children(lines, index, 0):
            child, event = child_entry.index, child_entry.key
            child_indent = len(lines[child]) - len(lines[child].lstrip())
            spec = TriggerBranchFilter()
            for grand_entry in _block_children(lines, child, child_indent):
                grand, key, grand_rest = grand_entry.index, grand_entry.key, grand_entry.rest
                attr = _BRANCH_FILTER_ATTRS.get(key)
                if attr is not None:
                    grand_indent = len(lines[grand]) - len(lines[grand].lstrip())
                    setattr(spec, attr, _yaml_list(grand_rest, lines, grand + 1, grand_indent))
            events[event] = spec
        return events or None
    return None

def triggers_for_base(workflows: dict[str, str], base: str) -> BaseTriggers:
    """Which workflows a PR into `base` triggers, and which can be dispatched."""
    pr_workflows: list[str] = []
    dispatchable: list[str] = []
    for name, text in sorted(workflows.items()):
        events = workflow_triggers(text)
        if events is None:
            pr_workflows.append(name)
            continue
        if any(parse_workflow_event(ev) is WorkflowEvent.WORKFLOW_DISPATCH for ev in events):
            dispatchable.append(name)
        for event in PR_TRIGGER_EVENTS:
            spec = events.get(event)
            if spec is not None and branch_filter_matches(
                spec.branches, spec.branches_ignore, base
            ):
                pr_workflows.append(name)
                break
    return BaseTriggers({"pr_workflows": pr_workflows, "dispatchable": dispatchable})

# pyrighter: edge
def fetch_workflow_texts(repo: str, ref: str) -> WorkflowTexts | None:
    """`{file name: YAML text}` for `.github/workflows` at `ref`; None if unreadable."""
    res = _w().gh("api", f"repos/{repo}/contents/.github/workflows?ref={ref}")
    if not res.ok:
        return None
    try:
        entries = json.loads(res.stdout)
    except json.JSONDecodeError:
        return None
    if not isinstance(entries, list):
        return None
    texts = WorkflowTexts()
    for entry in entries:
        name = str(entry.get("name", "")) if isinstance(entry, dict) else ""
        if not name.endswith((".yml", ".yaml")):
            continue
        data = _w().gh_json("api", f"repos/{repo}/contents/.github/workflows/{name}?ref={ref}")
        content = data.get("content") if isinstance(data, dict) else None
        if not isinstance(content, str):
            return None
        texts[name] = base64.b64decode(content).decode("utf-8", errors="replace")
    return texts

def immediate_no_checks_reason(repo: str, snapshot: PRSnapshot) -> NoChecksReason | None:
    """Why no check can ever report on this head, known without waiting."""
    # A PR adding the repo's first workflow runs it from its own ref, so the
    # repo has no workflows only when neither side does.
    if (
        _w().fetch_workflow_presence(repo, snapshot.base_ref) is False
        and _w().fetch_workflow_presence(repo, snapshot.head_sha) is False
    ):
        return NoChecksReason.NO_WORKFLOWS
    # #1893: workflows exist, but none triggers on a PR into this base (a
    # `branches:` filter). A re-push cannot help, so say so at once.
    texts = _w().fetch_workflow_texts(repo, snapshot.head_sha)
    if texts and not triggers_for_base(texts, snapshot.base_ref)["pr_workflows"]:
        return NoChecksReason.NO_TRIGGER_FOR_BASE
    message = _w().fetch_head_commit_message(repo, snapshot.head_sha)
    if message and SKIP_CI_MARKER.search(message):
        return NoChecksReason.SKIP_CI_MARKER
    return None

# pyrighter: edge
def fetch_queued_jobs(repo: str, run_id: int) -> list[QueuedJobWire]:
    data = _w().gh_json("api", f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100")
    jobs = data.get("jobs") if isinstance(data, dict) else None
    return [
        {"name": str(j.get("name", "?")), "labels": list(j.get("labels") or [])}
        for j in jobs or []
        if isinstance(j, dict) and _w()._lower(j.get("status")) in QUEUED_STATUSES
    ]

QUEUE_WARN_SEC = 600  # 10 min queued = surface a warning (#440)

STEP_WARN_SEC = 300  # 5 min on the same step = possible stuck (#440)

def _now_epoch_ms() -> int:
    return int(time.time() * 1000)

def _parse_iso(ts: str | None) -> float | None:
    """Parse an RFC3339 / ISO-8601 timestamp into epoch seconds. Returns
    None on any malformed input."""
    if not ts:
        return None
    try:
        # Strip trailing Z; datetime.fromisoformat handles offsets but
        # not the 'Z' suffix until Python 3.11.
        ts = ts.replace("Z", "+00:00")
        from datetime import datetime

        return datetime.fromisoformat(ts).timestamp()
    except (ValueError, TypeError):
        return None

class RunViewJobWire(TypedDict):
    name: str | None
    status: WireSpelling | None
    conclusion: WireSpelling
    startedAt: str | None
    completedAt: str | None
    steps: list[StepWire]

class RunViewWire(TypedDict):
    """What `gh run view --json jobs,status,...` prints."""

    status: WireSpelling | None
    conclusion: WireSpelling
    createdAt: str | None
    updatedAt: str | None
    workflowName: str | None
    jobs: list[RunViewJobWire]

class JobCountsWire(TypedDict):
    total: int
    queued: int
    in_progress: int
    completed: int
    failed: int

class CurrentStepWire(TypedDict):
    name: str | None
    number: int | None
    started_at: str | None
    elapsed_sec: int | None

class CurrentJobWire(TypedDict):
    name: str | None
    started_at: str | None
    elapsed_sec: int | None
    current_step: CurrentStepWire | None

class JobAggregateWire(TypedDict):
    counts: JobCountsWire
    percent_complete: int
    current_jobs: list[CurrentJobWire]
    warnings: list[str]

class ProgressReportWire(TypedDict):
    """The per-poll JSONL line on stdout."""

    v: int
    ts_ms: int
    pr: int
    run_id: str
    sha: str | None
    workflow: str | None
    status: WireSpelling | None
    conclusion: WireSpelling | None
    jobs: JobCountsWire
    percent_complete: int
    current_jobs: list[CurrentJobWire]
    warnings: list[str]

# pyrighter: edge
def fetch_run_jobs(run_id: str, repo: str | None) -> RunViewWire | None:
    """One run and its jobs, in the shape `gh run view --json
    jobs,status,conclusion,createdAt,updatedAt,workflowName` prints, read
    through two REST calls the session broker revalidates by ETag (the
    porcelain view is never brokered). None on any error."""
    if not repo:
        return None
    run = _w().gh_json("api", f"repos/{repo}/actions/runs/{run_id}")
    jobs: list[CheckItemWire] | None = _w().paginate(
        f"repos/{repo}/actions/runs/{run_id}/jobs", "jobs"
    )
    if not isinstance(run, dict) or jobs is None:
        return None

    def steps(job: CheckItemWire) -> list[StepWire]:
        return [step(raw) for raw in job.get("steps") or [] if isinstance(raw, dict)]

    def step(raw: StepWire) -> StepWire:
        return {
            "name": raw.get("name"),
            "number": raw.get("number"),
            "status": raw.get("status"),
            "conclusion": raw.get("conclusion"),
            "startedAt": raw.get("started_at"),
            "completedAt": raw.get("completed_at"),
        }

    return {
        "status": run.get("status"),
        "conclusion": run.get("conclusion") or "",
        "createdAt": run.get("created_at"),
        "updatedAt": run.get("updated_at"),
        "workflowName": run.get("name"),
        "jobs": [
            {
                "name": job.get("name"),
                "status": job.get("status"),
                "conclusion": job.get("conclusion") or "",
                "startedAt": job.get("started_at"),
                "completedAt": job.get("completed_at"),
                "steps": steps(job),
            }
            for job in jobs
            if isinstance(job, dict)
        ],
    }

# pyrighter: edge
def aggregate_jobs(run_info: RunViewWire) -> JobAggregateWire:
    """Compute per-poll aggregate stats + per-job rows from a
    `gh run view --json jobs` payload."""
    jobs = run_info.get("jobs", []) or []
    counts: JobCountsWire = {
        "total": len(jobs),
        "queued": 0,
        "in_progress": 0,
        "completed": 0,
        "failed": 0,
    }
    current: list[CurrentJobWire] = []
    warnings: list[str] = []
    now = time.time()
    for j in jobs:
        status = j.get("status") or ""
        conclusion = j.get("conclusion") or ""
        parsed_st = parse_check_status(status)
        if parsed_st is CheckRunStatus.QUEUED:
            counts["queued"] += 1
            started = _parse_iso(j.get("startedAt") or j.get("createdAt"))
            if started and (now - started) > QUEUE_WARN_SEC:
                warnings.append(
                    f"{j.get('name', '?')} has been queued for "
                    f"{int(now - started)}s (> {QUEUE_WARN_SEC}s threshold)"
                )
        elif parsed_st is CheckRunStatus.IN_PROGRESS:
            counts["in_progress"] += 1
            current.append(_summarize_job(j, now, warnings))
        elif parsed_st is CheckRunStatus.COMPLETED:
            counts["completed"] += 1
            if parse_conclusion(conclusion) in {CheckConclusion.FAILURE, CheckConclusion.CANCELLED, CheckConclusion.TIMED_OUT}:
                counts["failed"] += 1
    total = counts["total"] or 1  # avoid div-by-zero
    percent = round((counts["completed"] / total) * 100)
    return {
        "counts": counts,
        "percent_complete": percent,
        "current_jobs": current,
        "warnings": warnings,
    }

# pyrighter: edge
def _summarize_job(j: RunViewJobWire, now: float, warnings: list[str]) -> CurrentJobWire:
    name = j.get("name", "?")
    started = _parse_iso(j.get("startedAt"))
    elapsed_sec = int(now - started) if started else None
    current_step: CurrentStepWire | None = None
    for step in j.get("steps", []) or []:
        if parse_check_status(step.get("status")) is CheckRunStatus.IN_PROGRESS:
            step_started = _parse_iso(step.get("startedAt"))
            step_elapsed = int(now - step_started) if step_started else None
            current_step = {
                "name": step.get("name", "?"),
                "number": step.get("number"),
                "started_at": step.get("startedAt"),
                "elapsed_sec": step_elapsed,
            }
            if step_elapsed and step_elapsed > STEP_WARN_SEC:
                warnings.append(
                    f"{name}: step '{step.get('name', '?')}' has held "
                    f"for {step_elapsed}s (> {STEP_WARN_SEC}s threshold)"
                )
            break
    return {
        "name": name,
        "started_at": j.get("startedAt"),
        "elapsed_sec": elapsed_sec,
        "current_step": current_step,
    }

# pyrighter: edge
def emit_progress_report(
    pr: int, repo: str | None, snapshot: PRSnapshot, checks: list[CheckRow]
) -> None:
    """Emit a per-poll progress report covering active workflow runs
    associated with the PR's head SHA.

    JSONL line on stdout (schema-versioned), human-readable per-job
    rows on stderr. `--quiet` suppresses it (#2368)."""
    if _w().QUIET:
        return
    seen_runs: set[str] = set()
    for c in checks:
        if _parse_bucket(c.bucket) is not CheckBucket.PENDING:
            continue
        run_id = _extract_run_id_from_link(c.link)
        if not run_id or run_id in seen_runs:
            continue
        seen_runs.add(run_id)
        info: RunViewWire | None = _w().fetch_run_jobs(run_id, repo)
        if not info:
            continue
        agg = aggregate_jobs(info)
        report: ProgressReportWire = {
            "v": 1,
            "ts_ms": _now_epoch_ms(),
            "pr": pr,
            "run_id": run_id,
            "sha": snapshot.head_sha[:7] if snapshot.head_sha else None,
            "workflow": info.get("workflowName"),
            "status": info.get("status"),
            "conclusion": info.get("conclusion") or None,
            "jobs": agg["counts"],
            "percent_complete": agg["percent_complete"],
            "current_jobs": agg["current_jobs"],
            "warnings": agg["warnings"],
        }
        print(json.dumps(report))
        # Human-readable rows on stderr so stdout stays machine-parseable.
        c1 = agg["counts"]
        print(
            f"  {info.get('workflowName', '?')} run {run_id} "
            f"sha={(snapshot.head_sha or '?')[:7]} "
            f"status={info.get('status')} "
            f"{c1['completed']}/{c1['total']} jobs done "
            f"({agg['percent_complete']}%)",
            file=sys.stderr,
        )
        for j in agg["current_jobs"]:
            step = j.get("current_step") or {}
            step_str = step.get("name", "—") if step else "—"
            print(
                f"    {j['name']:<24} in_progress  "
                f"{step_str:<22} "
                f"{j.get('elapsed_sec', '—')}s "
                f"step elapsed {step.get('elapsed_sec', '—')}s",
                file=sys.stderr,
            )
        for w in agg["warnings"]:
            print(f"    WARN: {w}", file=sys.stderr)

# pyrighter: edge
def _exit_green(
    pr: int,
    repo: str | None,
    head_sha: str,
    opts: CancelOptions,
    log: WatchLog | None,
    advisory_failing: list[CheckRow],
    counts: dict[str, int],
    *,
    coderabbit: str | None = None,
    merge_pending: bool = False,
) -> None:
    for c in advisory_failing:
        print(f"ADVISORY-FAIL  {c.name} (not in required set)")
    suffix = f" (coderabbit={coderabbit})" if coderabbit else ""
    print(f"GREEN  #{pr} all required checks passed{suffix}")
    if merge_pending and repo:
        if not _w().MERGE_WAIT:
            print(f"NOT-MERGED-YET  #{pr} is queued or set to auto-merge (--no-merge-wait)")
        else:
            print(f"FOLLOWING  #{pr} green; waiting for the merge")
            _w().follow_merge(pr, repo, log)
    if log:
        fields: LogFieldsWire = {
            "mergeable": "MERGEABLE",
            "checks": {k: v for k, v in counts.items()},
        }
        if coderabbit:
            fields["coderabbit"] = coderabbit
        log.emit("green", **fields)
    _w()._exit_after_cancel(
        EXIT_GREEN,
        CancelTrigger.ALWAYS.to_wire() if CancelTrigger.ALWAYS in parse_cancel_triggers(opts.on) else CancelTrigger.NEVER.to_wire(),
        pr,
        repo,
        head_sha,
        opts,
        log,
    )

def _exit_conflict(
    pr: int, snapshot: PRSnapshot, log: WatchLog | None, merge_fields: MergeFieldsWire
) -> None:
    print(
        f"CONFLICT  #{pr} mergeable={snapshot.mergeable} "
        f"mergeStateStatus={snapshot.merge_state.to_wire()}: rebase or merge the base branch"
    )
    _w()._finish_exit(EXIT_CONFLICT, "conflict", log, **merge_fields)

def _rollup_checks_green(
    checks: list[CheckRow],
    pending: list[CheckRow],
    required: set[str] | None,
    require_re: re.Pattern[str] | None,
) -> bool:
    """Rollup-only fallback greenness check when REST head_checks is unavailable (#3017)."""
    if pending or not checks:
        return False
    if require_re is not None:
        return any(require_re.search(c.name) for c in checks)
    if required:
        reported = {c.name for c in checks}
        return required.issubset(reported)
    return True

def _has_active_head_run(
    repo: str,
    snapshot: PRSnapshot,
    head_checks: HeadChecks | None,
) -> bool:
    """True when any active Actions workflow run exists on `snapshot.head_sha` (#3017)."""
    head_branch = snapshot.head_ref or None
    if head_checks is not None:
        return _w().has_active_head_workflow_run(
            head_checks.workflow_runs, snapshot.head_sha, head_branch=head_branch
        )
    runs = _w().fetch_head_workflow_runs(repo, snapshot.head_sha)
    if runs is None:
        return False
    return _w().has_active_head_workflow_run(runs, snapshot.head_sha, head_branch=head_branch)

@dataclass(frozen=True)
class WaitingGreen:
    failing: list[CheckRow]
    counts: CheckCounts

class EmptyRollupDecision(NamedTuple):
    detail: NoChecksReason | None
    active_run_seen: bool

def _empty_rollup_exit_reason(
    immediate: NoChecksReason | None,
    grace_elapsed: bool,
    required_names: set[str] | None,
    require_re: re.Pattern[str] | None,
    repo: str,
    snapshot: PRSnapshot,
    head_checks: HeadChecks | None,
) -> EmptyRollupDecision:
    """Return `(exit_reason, active_run_seen)` for an empty check rollup (#3017).

    Deterministic immediate reasons (`no_workflows`, `no_trigger_for_base`,
    `skip_ci_marker`) end the wait early (as `NEVER_REPORTED` when required
    checks are known, or `NO_CHECKS` otherwise), unless an active run exists.
    `empty_after_grace` never fires when required checks are known or when an
    Actions workflow run on the head SHA is queued or in progress.
    """
    if immediate:
        if head_checks is not None and _w().has_active_head_workflow_run(
            head_checks.workflow_runs, snapshot.head_sha, head_branch=snapshot.head_ref or None
        ):
            return EmptyRollupDecision(None, True)
        return EmptyRollupDecision(immediate, False)
    if not grace_elapsed:
        return EmptyRollupDecision(None, False)
    if required_names or require_re is not None:
        return EmptyRollupDecision(None, False)
    if _has_active_head_run(repo, snapshot, head_checks):
        return EmptyRollupDecision(None, True)
    return EmptyRollupDecision(NoChecksReason.EMPTY_AFTER_GRACE, False)

def _exit_no_checks(
    reason: NoChecksReason,
    snapshot: PRSnapshot,
    required: set[str] | None,
    require_re: re.Pattern[str] | None,
    log: WatchLog | None,
) -> None:
    """Terminal empty rollup: a required check can then never report (exit
    6); otherwise nothing gates the merge but `mergeStateStatus` (exit 8)."""
    if required or require_re is not None:
        missing = (
            sorted(required) if required and require_re is None else ([require_re.pattern] if require_re is not None else [])
        )
        print(f"NEVER-REPORTED  {', '.join(missing)}: required, but no check runs ({reason.to_wire()})")
        if log:
            log.emit("never_reported", checks=missing, reason=reason.to_wire())
        _w()._finish_exit(EXIT_NEVER_REPORTED, "never_reported", log)
    print(
        f"NO-CHECKS  #{snapshot.number} reason={reason.to_wire()} "
        f"mergeStateStatus={snapshot.merge_state.to_wire()}"
    )
    if log:
        log.emit(
            "no_checks",
            reason=reason.to_wire(),
            merge_state_status=snapshot.merge_state.to_wire(),
            mergeable=snapshot.mergeable,
            head_sha=snapshot.head_sha,
        )
    _w()._finish_exit(
        EXIT_NO_CHECKS, "no_checks", log, merge_state_status=snapshot.merge_state.to_wire()
    )

def _exit_if_queued_too_long(
    head: HeadChecks,
    snapshot: PRSnapshot,
    repo: str,
    max_queued: int,
    log: WatchLog | None,
) -> None:
    now = time.time()
    stuck = [
        run
        for run in head.workflow_runs
        if isinstance(run, dict)
        and run.get("head_sha") == snapshot.head_sha
        and _w()._lower(run.get("status")) in QUEUED_STATUSES
        and (created := _parse_iso(run.get("created_at"))) is not None
        and now - created > max_queued
    ]
    if not stuck:
        return
    jobs: list[StuckJobWire] = []
    for run in stuck:
        run_id = _w()._as_int(run.get("id"))
        if run_id is None:
            continue
        found: list[QueuedJobWire] = _w().fetch_queued_jobs(repo, run_id)
        if not found:
            found = [{"name": str(run.get("name") or run_id), "labels": []}]
        for queued in found:
            stuck_job: StuckJobWire = {**queued, "run_id": run_id}
            jobs.append(stuck_job)
    for job in jobs:
        labels = ", ".join(job["labels"]) or "?"
        print(f"QUEUED  {job['name']} (run {job['run_id']}) waiting for a runner: {labels}")
    if log:
        log.emit("queued_too_long", max_queued_sec=max_queued, jobs=jobs)
    _w()._finish_exit(EXIT_QUEUED, "queued", log)

def _act_on_verdict(  # noqa: C901
    verdict: Verdict,
    pr: int,
    repo: str | None,
    repo_for_reports: str | None,
    snapshot: PRSnapshot,
    opts: CancelOptions,
    log: WatchLog | None = None,
) -> bool:
    """Exit on a terminal verdict. Returns True when the verdict was dropped
    because the PR's head moved; False when it is pending or passing."""
    for note in verdict.notes:
        print(f"NOTE  {note}", file=sys.stderr)
        if log:
            log.emit("check_note", note=note)
    if verdict.state is VerdictState.APPROVAL_REQUIRED:
        names = [j.name for j in verdict.judgments if j.state is JudgmentState.APPROVAL_REQUIRED]
        print(f"APPROVAL-REQUIRED  {', '.join(names)}: a maintainer must approve the run(s)")
        if log:
            log.emit("approval_required", checks=names)
        _w()._finish_exit(EXIT_APPROVAL_REQUIRED, "approval_required", log)
    if verdict.state is VerdictState.NEVER_REPORTED:
        print(
            f"NEVER-REPORTED  {', '.join(verdict.missing)}: required but no check run exists "
            "and every workflow run on this head commit has finished"
        )
        if log:
            log.emit("never_reported", checks=verdict.missing)
        _w()._finish_exit(EXIT_NEVER_REPORTED, "never_reported", log)
    if verdict.state is VerdictState.STALE:
        names = [j.name for j in verdict.judgments if j.required and j.state is JudgmentState.STALE]
        print(f"STALE  {', '.join(names)}: GitHub marked the check stale; re-run needed")
        if log:
            log.emit("stale", checks=names)
        _w()._finish_exit(EXIT_STALE, "stale", log)
    if verdict.state is not VerdictState.FAIL:
        return False

    if verdict.cancellation_derived:
        # A cancellation is often concurrency reacting to a new push. Never
        # exit on stale data: confirm the head before acting.
        fresh = _w().PRSnapshot.fetch(pr, repo)
        if fresh is None or fresh.head_sha != snapshot.head_sha:
            moved_to = fresh.head_sha if fresh is not None else None
            print(
                f"NOTE  head moved {snapshot.head_sha[:7]} -> {(moved_to or '?')[:7]}; "
                "dropping the verdict",
                file=sys.stderr,
            )
            if log:
                log.emit("head_moved", old=snapshot.head_sha, new=moved_to)
            return True

    rerun = _w()._rerun_since_verdict(verdict, repo_for_reports)
    if rerun is not None:
        print(f"NOTE  run {rerun} was re-run since the verdict; not cancelling it", file=sys.stderr)
        if log:
            log.emit("cancel_skipped", reason="rerun_since_verdict", run_id=rerun)
        return False

    first = verdict.failing[0]
    if log:
        log.emit(
            "required_failure",
            check={
                "name": first.name,
                "state": first.conclusion,
                "link": first.link,
                "workflow": first.workflow,
            },
        )
    # Diagnose first, then cancel. The probe is one bounded request against
    # the failing *job*; cancelling first raced the log's availability and
    # left the caller a bare "FAIL <name>" with nothing to act on.
    reports = [_w()._build_failure_report(first.as_check_row(), repo_for_reports)]
    reports += [
        _w().FailureReport(j.as_check_row(), str(j.run_id) if j.run_id else None, "", None)
        for j in verdict.failing[1:]
    ]
    # Diagnosis can take time: revalidate immediately before cancellation too.
    if _w()._rerun_since_verdict(verdict, repo_for_reports) is not None:
        return False
    _w()._cancel_for_exit(
        "fail", pr, repo, snapshot.head_sha, opts, log, scope=dict(verdict.failing_run_ids)
    )
    triggers = parse_cancel_triggers(opts.on)
    if CancelTrigger.FAIL in triggers or CancelTrigger.ALWAYS in triggers:
        print(
            "NOTE  cancelling the failing run and older runs of its workflow; "
            "newer or same-second runs and other workflows are left alone"
        )
    for judgment, report in zip(verdict.failing, reports):
        print(report.render())
        if judgment.workflow_broken:
            print("  note:       startup_failure: the workflow is broken, not the code")
    causes = _w().root_cause_reports(
        reports[0],
        verdict.advisory_failing,
        lambda j: _w()._build_failure_report(j.as_check_row(), repo_for_reports),
    )
    if causes:
        print(f"NOTE  {first.name} names no cause; failing jobs behind it:")
        for cause in causes:
            print(cause.render())
    if log and (reports[0].first_error or reports[0].classifier):
        log.emit(
            "failure_diagnostic",
            check_name=first.name,
            first_error=reports[0].first_error,
            classifier=reports[0].classifier,
        )
    _w()._finish_exit(EXIT_REQUIRED_FAIL, "fail", log)
    return False

# pyrighter: edge
def _failure_run_is_fresh(j: CheckJudgment, repo: str) -> bool:
    """Only positive, fresh evidence permits acting on a failed attempt (#2512)."""
    stale_before = _w().STALE_READS
    run = _w().gh_json("api", f"repos/{repo}/actions/runs/{j.run_id}")
    if not isinstance(run, dict) or parse_check_status(run.get("status")) is not CheckRunStatus.COMPLETED:
        return False
    attempt = _w()._as_int(run.get("run_attempt"))
    if attempt is None or attempt != j.run_attempt:
        return False
    jobs = _w().paginate(f"repos/{repo}/actions/runs/{j.run_id}/attempts/{attempt}/jobs", "jobs")
    return (
        _w().STALE_READS == stale_before
        and jobs is not None
        and all(parse_check_status(job.get("status")) is CheckRunStatus.COMPLETED for job in jobs)
    )

def _rerun_since_verdict(verdict: Verdict, repo: str | None) -> int | None:
    """Return a run whose failure cannot safely be acted on; keep waiting."""
    if not repo:
        return None
    for j in verdict.failing:
        if j.run_id is None:
            continue
        if j.run_attempt is None or not _failure_run_is_fresh(j, repo):
            return j.run_id
    return None

def _is_required(
    c: CheckRow, required: set[str] | None, require_re: re.Pattern[str] | None
) -> bool:
    if require_re is not None:
        return bool(require_re.search(c.name))
    if not required:
        # No protection (None), no allowlist, OR protection that lists zero
        # checks (empty set): treat every check as required so a red lane
        # fails the wait immediately instead of the watcher idling until
        # the whole matrix — including the slow Mac lanes — finishes.
        return True
    return c.name in required

def _build_failure_report(c: CheckRow, repo: str | None) -> FailureReport:
    run_id = _extract_run_id_from_link(c.link)
    # A failing check's link is `…/actions/runs/<run>/job/<job>`. `job_id` was
    # declared for this and never assigned, so every probe fell back to the
    # run-level log — the one that is unavailable while the run is in
    # progress, which on this path it always is.
    job_id = c.job_id or _extract_job_id_from_link(c.link)
    first_err, classifier, unavailable = ("", None, "")
    if repo and (run_id or job_id):
        first_err, classifier, unavailable = _w().classify_failure_explained(repo, run_id, job_id)
    return _w().FailureReport(
        check=c,
        run_id=run_id,
        first_error=first_err,
        classifier=classifier,
        log_unavailable=unavailable,
    )

def _extract_run_id_from_link(link: str | None) -> str | None:
    if not link:
        return None
    m = re.search(r"/actions/runs/(\d+)", link)
    return m.group(1) if m else None

def _extract_job_id_from_link(link: str | None) -> str | None:
    if not link:
        return None
    m = re.search(r"/job/(\d+)", link)
    return m.group(1) if m else None

_GHD_MAX_TIMEOUT = 1800

_GHD_VERSION = re.compile(r"^ghd (\d+)\.(\d+)\.(\d+)(-[\w.-]+)?(?:\+[\w.-]+)?(?:\s|$)")

_GHD_EXITS = {
    (0, "checks_passed"): WatchExit.GREEN,
    (0, "merged"): WatchExit.GREEN,
    (3, "queued"): WatchExit.QUEUED,
    (4, "timeout"): WatchExit.TIMEOUT,
    (10, "check_failed"): WatchExit.REQUIRED_FAIL,
    (10, "dequeued"): WatchExit.EJECTED,
    (10, "closed"): WatchExit.PR_CLOSED,
}

_GHD_FALLBACK = {
    (11, "github_not_found"),
    (11, "github_forbidden"),
    (12, "github_auth_required"),
}

def _ghd_eligible(ns: argparse.Namespace, opts: CancelOptions) -> bool:
    # Explicit legacy policies are only implemented by the bundled watcher.
    return (
        _w()._gh_backend() is GhBackend.GHD
        and _w()._is_github_com_host()
        and not _w()._env_is_one(EnvKey.CLUD_PR_MERGE_WATCH_LEGACY)
        and not ns.legacy
        and ns.merge_wait
        and not any((ns.until, ns.land_when_ready, ns.enqueue_when_ready, opts.on))
        and ns.require is None
        and ns.max_queued is None
        and ns.no_checks_grace == _w().DEFAULT_NO_CHECKS_GRACE_SEC
        and ns.coderabbit_wait == DEFAULT_CODERABBIT_WAIT_SEC
        and ns.broker_wait
        and ns.timeout > 0
    )

def _ghd_supported(executable: str, log: WatchLog, deadline: float) -> bool:
    try:
        probe = _w().RunningProcess.run(
            [executable, "--version"],
            capture_output=True,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=min(2.0, max(0.001, deadline - time.monotonic())),
        )
    except (OSError, RuntimeError, TimeoutError, TimeoutExpired):
        return False
    version = _GHD_VERSION.match(probe.stdout or "")
    if probe.returncode != 0 or version is None:
        return False
    major, minor, patch, prerelease = version.groups()
    release = (int(major), int(minor), int(patch))
    supported = release > (0, 3, 0) or (release == (0, 3, 0) and prerelease is None)
    if not supported:
        log.emit("ghd_fallback", reason="unsupported_version")
    return supported

# pyrighter: edge
def _ghd_result(code: int, stdout: str, log: WatchLog) -> WatchExit | None:
    document: GhdDocumentWire
    try:
        document = json.loads(stdout)
    except (ValueError, TypeError):
        document = {}
    if not isinstance(document, dict):
        document = {}
    outcome, reason = document.get("outcome"), document.get("reason")
    if code in {11, 12} and isinstance(reason, str) and (code, reason) in _GHD_FALLBACK:
        log.emit("ghd_fallback", reason=reason, ghd_exit=code)
        return None
    verdict = _GHD_EXITS.get((code, outcome)) if isinstance(outcome, str) else None
    if verdict is None or not isinstance(outcome, str):
        print(f"GITHUB-UNREACHABLE  ghd pr-wait returned exit {code} without a known result")
        verdict, outcome = WatchExit.GITHUB_UNREACHABLE, "github_unreachable"
    else:
        label = "PR-STATE" if parse_ghd_outcome(outcome) in {GhdOutcome.MERGED, GhdOutcome.CLOSED} else "GHD"
        print(f"{label}  {outcome.upper()}")
        checks = document.get("failing_checks")
        if verdict == WatchExit.REQUIRED_FAIL and isinstance(checks, list):
            for check in checks:
                if isinstance(check, dict):
                    print(f"FAIL  {check.get('name', '')} {check.get('url', '')}".rstrip())
    log.emit("EXIT", code=verdict, reason=outcome, ghd_exit=code, result=document)
    log.close()
    return verdict

def _ghd_watch(repo: str, pr: int, deadline: float, log: WatchLog) -> WatchExit | None:
    executable = shutil.which("ghd")
    if executable is None or not re.fullmatch(r"[\w.-]+/[\w.-]+", repo, re.ASCII):
        return None
    if not _ghd_supported(executable, log, deadline):
        return None
    remaining = deadline - time.monotonic()
    if remaining <= 0:
        return _ghd_result(4, '{"outcome":"timeout"}', log)
    seconds = min(_GHD_MAX_TIMEOUT, math.ceil(remaining))
    try:
        result = _w().RunningProcess.run(
            [executable, "pr-wait", f"{repo}#{pr}", "--timeout", str(seconds)],
            capture_output=True,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=min(remaining, seconds + 30),
        )
    except (TimeoutError, TimeoutExpired):
        if seconds < remaining:
            log.emit("ghd_fallback", reason="child_timeout")
            return None
        return _ghd_result(4, '{"outcome":"timeout"}', log)
    except (OSError, RuntimeError):
        return None
    if result.returncode == 4 and seconds < remaining:
        log.emit("ghd_fallback", reason="ghd_timeout_cap")
        return None
    return _ghd_result(result.returncode, result.stdout or "", log)
