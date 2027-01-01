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
from typing import TYPE_CHECKING, Any, NamedTuple, NoReturn, TextIO, TypedDict

from running_process import PIPE, RunningProcess, TimeoutExpired

_HOST: Any = None


def bind_host(mod: Any) -> None:
    global _HOST
    _HOST = mod


def _w() -> Any:
    return _HOST

if TYPE_CHECKING:
    from pr_merge_watch_models import (
        ACTIVE_RUN_STATUSES, BrokerOutcome, CANCEL_MODE_CHOICES, CANCEL_ON_CHOICES,
        CANCEL_ON_DEFAULTS, CARGO_TEST_OUTCOME, CLASSIFIERS, CODERABBIT_ABSENT_GRACE_SEC,
        CODERABBIT_CONFIG_FILES, CODERABBIT_RECHECK_POLLS, CODERABBIT_STATUS_CONTEXT,
        CancelTrigger, CheckBucket, CheckConclusion, CheckCounts, CheckRow, CheckRowState,
        CheckRunStatus, ClassifierRule, CodeRabbitOutcome, CommitStatusState,
        DEFAULT_CODERABBIT_WAIT_SEC, DEFAULT_NO_CHECKS_GRACE_SEC, DEFAULT_TIMEOUT_SEC,
        EXIT_APPROVAL_REQUIRED, EXIT_CONFLICT, EXIT_EJECTED, EXIT_GITHUB_UNREACHABLE,
        EXIT_GREEN, EXIT_NEVER_REPORTED, EXIT_NOT_ENQUEUED, EXIT_NO_CHECKS, EXIT_PR_CLOSED,
        EXIT_QUEUED, EXIT_REQUIRED_FAIL, EXIT_REVIEW_ACTIVITY, EXIT_STALE, EXIT_TIMEOUT,
        EXIT_UNMERGEABLE, EXIT_USAGE, EnqueueRefusal, EnvKey, GENERIC_STEP_EXIT, GHA_ANNOTATION,
        GH_CALL_TIMEOUT_SEC, GhBackend, GhResult, GhSubcmd, GhdOutcome, HeadBranchAction,
        JsonScalar, JudgmentState, LOG_LINE_PREFIX, LegacyCommitStatus,
        MAX_CONSECUTIVE_API_FAILURES, MAX_LOG_LINES, MERGEABLE_UNKNOWN_MAX_POLLS,
        MergeMethodKind, MergeState, NO_CHECKS_SETTLE_SEC, PRState, QUEUED_STATUSES,
        QueueDropReason, RulesetEnforcement, RulesetRuleType, RulesetTarget, RunIdMap,
        RunStatus, SKIP_CI_MARKER, VerdictState, WatchExit, WatchLog, WatchLogEvent,
        WorkflowEvent, _LEGACY_STATUS_WORKFLOW, _TIMEOUT_DROP_RE, _UsageParser, _parse_bucket,
        _parse_iso, _print_triggers, _repo_slug, _resolve_cancel_options, _utc_now, _utc_text,
        _watch_root, check_counts, normalize_log, parse_args, parse_broker_outcome,
        parse_cancel_triggers, parse_check_status, parse_commit_status,
        parse_commit_status_state, parse_conclusion, parse_enqueue_refusal, parse_gh_subcmd,
        parse_ghd_outcome, parse_is_legacy_status_workflow, parse_queue_drop_reason,
        parse_ruleset_enforcement, parse_ruleset_rule_type, parse_ruleset_target,
        parse_watch_log_event, parse_workflow_event,
    )
    from pr_merge_watch_records import (
        Check, CheckItemWire, CommitStatusWire, StartEvidence, StepWire, WorkflowRun,
        WorkflowRunWire, _METHOD_FLAGS, parse_checks, parse_classic_required_checks,
        parse_ruleset_required_checks, parse_workflow_runs,
    )
    from pr_merge_watch_reviews import (
        CODERABBIT_LOGINS, CancelMode, CancelOptions, CodeRabbitObservation, CodeRabbitProbe,
        CodeRabbitProbeState, CodeRabbitSignature, CodeRabbitState, CodeRabbitStatusRead,
        GateSnapshot, PrUrlRef, ReviewState, SelectorError, WatchKilled, YamlPathEntry,
        _GITHUB_PR_URL, _GITHUB_REMOTE, _MAX_ROLLUP_PAGES, _REVIEWS_PAGE_QUERY,
        _ROLLUP_PAGE_QUERY, _THREADS_PAGE_QUERY, _THREAD_COMMENTS_PAGE_QUERY,
        _all_node_connection, _all_rollup_contexts, _cancel_for_exit, _exit_after_cancel,
        _exit_unreachable, _finish_exit, _git_line, _git_origin_url, _is_coderabbit,
        _is_coderabbit_context, _keep_failing_run, _report_cancel, _resolve_origin_repo,
        _snapshot_gap, cancel_pr_runs, classify_coderabbit,
        coderabbit_config_disables_auto_review, coderabbit_gate_note, coderabbit_status_age,
        coderabbit_status_outcome, fetch_coderabbit, fetch_coderabbit_status,
        fetch_coderabbit_suppressed, fetch_gate_snapshot, github_pr_from_url,
        github_repo_from_url, install_kill_handlers, newest_coderabbit_status, probe_coderabbit,
        resolve_pr_selector,
    )
    from pr_merge_watch_progress import (
        BaseTriggers, EmptyRollupDecision, PR_TRIGGER_EVENTS, QUEUE_WARN_SEC, STEP_WARN_SEC,
        TriggerBranchFilter, WaitingGreen, WorkflowTexts, YamlChildLine, _BRANCH_FILTER_ATTRS,
        _GHD_EXITS, _GHD_FALLBACK, _GHD_MAX_TIMEOUT, _GHD_VERSION, _act_on_verdict,
        _block_children, _branch_glob, _build_failure_report, _empty_rollup_exit_reason,
        _exit_conflict, _exit_green, _exit_if_queued_too_long, _exit_no_checks,
        _extract_job_id_from_link, _extract_run_id_from_link, _failure_run_is_fresh,
        _ghd_eligible, _ghd_result, _ghd_supported, _ghd_watch, _has_active_head_run,
        _is_required, _now_epoch_ms, _rerun_since_verdict, _rollup_checks_green, _summarize_job,
        _yaml_list, _yaml_scalar, aggregate_jobs, branch_filter_matches, emit_progress_report,
        fetch_head_commit_message, fetch_queued_jobs, fetch_run_jobs, fetch_workflow_presence,
        fetch_workflow_texts, immediate_no_checks_reason, triggers_for_base, workflow_triggers,
    )
    from pr_merge_watch_land import (
        ENQUEUE_GRACE_POLLS, ENQUEUE_MUTATION, FailedMergeGroupJob, FollowBudget,
        HeadBranchDecision, MERGE_GROUP_FAILURES, MERGE_QUEUE_PROBE, MERGE_QUEUE_QUERY,
        MergeFollow, MergeGroupRunJobs, MergeMethodChoice, QueueEntryState, QueueExit,
        QueuePosition, QueueRemoval, QueueState, READY_QUERY, Readiness, ReadinessProblem,
        RemovalCandidate, Strategy, StrategyKey, StrategyKind, _STATE_CODES,
        _UNTIL_MERGED_LABELS, _drop_allows_requeue, _enqueue_step, _history_uses_merge_commits,
        _merge_group_verdict, _merge_rejected, _poll_queue, _pr_gate_problem, _queue_probe,
        _queue_rulesets, _queue_verdict, _read_queue, _refuse, _required_check_problem,
        _ruleset_targets, _stamp, after_merge_branch, cached_strategy, choose_merge_method,
        current_attempt_runs, detect_strategy, enqueue_pr, failed_merge_group_job,
        fetch_merge_group_jobs, fetch_merged_at, fetch_queue_state, fetch_readiness,
        follow_merge, head_branch_decision, is_timeout_drop, judge_readiness, maybe_enqueue,
        maybe_merge_direct, merge_group_cause, merge_group_failure, merge_pr_direct,
        parse_queue_state,
    )

PASSING_CONCLUSIONS = {
    CheckConclusion.SUCCESS,
    CheckConclusion.NEUTRAL,
    CheckConclusion.SKIPPED,
}

MAX_PAGES = 50

PER_PAGE = 100

@dataclass(frozen=True)
class HeadChecks:
    """The REST records of one head commit."""

    check_runs: list[Check]
    workflow_runs: list[WorkflowRun]
    statuses: list[LegacyCommitStatus] = field(default_factory=list)

@dataclass
class CheckJudgment:
    """The judged state of one (workflow file, check name) group."""

    name: str
    workflow: str
    state: JudgmentState
    conclusion: CheckConclusion
    # GitHub's word for the conclusion, or for the status until there is one.
    wire_text: str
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
        return CheckRow(self.name, bucket, CheckRowState.from_wire(self.wire_text), self.link)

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

def _is_cancelled(item: Check | WorkflowRun) -> bool:
    return item.status is RunStatus.COMPLETED and item.conclusion is CheckConclusion.CANCELLED

def is_zero_step_cancelled_job(item: Check) -> bool:
    """True when GitHub cancelled a job before any step ran (#3008).

    Concurrency-group cancellations (e.g. `cancel-in-progress: false` dropping
    a queued job) conclude `cancelled` with an empty `steps` list (or only
    unstarted `queued` steps), or with `started_at` null / equal to
    `completed_at`. Those are not real failures and must never trigger
    fail-fast exits or run cancellation.
    """
    return _is_cancelled(item) and item.start is StartEvidence.NEVER_STARTED

def _matching_job(jobs: list[Check], judgment: CheckJudgment) -> Check | None:
    if judgment.check_run_id is not None:
        for job in jobs:
            if job.check_id == judgment.check_run_id:
                return job
    for job in jobs:
        if job.name == judgment.name:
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
    check: Check
    run: WorkflowRun | None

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
        jobs = parse_checks(
            _w().paginate(
                f"repos/{repo}/actions/runs/{run_key.run_id}/attempts/{run_key.attempt}/jobs",
                "jobs",
            )
        )
        for j in items:
            job = _matching_job(jobs, j)
            if job is not None and is_zero_step_cancelled_job(job) and j.check_run_id is not None:
                ignored.add(j.check_run_id)
    return ignored

def _is_skipped(check: Check) -> bool:
    return (
        check.status is RunStatus.COMPLETED
        and check.conclusion is CheckConclusion.SKIPPED
    )

def _run_succeeded(run: WorkflowRun | None) -> bool:
    """The workflow run finished, and GitHub concluded it `success`."""
    return (
        run is not None
        and run.status is RunStatus.COMPLETED
        and run.conclusion is CheckConclusion.SUCCESS
    )

def _run_order(run: WorkflowRun) -> RunOrderKey:
    """Creation order of a workflow run: `created_at`, then `run_number` (#1710).

    Never the run id alone: two runs created in one second (a PR opened with a
    label fires `opened` and `labeled`) get ids in no reliable order.
    """
    return RunOrderKey(run.created_at or 0.0, run.run_number, run.run_id)

def _created_before(run: WorkflowRun, anchor: WorkflowRun | None) -> bool:
    """`run` was provably created before `anchor` (#1710).

    The same second, or a missing timestamp, is ambiguous: not before.
    """
    if anchor is None:
        return False
    mine, theirs = run.created_at, anchor.created_at
    return mine is not None and theirs is not None and mine < theirs

def _from_older_attempt(check: Check, run: WorkflowRun | None) -> bool:
    """The check finished before its run's current attempt started (#1449).

    `gh run rerun --failed` keeps the run id and head SHA, and the old
    attempt's failed check stays effective until the new attempt registers
    its own check run.
    """
    if run is None or (run.attempt or 1) < 2:
        return False
    completed, started = check.completed_at, run.started_at
    return completed is not None and started is not None and completed < started

def _pass_is_superseded(check: Check, run: WorkflowRun | None, head_runs: list[WorkflowRun]) -> bool:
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
    if run.status is not RunStatus.COMPLETED and _from_older_attempt(check, run):
        return True
    own = _run_order(run)
    return any(
        r.run_id != run.run_id
        and r.workflow_key == run.workflow_key
        and _run_order(r) > own
        and r.status is not RunStatus.COMPLETED
        for r in head_runs
    )

def _effective(entries: list[CheckRunEntry]) -> CheckRunEntry:
    """The entry that stands for a group, in check-run id order.

    A cancelled check is replaced by anything newer. A newer cancellation
    never hides an older result, and a newer skip never hides an older result
    that actually ran.
    """
    ordered = sorted(entries, key=lambda entry: entry.check.check_id or 0)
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

def judge_check_runs(  # noqa: C901
    check_runs: list[Check],
    workflow_runs: list[WorkflowRun],
    head_sha: str,
    required: set[str] | None,
    *,
    statuses: list[LegacyCommitStatus] | None = None,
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

    runs_by_id: dict[int, WorkflowRun] = {}
    runs_by_suite: dict[int, WorkflowRun] = {}
    for run in workflow_runs:
        runs_by_id[run.run_id] = run
        if run.suite_id is not None:
            runs_by_suite[run.suite_id] = run

    head_runs = [
        run for run in runs_by_id.values() if _is_head_workflow_run(run, head_sha, head_branch)
    ]

    def siblings(key: str, run_id: int) -> list[WorkflowRun]:
        return [r for r in head_runs if r.workflow_key == key and r.run_id != run_id]

    def newer_runs(key: str, run_id: int) -> list[WorkflowRun]:
        own = _run_order(runs_by_id[run_id])
        return [r for r in siblings(key, run_id) if _run_order(r) > own]

    def replacements(key: str, run_id: int) -> list[WorkflowRun]:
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
            if any(r.status is not RunStatus.COMPLETED for r in found)
            else JudgmentState.SUPERSEDED
        )

    # A cancelled run with a live sibling was superseded by concurrency: its
    # checks never stand for a group the live run also reports (#1710).
    superseded_runs = {
        r.run_id
        for r in head_runs
        if _is_cancelled(r)
        and any(not _is_cancelled(s) for s in siblings(r.workflow_key, r.run_id))
    }

    groups: dict[CheckGroupKey, list[CheckRunEntry]] = {}
    for check in check_runs:
        name = check.name
        if check.head_sha != head_sha or check.check_id is None or name is None:
            continue
        run: WorkflowRun | None = None
        linked = _w()._extract_run_id_from_link(check.link)
        if linked:
            run = runs_by_id.get(int(linked))
        if run is None and check.suite_id is not None:
            run = runs_by_suite.get(check.suite_id)
        if run is not None:
            if not _is_head_workflow_run(run, head_sha, head_branch):
                continue
            key = run.workflow_key
        else:
            key = f"app:{check.app_slug}"
        groups.setdefault(CheckGroupKey(key, name), []).append(CheckRunEntry(check, run))

    # Runs a cancellation has reached, even while they still read in_progress.
    runs_with_cancelled_check = {
        entry.run.run_id
        for entries in groups.values()
        for entry in entries
        if entry.run is not None
        and _is_cancelled(entry.check)
        and not is_zero_step_cancelled_job(entry.check)
        and not (
            ignored_check_run_ids is not None
            and entry.check.check_id in ignored_check_run_ids
        )
    }

    judgments: list[CheckJudgment] = []
    notes: list[str] = []
    for group_key, entries in groups.items():
        key, name = group_key.workflow_key, group_key.check_name
        events = {entry.run.event_text for entry in entries if entry.run is not None}
        if len(events) > 1:
            notes.append(
                f"{name} ({key}) reported by runs from events {sorted(events)}; "
                "the newest check counts"
            )
        live = [e for e in entries if e.run is None or e.run.run_id not in superseded_runs]
        effective = _effective(live or entries)
        check, run = effective.check, effective.run
        conclusion = check.conclusion
        run_id = run.run_id if run is not None else None
        cancelled = False
        if check.status is not RunStatus.COMPLETED:
            state = JudgmentState.PENDING
        elif conclusion in PASSING_CONCLUSIONS:
            state = JudgmentState.PASS
        elif conclusion is CheckConclusion.ACTION_REQUIRED:
            state = JudgmentState.APPROVAL_REQUIRED
        elif conclusion is CheckConclusion.STALE:
            state = JudgmentState.STALE
        elif conclusion is CheckConclusion.CANCELLED:
            if is_zero_step_cancelled_job(check) or (
                ignored_check_run_ids is not None
                and check.check_id is not None
                and check.check_id in ignored_check_run_ids
            ):
                state = JudgmentState.SUPERSEDED
                notes.append(f"{name} ({key}) was cancelled by GitHub with 0 steps run; ignored")
            else:
                cancelled = True
                if run is not None and run.status is not RunStatus.COMPLETED:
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
                    run.conclusion is CheckConclusion.CANCELLED
                    or (
                        run.status is not RunStatus.COMPLETED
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
                    not _is_cancelled(s) and s.status is not RunStatus.COMPLETED
                    for s in siblings(key, run_id)
                )
            ):
                state = JudgmentState.PENDING
        if state is JudgmentState.PASS and _pass_is_superseded(check, run, head_runs):
            state = JudgmentState.PENDING
        judgments.append(
            CheckJudgment(
                name=name,
                workflow=key,
                state=state,
                conclusion=conclusion,
                wire_text=check.conclusion_text or check.status_text,
                check_run_id=check.check_id,
                run_id=run_id,
                link=check.link,
                required=is_required(name),
                workflow_broken=conclusion is CheckConclusion.STARTUP_FAILURE,
                cancelled=cancelled,
                run_attempt=run.attempt if run is not None else None,
                run_status=run.status if run is not None else RunStatus.NONE,
            )
        )

    # Run-level results that produce no check runs at all.
    for run in head_runs:
        if run.status is not RunStatus.COMPLETED:
            continue
        if run.conclusion not in (CheckConclusion.STARTUP_FAILURE, CheckConclusion.ACTION_REQUIRED):
            continue
        key = run.workflow_key
        if newer_runs(key, run.run_id) or any(j.run_id == run.run_id for j in judgments):
            continue
        judgments.append(
            CheckJudgment(
                name=run.name or key,
                workflow=key,
                state=(
                    JudgmentState.FAIL
                    if run.conclusion is CheckConclusion.STARTUP_FAILURE
                    else JudgmentState.APPROVAL_REQUIRED
                ),
                conclusion=run.conclusion,
                wire_text=run.conclusion_text,
                check_run_id=None,
                run_id=run.run_id,
                link=run.html_url,
                required=True,
                workflow_broken=run.conclusion is CheckConclusion.STARTUP_FAILURE,
            )
        )

    # Legacy commit statuses: newest per context (highest id when present).
    seen_contexts: set[str] = set()
    for status_item in sorted(statuses or [], key=lambda s: -s.status_id):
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
                conclusion=parse_conclusion(status_item.wire_text),
                wire_text=status_item.wire_text,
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
        r.status is RunStatus.COMPLETED for r in head_runs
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
        and j.conclusion is not CheckConclusion.SKIPPED
        for j in req
    ):
        # Skips alone prove nothing ran on this head (#1639): the aggregate
        # may not exist yet because it `needs:` still-queued jobs.
        verdict_state = VerdictState.PENDING
    elif (
        required
        and require_re is None
        and any(
            j.conclusion is CheckConclusion.SKIPPED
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

def _is_head_workflow_run(
    run: WorkflowRun, head_sha: str, head_branch: str | None = None
) -> bool:
    """True when `run` is a non-merge-group Actions run on `head_sha`."""
    if run.head_sha != head_sha or run.event is WorkflowEvent.MERGE_GROUP:
        return False
    branch = run.head_branch
    return not (head_branch and branch and branch != head_branch)

def has_active_head_workflow_run(
    workflow_runs: list[WorkflowRun],
    head_sha: str,
    *,
    head_branch: str | None = None,
) -> bool:
    """True when any Actions workflow run on `head_sha` is queued/in-progress (#3017)."""
    return any(
        _is_head_workflow_run(run, head_sha, head_branch)
        and run.status in ACTIVE_RUN_STATUSES
        for run in workflow_runs
    )

def fetch_head_workflow_runs(repo: str, head_sha: str) -> list[WorkflowRun] | None:
    """All Actions workflow runs for one commit, every page; None if unreadable."""
    if not head_sha:
        return None
    runs = _w().paginate(f"repos/{repo}/actions/runs?head_sha={head_sha}", "workflow_runs")
    return parse_workflow_runs(runs) if runs is not None else None

def fetch_head_checks(
    repo: str, head_sha: str, statuses: list[LegacyCommitStatus] | None = None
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
    return HeadChecks(parse_checks(check_runs), runs, list(statuses or []))

class CheckRowWire(TypedDict, total=False):
    name: str
    bucket: str
    state: str
    link: str | None

def parse_check_rows(stdout: str) -> list[CheckRow] | None:
    """`gh pr checks --json name,bucket,state,link`; None when malformed."""
    try:
        rows: list[CheckRowWire] = json.loads(stdout)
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
    return parse_check_rows(res.stdout)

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
    classic = parse_classic_required_checks(
        _w().gh_json("api", f"repos/{repo}/branches/{base_ref}/protection/required_status_checks")
    )
    ruleset = parse_ruleset_required_checks(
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
