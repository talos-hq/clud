#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""Head-commit check judgment and failure log helpers for pr_merge_watch.py."""

from __future__ import annotations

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
from typing import TYPE_CHECKING, Any, NamedTuple, NoReturn, TextIO

from running_process import PIPE, RunningProcess, TimeoutExpired

_HOST: Any = None


def bind_host(mod: Any) -> None:
    global _HOST
    _HOST = mod


def _w() -> Any:
    return _HOST

if TYPE_CHECKING:
    from pr_merge_watch_models import (
        CheckItemWire, CommitStatusWire, JsonScalar, StepWire, WorkflowRunWire,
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
    from pr_merge_watch_progress import (
        BaseTriggers, EmptyRollupDecision, PR_TRIGGER_EVENTS, QUEUE_WARN_SEC,
        STEP_WARN_SEC, TriggerBranchFilter, WaitingGreen, WorkflowTexts,
        YamlChildLine, _BRANCH_FILTER_ATTRS, _GHD_EXITS, _GHD_FALLBACK,
        _GHD_MAX_TIMEOUT, _GHD_VERSION, _act_on_verdict, _block_children,
        _branch_glob, _build_failure_report, _empty_rollup_exit_reason, _exit_conflict,
        _exit_green, _exit_if_queued_too_long, _exit_no_checks, _extract_job_id_from_link,
        _extract_run_id_from_link, _failure_run_is_fresh, _ghd_eligible, _ghd_result,
        _ghd_supported, _ghd_watch, _has_active_head_run, _is_required,
        _now_epoch_ms, _parse_iso, _rerun_since_verdict, _rollup_checks_green,
        _summarize_job, _yaml_list, _yaml_scalar, aggregate_jobs,
        branch_filter_matches, emit_progress_report, fetch_head_commit_message, fetch_queued_jobs,
        fetch_run_jobs, fetch_workflow_presence, fetch_workflow_texts, immediate_no_checks_reason,
        triggers_for_base, workflow_triggers,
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

PASSING_CONCLUSIONS = {"success", "neutral", "skipped"}

MAX_PAGES = 50

PER_PAGE = 100

@dataclass(frozen=True)
class HeadChecks:
    """Raw REST data for one head commit, as GitHub returned it."""

    check_runs: list[CheckItemWire]
    workflow_runs: list[WorkflowRunWire]
    statuses: list[CommitStatusWire] = field(default_factory=list)

@dataclass
class CheckJudgment:
    """The judged state of one (workflow file, check name) group."""

    name: str
    workflow: str
    state: JudgmentState
    conclusion: str
    check_run_id: int | None
    run_id: int | None
    link: str | None
    required: bool
    workflow_broken: bool = False  # startup_failure: the workflow, not the code
    cancelled: bool = False  # the failure is derived from a cancellation
    # The owning run's attempt and status when judged: a cancel re-checks them.
    run_attempt: int | None = None
    run_status: RunStatus = RunStatus.NONE

    def as_check_row(self) -> CheckRow:
        bucket = {
            JudgmentState.PASS: "pass",
            JudgmentState.SUPERSEDED: "pass",
            JudgmentState.PENDING: "pending",
        }.get(self.state, "fail")
        return CheckRow(self.name, bucket, CheckRowState.from_wire(self.conclusion), self.link)

@dataclass
class Verdict:
    """What the head commit's checks say, after the supersession rule."""

    state: VerdictState
    judgments: list[CheckJudgment]
    failing: list[CheckJudgment]
    advisory_failing: list[CheckJudgment]
    # workflow key -> newest failing run id: the cancellation scope.
    failing_run_ids: RunIdMap
    missing: list[str]
    notes: list[str]

    @property
    def cancellation_derived(self) -> bool:
        return any(j.cancelled for j in self.failing)

def _as_int(value: JsonScalar) -> int | None:
    return value if isinstance(value, int) and not isinstance(value, bool) else None

def _lower(value: JsonScalar) -> str:
    return str(value or "").lower()

def _workflow_key(run: WorkflowRunWire) -> str:
    """The workflow's file path (or id), never its display `name:`."""
    path = run.get("path")
    if isinstance(path, str) and path:
        return path.split("@", 1)[0]
    workflow_id = _as_int(run.get("workflow_id"))
    if workflow_id is not None:
        return f"workflow:{workflow_id}"
    return f"run:{run.get('id')}"

def _is_cancelled(check: CheckItemWire | WorkflowRunWire) -> bool:
    return (
        parse_check_status(check) is CheckRunStatus.COMPLETED
        and parse_conclusion(check) is CheckConclusion.CANCELLED
    )

# pyrighter: edge
def _step_ran(step: StepWire | None) -> bool:
    if not isinstance(step, dict):
        return False
    raw_status = parse_raw_status_text(step)
    if raw_status and parse_check_status(raw_status) is not CheckRunStatus.QUEUED:
        return True
    return bool(_lower(step.get("conclusion")) or step.get("started_at") or step.get("startedAt"))

class StartEvidence(Enum):
    """What a job's record says about whether it ever started."""

    NEVER_STARTED = "never_started"
    STARTED = "started"
    NOT_RECORDED = "not_recorded"

def parse_start_evidence(item: CheckItemWire) -> StartEvidence:
    if "steps" in item:
        steps = item.get("steps")
        never = steps is None or (
            isinstance(steps, list) and not any(_step_ran(s) for s in steps)
        )
    elif "started_at" in item or "startedAt" in item:
        started = item.get("started_at") if "started_at" in item else item.get("startedAt")
        completed = item.get("completed_at") if "completed_at" in item else item.get("completedAt")
        never = started is None or (
            isinstance(started, str) and bool(started) and started == completed
        )
    else:
        return StartEvidence.NOT_RECORDED
    return StartEvidence.NEVER_STARTED if never else StartEvidence.STARTED

def is_zero_step_cancelled_job(item: CheckItemWire) -> bool:
    """True when GitHub cancelled a job before any step ran (#3008).

    Concurrency-group cancellations (e.g. `cancel-in-progress: false` dropping
    a queued job) conclude `cancelled` with an empty `steps` list (or only
    unstarted `queued` steps), or with `started_at` null / equal to
    `completed_at`. Those are not real failures and must never trigger
    fail-fast exits or run cancellation.
    """
    return _is_cancelled(item) and parse_start_evidence(item) is StartEvidence.NEVER_STARTED

def _matching_job(jobs: list[CheckItemWire], judgment: CheckJudgment) -> CheckItemWire | None:
    if judgment.check_run_id is not None:
        for job in jobs:
            if _as_int(job.get("id")) == judgment.check_run_id:
                return job
    for job in jobs:
        if job.get("name") == judgment.name:
            return job
    return None

@dataclass(frozen=True)
class RunAttemptKey:
    run_id: int
    attempt: int

@dataclass(frozen=True, order=True)
class RunOrderKey:
    created_at: float
    run_number: int
    run_id: int

@dataclass(frozen=True)
class CheckRunEntry:
    check: CheckItemWire
    run: WorkflowRunWire | None

@dataclass(frozen=True)
class CheckGroupKey:
    workflow_key: str
    check_name: str

def _find_zero_step_cancelled_ids(verdict: Verdict, repo: str) -> set[int]:
    """Inspect jobs for cancelled failures to find 0-step GitHub cancellations (#3008)."""
    by_run: dict[RunAttemptKey, list[CheckJudgment]] = {}
    for j in verdict.failing:
        if j.cancelled and j.run_id is not None and j.check_run_id is not None:
            by_run.setdefault(RunAttemptKey(j.run_id, j.run_attempt or 1), []).append(j)
    ignored: set[int] = set()
    for run_key, items in by_run.items():
        jobs = _w().paginate(
            f"repos/{repo}/actions/runs/{run_key.run_id}/attempts/{run_key.attempt}/jobs", "jobs"
        )
        if not jobs:
            continue
        for j in items:
            job = _matching_job(jobs, j)
            if job is not None and is_zero_step_cancelled_job(job) and j.check_run_id is not None:
                ignored.add(j.check_run_id)
    return ignored

def _is_skipped(check: CheckItemWire) -> bool:
    return (
        parse_check_status(check) is CheckRunStatus.COMPLETED
        and parse_conclusion(check) is CheckConclusion.SKIPPED
    )

def _run_succeeded(run: WorkflowRunWire | None) -> bool:
    """The workflow run finished, and GitHub concluded it `success`."""
    return (
        run is not None
        and parse_check_status(run) is CheckRunStatus.COMPLETED
        and parse_conclusion(run) is CheckConclusion.SUCCESS
    )

def _run_order(run: WorkflowRunWire) -> RunOrderKey:
    """Creation order of a workflow run: `created_at`, then `run_number` (#1710).

    Never the run id alone: two runs created in one second (a PR opened with a
    label fires `opened` and `labeled`) get ids in no reliable order.
    """
    return RunOrderKey(
        _w()._parse_iso(run.get("created_at")) or 0.0,
        _as_int(run.get("run_number")) or 0,
        _as_int(run.get("id")) or 0,
    )

def _created_before(run: WorkflowRunWire, anchor: WorkflowRunWire | None) -> bool:
    """`run` was provably created before `anchor` (#1710).

    The same second, or a missing timestamp, is ambiguous: not before.
    """
    if anchor is None:
        return False
    mine = _w()._parse_iso(run.get("created_at"))
    theirs = _w()._parse_iso(anchor.get("created_at"))
    return mine is not None and theirs is not None and mine < theirs

def _from_older_attempt(check: CheckItemWire, run: WorkflowRunWire | None) -> bool:
    """The check finished before its run's current attempt started (#1449).

    `gh run rerun --failed` keeps the run id and head SHA, and the old
    attempt's failed check stays effective until the new attempt registers
    its own check run.
    """
    if run is None or (_as_int(run.get("run_attempt")) or 1) < 2:
        return False
    completed = _w()._parse_iso(check.get("completed_at"))
    started = _w()._parse_iso(run.get("run_started_at"))
    return completed is not None and started is not None and completed < started

def _pass_is_superseded(check: CheckItemWire, run: WorkflowRunWire | None, head_runs: list[WorkflowRunWire]) -> bool:
    """A passing check that a still-unfinished run may overturn (#2338).

    True when a newer run of the same workflow on the head has not completed,
    or when the check's own run is being re-run (`gh run rerun`: attempt >= 2,
    not completed) and the pass is from the older attempt. Newer runs are
    ordered by `_run_order` (created_at, then run_number), so a same-second
    tie is broken correctly. An unfinished newer run (queued, waiting for
    approval, concurrency-queued) holds the pass at pending until it finishes
    or --timeout; this never yields a wrong GREEN.
    """
    if run is None:
        return False
    if parse_check_status(run) is not CheckRunStatus.COMPLETED and _from_older_attempt(check, run):
        return True
    key = _workflow_key(run)
    own = _run_order(run)
    return any(
        r["id"] != run["id"]
        and _workflow_key(r) == key
        and _run_order(r) > own
        and parse_check_status(r) is not CheckRunStatus.COMPLETED
        for r in head_runs
    )

def _effective(entries: list[CheckRunEntry]) -> CheckRunEntry:
    """The entry that stands for a group, in check-run id order.

    A cancelled check is replaced by anything newer. A newer cancellation
    never hides an older result, and a newer skip never hides an older result
    that actually ran.
    """
    ordered = sorted(entries, key=lambda entry: _as_int(entry.check.get("id")) or 0)
    current = ordered[0]
    for entry in ordered[1:]:
        check = entry.check
        if _is_cancelled(current.check):
            current = entry
        elif _is_cancelled(check):
            continue
        elif _is_skipped(check) and not _is_skipped(current.check):
            continue
        else:
            current = entry
    return current

# pyrighter: edge
def judge_check_runs(  # noqa: C901
    check_runs: list[CheckItemWire],
    workflow_runs: list[WorkflowRunWire],
    head_sha: str,
    required: set[str] | None,
    *,
    statuses: list[CommitStatusWire] | None = None,
    head_branch: str | None = None,
    require_re: re.Pattern[str] | None = None,
    runs_grace_elapsed: bool = False,
    ignored_check_run_ids: set[int] | frozenset[int] | None = None,
) -> Verdict:
    """Judge the head commit's checks. Pure: no network, no clock.

    `check_runs` are `repos/{r}/commits/{sha}/check-runs` items and
    `workflow_runs` are `actions/runs?head_sha=` items, all pages. See the
    module docstring for the supersession rule this implements.

    `runs_grace_elapsed` is retained for call-site compatibility; since #3017
    a missing required check with no finished head runs stays `pending` so
    slow self-hosted queues and `needs:` gates are never cut off early.
    """

    def is_required(name: str) -> bool:
        if require_re is not None:
            return bool(require_re.search(name))
        if not required:
            return True
        return name in required

    runs_by_id: dict[int, WorkflowRunWire] = {}
    runs_by_suite: dict[int, WorkflowRunWire] = {}
    for run in workflow_runs:
        if not isinstance(run, dict):
            continue
        run_id = _as_int(run.get("id"))
        if run_id is None:
            continue
        runs_by_id[run_id] = run
        suite = _as_int(run.get("check_suite_id"))
        if suite is not None:
            runs_by_suite[suite] = run

    def on_head(run: WorkflowRunWire) -> bool:
        if (
            parse_run_head_sha(run) != head_sha
            or parse_workflow_event(run) is WorkflowEvent.MERGE_GROUP
        ):
            return False
        branch = run.get("head_branch")
        return not (head_branch and branch and branch != head_branch)

    head_runs = [run for run in runs_by_id.values() if on_head(run)]

    def siblings(key: str, run_id: int) -> list[WorkflowRunWire]:
        return [r for r in head_runs if _workflow_key(r) == key and r["id"] != run_id]

    def newer_runs(key: str, run_id: int) -> list[WorkflowRunWire]:
        own = _run_order(runs_by_id[run_id])
        return [r for r in siblings(key, run_id) if _run_order(r) > own]

    def replacements(key: str, run_id: int) -> list[WorkflowRunWire]:
        """The runs that stand in for a cancelled run (#1710): any newer run,
        and any sibling that was not itself cancelled. A concurrency group
        cancels whichever run entered it first, so neither the id nor the
        run number says which one survives; the survivor is the live one."""
        own = _run_order(runs_by_id[run_id])
        return [r for r in siblings(key, run_id) if not _is_cancelled(r) or _run_order(r) > own]

    def resolve_replaced(key: str, run_id: int) -> JudgmentState | None:
        """pending/superseded when a replacement exists, else None."""
        found = replacements(key, run_id)
        if not found:
            return None
        return (
            JudgmentState.PENDING
            if any(parse_check_status(r) is not CheckRunStatus.COMPLETED for r in found)
            else JudgmentState.SUPERSEDED
        )

    # A cancelled run with a live sibling was superseded by concurrency: its
    # checks never stand for a group the live run also reports (#1710).
    superseded_runs = {
        r["id"]
        for r in head_runs
        if _is_cancelled(r)
        and any(not _is_cancelled(s) for s in siblings(_workflow_key(r), r["id"]))
    }

    groups: dict[CheckGroupKey, list[CheckRunEntry]] = {}
    for check in check_runs:
        if not isinstance(check, dict) or check.get("head_sha") != head_sha:
            continue
        name = check.get("name")
        if _as_int(check.get("id")) is None or not isinstance(name, str):
            continue
        run: WorkflowRunWire | None = None
        linked = _w()._extract_run_id_from_link(check.get("details_url") or check.get("html_url"))
        if linked:
            run = runs_by_id.get(int(linked))
        if run is None:
            suite = _as_int((check.get("check_suite") or {}).get("id"))
            if suite is not None:
                run = runs_by_suite.get(suite)
        if run is not None:
            if not on_head(run):
                continue
            key = _workflow_key(run)
        else:
            key = f"app:{(check.get('app') or {}).get('slug') or 'unknown'}"
        groups.setdefault(CheckGroupKey(key, name), []).append(CheckRunEntry(check, run))

    # Runs a cancellation has reached, even while they still read in_progress.
    runs_with_cancelled_check = {
        rid
        for entries in groups.values()
        for entry in entries
        if entry.run is not None
        and (rid := _as_int(entry.run.get("id"))) is not None
        and _is_cancelled(entry.check)
        and not is_zero_step_cancelled_job(entry.check)
        and not (
            ignored_check_run_ids is not None
            and _as_int(entry.check.get("id")) in ignored_check_run_ids
        )
    }

    judgments: list[CheckJudgment] = []
    notes: list[str] = []
    for group_key, entries in groups.items():
        key, name = group_key.workflow_key, group_key.check_name
        events = {str(entry.run.get("event")) for entry in entries if entry.run is not None}
        if len(events) > 1:
            notes.append(
                f"{name} ({key}) reported by runs from events {sorted(events)}; "
                "the newest check counts"
            )
        live = [e for e in entries if e.run is None or e.run["id"] not in superseded_runs]
        effective = _effective(live or entries)
        check, run = effective.check, effective.run
        status = parse_raw_status_text(check)
        status_kind = parse_check_status(status)
        conclusion = _lower(check.get("conclusion"))
        conclusion_kind = parse_conclusion(conclusion)
        run_id = _as_int(run.get("id")) if run is not None else None
        cancelled = False
        if status_kind is not CheckRunStatus.COMPLETED:
            state = JudgmentState.PENDING
        elif conclusion in PASSING_CONCLUSIONS:
            state = JudgmentState.PASS
        elif conclusion_kind is CheckConclusion.ACTION_REQUIRED:
            state = JudgmentState.APPROVAL_REQUIRED
        elif conclusion_kind is CheckConclusion.STALE:
            state = JudgmentState.STALE
        elif conclusion_kind is CheckConclusion.CANCELLED:
            check_id = _as_int(check.get("id"))
            if is_zero_step_cancelled_job(check) or (
                ignored_check_run_ids is not None
                and check_id is not None
                and check_id in ignored_check_run_ids
            ):
                state = JudgmentState.SUPERSEDED
                notes.append(f"{name} ({key}) was cancelled by GitHub with 0 steps run; ignored")
            else:
                cancelled = True
                if run is not None and parse_check_status(run) is not CheckRunStatus.COMPLETED:
                    state = JudgmentState.PENDING  # its own run is re-running
                else:
                    replaced = resolve_replaced(key, run_id) if run_id is not None else None
                    state = replaced or JudgmentState.FAIL
        elif _from_older_attempt(check, run):
            state = JudgmentState.PENDING  # a re-run attempt has not reported this check yet
        else:
            state = JudgmentState.FAIL
            # A failure in a cancelled run (an `if: always()` gate, a job that
            # `needs:` a cancelled one) is the cancellation's, not the code's:
            # a replacement run supersedes it. So does one in a run that is
            # still being cancelled, while it reads in_progress (#1710).
            if (
                run is not None
                and run_id is not None
                and (
                    parse_conclusion(run) is CheckConclusion.CANCELLED
                    or (
                        parse_check_status(run) is not CheckRunStatus.COMPLETED
                        and run_id in runs_with_cancelled_check
                    )
                )
            ):
                state = resolve_replaced(key, run_id) or state
            # A run's own conclusion can read `failure` before it settles on
            # `cancelled` (#2059): while a sibling of its workflow is still
            # live, a failure in a run a cancellation reached waits on it.
            elif (
                run_id is not None
                and run_id in runs_with_cancelled_check
                and any(
                    not _is_cancelled(s) and parse_check_status(s) is not CheckRunStatus.COMPLETED
                    for s in siblings(key, run_id)
                )
            ):
                state = JudgmentState.PENDING
        if state is JudgmentState.PASS and _pass_is_superseded(check, run, head_runs):
            state = JudgmentState.PENDING
        raw_link = check.get("details_url") or check.get("html_url")
        judgments.append(
            CheckJudgment(
                name=name,
                workflow=key,
                state=state,
                conclusion=conclusion or status,
                check_run_id=_as_int(check.get("id")),
                run_id=run_id,
                link=raw_link if isinstance(raw_link, str) and raw_link else None,
                required=is_required(name),
                workflow_broken=conclusion_kind is CheckConclusion.STARTUP_FAILURE,
                cancelled=cancelled,
                run_attempt=_as_int(run.get("run_attempt")) if run is not None else None,
                run_status=RunStatus.from_wire(run.get("status"))
                if run is not None
                else RunStatus.NONE,
            )
        )

    # Run-level results that produce no check runs at all.
    for run in head_runs:
        if parse_check_status(run) is not CheckRunStatus.COMPLETED:
            continue
        conclusion = _lower(run.get("conclusion"))
        run_conclusion = parse_conclusion(conclusion)
        if run_conclusion not in (CheckConclusion.STARTUP_FAILURE, CheckConclusion.ACTION_REQUIRED):
            continue
        key = _workflow_key(run)
        if newer_runs(key, run["id"]) or any(j.run_id == run["id"] for j in judgments):
            continue
        judgments.append(
            CheckJudgment(
                name=str(run.get("name") or key),
                workflow=key,
                state=(
                    JudgmentState.FAIL
                    if run_conclusion is CheckConclusion.STARTUP_FAILURE
                    else JudgmentState.APPROVAL_REQUIRED
                ),
                conclusion=conclusion,
                check_run_id=None,
                run_id=run["id"],
                link=run.get("html_url") or None,
                required=True,
                workflow_broken=run_conclusion is CheckConclusion.STARTUP_FAILURE,
            )
        )

    # Legacy commit statuses: newest per context (highest id when present).
    seen_contexts: set[str] = set()
    parsed_statuses = [
        item
        for raw_status in (statuses or [])
        if (item := parse_commit_status(raw_status)) is not None
    ]
    for status_item in sorted(parsed_statuses, key=lambda s: -s.status_id):
        if status_item.context in seen_contexts:
            continue
        seen_contexts.add(status_item.context)
        status_state = (
            JudgmentState.PASS
            if status_item.state is CommitStatusState.SUCCESS
            else JudgmentState.PENDING
            if status_item.state in (CommitStatusState.PENDING, CommitStatusState.EXPECTED)
            else JudgmentState.FAIL
        )
        judgments.append(
            CheckJudgment(
                name=status_item.context,
                workflow="status",
                state=status_state,
                conclusion=status_item.wire_text,
                check_run_id=None,
                run_id=None,
                link=status_item.target_url,
                required=is_required(status_item.context),
            )
        )

    missing: list[str] = []
    if required and require_re is None:
        reported = {j.name for j in judgments}
        missing = sorted(required - reported)
    all_runs_done = bool(head_runs) and all(
        parse_check_status(r) is CheckRunStatus.COMPLETED for r in head_runs
    )

    req = [j for j in judgments if j.required]
    real_failure_runs = {
        j.run_id
        for j in req
        if j.state is JudgmentState.FAIL and not j.cancelled and j.run_id is not None
    }
    # Fail-fast siblings of a real failure in the same run are not the cause.
    failing = [
        j
        for j in req
        if j.state is JudgmentState.FAIL and not (j.cancelled and j.run_id in real_failure_runs)
    ]
    advisory = [
        j
        for j in judgments
        if not j.required and j.state in (JudgmentState.FAIL, JudgmentState.STALE)
    ]
    failing_run_ids = RunIdMap()
    for j in failing:
        if j.run_id is None or parse_is_legacy_status_workflow(j.workflow):
            continue
        held = failing_run_ids.get(j.workflow)
        if held is None or _run_order(runs_by_id[j.run_id]) > _run_order(runs_by_id[held]):
            failing_run_ids[j.workflow] = j.run_id

    if any(j.state is JudgmentState.APPROVAL_REQUIRED for j in req):
        verdict_state = VerdictState.APPROVAL_REQUIRED
    elif failing:
        verdict_state = VerdictState.FAIL
    elif any(j.state is JudgmentState.STALE for j in req):
        verdict_state = VerdictState.STALE
    elif any(j.state is JudgmentState.PENDING for j in req):
        verdict_state = VerdictState.PENDING
    elif missing:
        # #3017: a missing required check with no finished head runs yet stays
        # pending (self-hosted queues and `needs:` gates can register minutes
        # after the push). Only finished head runs prove it will not report.
        verdict_state = VerdictState.NEVER_REPORTED if all_runs_done else VerdictState.PENDING
    elif not judgments:
        # A completed workflow is not evidence that any checks registered on
        # this head. Let the watcher keep waiting within its deadline (#2677).
        verdict_state = VerdictState.PENDING
    elif not any(
        j.state is JudgmentState.PASS
        and parse_conclusion(j.conclusion) is not CheckConclusion.SKIPPED
        for j in req
    ):
        # Skips alone prove nothing ran on this head (#1639): the aggregate
        # may not exist yet because it `needs:` still-queued jobs.
        verdict_state = VerdictState.PENDING
    elif (
        required
        and require_re is None
        and any(
            parse_conclusion(j.conclusion) is CheckConclusion.SKIPPED
            and not _run_succeeded(runs_by_id.get(j.run_id) if j.run_id is not None else None)
            for j in req
            if j.name in required
        )
    ):
        # A protected gate (`CI OK`) that skipped is no verdict, unless the run
        # that skipped it finished green: a tier that skips a protected job
        # (bosn's `ci-test` skips `Full CI coverage`) is satisfied, as GitHub
        # treats it, or a ready PR is watched forever (zackees/bosn#360).
        verdict_state = VerdictState.PENDING
    elif not required and require_re is None and not all_runs_done and head_runs:
        # Without branch protection every check is required, including the
        # ones a queued run has not created yet.
        verdict_state = VerdictState.PENDING
    else:
        verdict_state = VerdictState.PASS
    return Verdict(verdict_state, judgments, failing, advisory, failing_run_ids, missing, notes)

# pyrighter: edge
def _is_head_workflow_run(run: WorkflowRunWire | None, head_sha: str, head_branch: str | None = None) -> bool:
    """True when `run` is a non-merge-group Actions run on `head_sha`."""
    if not isinstance(run, dict):
        return False
    if (
        parse_run_head_sha(run) != head_sha
        or parse_workflow_event(run) is WorkflowEvent.MERGE_GROUP
    ):
        return False
    branch = run.get("head_branch")
    return not (head_branch and branch and branch != head_branch)

def has_active_head_workflow_run(
    workflow_runs: list[WorkflowRunWire],
    head_sha: str,
    *,
    head_branch: str | None = None,
) -> bool:
    """True when any Actions workflow run on `head_sha` is queued/in-progress (#3017)."""
    return any(
        _is_head_workflow_run(run, head_sha, head_branch)
        and _lower(run.get("status")) in ACTIVE_RUN_STATUSES
        for run in workflow_runs
    )

def fetch_head_workflow_runs(repo: str, head_sha: str) -> list[WorkflowRunWire] | None:
    """All Actions workflow runs for one commit, every page; None if unreadable."""
    if not head_sha:
        return None
    return _w().paginate(f"repos/{repo}/actions/runs?head_sha={head_sha}", "workflow_runs")

def fetch_head_checks(
    repo: str, head_sha: str, statuses: list[CommitStatusWire] | None = None
) -> HeadChecks | None:
    """All check runs and workflow runs for one commit, every page."""
    if not head_sha:
        return None
    check_runs = _w().paginate(f"repos/{repo}/commits/{head_sha}/check-runs?filter=all", "check_runs")
    if check_runs is None:
        return None
    runs = _w().fetch_head_workflow_runs(repo, head_sha)
    if runs is None:
        return None
    return HeadChecks(check_runs, runs, list(statuses or []))

# pyrighter: edge
def fetch_checks(pr: int, repo: str | None) -> list[CheckRow] | None:
    args = ["pr", "checks", str(pr), "--json", "name,bucket,state,link"]
    if repo:
        args = ["pr", "checks", str(pr), "--repo", repo, "--json", "name,bucket,state,link"]
    # `gh pr checks` returns exit 1 when ANY check failed even with --json;
    # capture stdout regardless.
    res = _w().gh(*args)
    if not res.stdout.strip():
        if re.search(r"no checks reported", res.stderr, re.IGNORECASE):
            return []
        return None
    try:
        rows = json.loads(res.stdout)
    except json.JSONDecodeError:
        return None
    if not isinstance(rows, list):
        return None
    return [
        CheckRow(
            name=str(r.get("name", "")),
            bucket=str(r.get("bucket", "pending")),
            state=CheckRowState.from_wire(r.get("state", "")),
            link=r.get("link") or None,
        )
        for r in rows
    ]

def _parse_classic_required_checks(data: object) -> set[str] | None:
    """Extract required check contexts from classic branch protection."""
    if not isinstance(data, dict):
        return None
    contexts = data.get("contexts")
    required = {str(context) for context in contexts} if isinstance(contexts, list) else set()
    checks = data.get("checks")
    if isinstance(checks, list):
        required.update(
            str(check["context"])
            for check in checks
            if isinstance(check, dict) and isinstance(check.get("context"), str)
        )
    return required

# pyrighter: edge
def _ruleset_rule_contexts(rule: object) -> list[str]:
    """Extract required status check contexts from one branch-ruleset rule."""
    if (
        not isinstance(rule, dict)
        or parse_ruleset_rule_type(rule.get("type")) is not RulesetRuleType.REQUIRED_STATUS_CHECKS
    ):
        return []
    params = rule.get("parameters")
    checks = params.get("required_status_checks") if isinstance(params, dict) else None
    if not isinstance(checks, list):
        return []
    return [
        entry["context"]
        for entry in checks
        if isinstance(entry, dict) and isinstance(entry.get("context"), str) and entry["context"]
    ]

def _parse_ruleset_required_checks(data: object) -> set[str] | None:
    """Extract required check contexts from `GET /repos/{repo}/rules/branches/{base}`."""
    if not isinstance(data, list):
        return None
    required: set[str] = set()
    for rule in data:
        required.update(_ruleset_rule_contexts(rule))
    return required

def fetch_required_check_names(repo: str, base_ref: str) -> set[str] | None:
    """Read required status checks from classic branch protection and branch rulesets.

    Always queries both `repos/{repo}/branches/{base_ref}/protection/required_status_checks`
    and `repos/{repo}/rules/branches/{base_ref}` and unions their contexts (#3017).

    Returns:
        - union of required check names from classic protection and rulesets;
        - empty set if at least one endpoint is readable and neither lists checks;
        - None if neither endpoint is readable (404 / permission error / API failure);
          callers should then fall back to --require allowlist.
    """
    classic = _parse_classic_required_checks(
        _w().gh_json("api", f"repos/{repo}/branches/{base_ref}/protection/required_status_checks")
    )
    ruleset = _parse_ruleset_required_checks(
        _w().gh_json("api", f"repos/{repo}/rules/branches/{base_ref}")
    )
    if classic is None and ruleset is None:
        return None
    return (classic or set()) | (ruleset or set())

LOG_PROBE_TIMEOUT_SEC = 25.0

LOG_EMPTY_RETRY_DELAY_SEC = 3.0

def _log_failure_reason(source: str, res: GhResult) -> str:
    """Why one log source produced nothing, in a few words."""
    if res.exit_code == 124:
        return f"{source} timed out after {LOG_PROBE_TIMEOUT_SEC:g}s"
    if res.ok:
        return f"{source} returned an empty log"
    detail = (res.stderr or res.stdout).strip()
    if "still in progress" in detail:
        return f"{source} refused while the run is still in progress"
    first = detail.splitlines()[0][:160] if detail else f"exit {res.exit_code}"
    return f"{source} failed ({first})"

class FailureLogResult(NamedTuple):
    log: str
    unavailable: str

class FailureClassification(NamedTuple):
    first_error: str
    label: str | None

class FailureClassificationExplained(NamedTuple):
    first_error: str
    label: str | None
    unavailable: str

def fetch_failure_log_explained(
    repo: str, run_id: str | None, job_id: str | None
) -> FailureLogResult:
    """`(log, why_unavailable)`: exactly one of the two is non-empty.

    Same sources and order as `fetch_failure_log`; the second value names
    each source that produced nothing and why (#1631), so a missing first
    error line is explained rather than silent.
    """
    reasons: list[str] = []
    if job_id:
        args = (
            "api",
            f"repos/{repo}/actions/jobs/{job_id}/logs",
            "--allow-escape-sequences",
        )
        res = _w().gh(*args, timeout=LOG_PROBE_TIMEOUT_SEC)
        if res.ok and not res.stdout.strip():
            # The job has concluded (it is being reported as failed), so an
            # empty body is an upload lag, not "no log". Retry once.
            time.sleep(LOG_EMPTY_RETRY_DELAY_SEC)
            res = _w().gh(*args, timeout=LOG_PROBE_TIMEOUT_SEC)
        if res.ok and res.stdout.strip():
            return FailureLogResult(normalize_log(strip_ansi(res.stdout)), "")
        reasons.append(_log_failure_reason("job log", res))
    if run_id:
        res = _w().gh(
            "run",
            "view",
            run_id,
            "--repo",
            repo,
            "--log-failed",
            timeout=LOG_PROBE_TIMEOUT_SEC,
        )
        if res.ok and res.stdout.strip():
            return FailureLogResult(normalize_log(strip_ansi(res.stdout)), "")
        reasons.append(_log_failure_reason("run log", res))
    return FailureLogResult("", "; ".join(reasons) or "no job or run id")

def fetch_failure_log(repo: str, run_id: str | None, job_id: str | None) -> str:
    """The failing job's log, normalized, or `""` if it cannot be read now.

    Prefers the REST **job** endpoint. `gh run view --log-failed` resolves the
    whole *run*, and GitHub refuses that while any job is still going —
    `run … is still in progress; logs will be available when it is complete`.
    On the fail-fast path the run is in progress by definition, so the
    run-level probe returns nothing exactly when the caller needs it most.
    The job endpoint serves a finished job's log regardless of its siblings.
    """
    return _w().fetch_failure_log_explained(repo, run_id, job_id)[0]

ANSI_ESCAPE = re.compile(r"\x1b\[[0-9;]*[A-Za-z]")

def strip_ansi(text: str) -> str:
    return ANSI_ESCAPE.sub("", text)

FIRST_ERROR_PATTERNS: list[re.Pattern[str]] = [
    re.compile(r"^##\[error\]"),
    # A harness's own preflight refusal (`FATAL [pre-extract]: insufficient
    # free disk ...`) names the cause in plain text (#2457).
    re.compile(r"^FATAL\b"),
    re.compile(r"^FAILED \S"),
    re.compile(r"^test result: FAILED"),
    re.compile(r"^--- FAILED"),
    re.compile(r"^thread .*? panicked at"),
    re.compile(r"^error(\[E\d+\])?:"),
    re.compile(r"^Error:"),
    re.compile(r"^Diff in "),
]

PANIC_THREAD = re.compile(r"^thread '([^']+)'(?: \(\d+\))? panicked at")

CARGO_TEST_OK = re.compile(r"^test (\S+) \.\.\. ok\b")

def first_error_line(sample: str) -> str:
    """The first line that names why the job failed, or `""`.

    Passing cargo test lines are skipped explicitly rather than filtered by
    pattern precision, because a test may legitimately be *named* after the
    failure mode it guards ("..._not_panicked_on") and no error pattern can
    tell that apart from a real panic by content alone.

    A panic printed by a test that then reports `... ok` (a deliberate,
    caught panic) is skipped too (#1616): it is not why the job failed.
    """
    lines = [raw.strip() for raw in sample.splitlines()]
    passed = {m.group(1) for line in lines if (m := CARGO_TEST_OK.match(line))}
    for line in lines:
        if not line or CARGO_TEST_OUTCOME.match(line) or GENERIC_STEP_EXIT.match(line):
            continue
        panic = PANIC_THREAD.match(line)
        if panic and panic.group(1) in passed:
            continue
        for pattern in FIRST_ERROR_PATTERNS:
            if pattern.search(line):
                return GHA_ANNOTATION.sub("", line).strip()
    return ""

def classify_failure(repo: str, run_id: str | None, job_id: str | None) -> FailureClassification:
    """Read the failing job's log and classify the first error.

    Returns (first_error_line, classifier_label).
    """
    explained = classify_failure_explained(repo, run_id, job_id)
    return FailureClassification(explained.first_error, explained.label)

def classify_failure_explained(
    repo: str, run_id: str | None, job_id: str | None
) -> FailureClassificationExplained:
    """`classify_failure` plus why the log was unavailable (`""` if read)."""
    sample, unavailable = _w().fetch_failure_log_explained(repo, run_id, job_id)
    if not sample:
        return FailureClassificationExplained("", None, unavailable)
    first_err = first_error_line(sample)
    label = None
    for pattern, lbl in CLASSIFIERS:
        if pattern.search(sample):
            label = lbl
            break
    return FailureClassificationExplained(first_err, label, "")

FIRST_ERROR_CAP_CHARS = 1000

ROOT_CAUSE_REPORTS = 3

def root_cause_reports(primary, advisory, build) -> list:
    """Reports for the jobs behind an uninformative required failure.

    A gate such as `CI OK` fails only because the jobs it needs failed, and its
    log holds nothing but the runner's exit line. Diagnose up to
    `ROOT_CAUSE_REPORTS` of the failing advisory jobs instead, so one watcher
    call ends with the real errors.
    """
    if primary.first_error or primary.classifier:
        return []
    return [build(item) for item in advisory[:ROOT_CAUSE_REPORTS]]

@dataclass
class FailureReport:
    check: CheckRow
    run_id: str | None
    first_error: str
    classifier: str | None
    # #1631: why no log could be read; rendered so the gap is not silent.
    log_unavailable: str = ""

    def render(self) -> str:
        lines = [
            f"FAIL  {self.check.name}",
            f"  conclusion: {self.check.state.to_wire() or self.check.bucket}",
        ]
        if self.check.link:
            lines.append(f"  link:       {self.check.link}")
        if self.run_id:
            lines.append(f"  log probe:  gh run view {self.run_id} --log-failed | tail -100")
        if self.first_error:
            first = self.first_error
            if len(first) > FIRST_ERROR_CAP_CHARS:
                # #1676: one minified/joined log line must not flood stdout.
                first = (
                    f"{first[:FIRST_ERROR_CAP_CHARS]} [TRUNCATED: showed "
                    f"{FIRST_ERROR_CAP_CHARS} of {len(self.first_error)} chars; "
                    "full log via the log probe above]"
                )
            lines.append(f"  first error: {first}")
        elif self.log_unavailable:
            lines.append(f"  log unavailable: {self.log_unavailable}")
        if self.classifier:
            lines.append(f"  classifier: {self.classifier}")
        return "\n".join(lines)
