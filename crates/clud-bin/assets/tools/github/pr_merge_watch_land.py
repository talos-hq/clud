#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""Merge queue follow, readiness, enqueue, direct landing, and branch cleanup for pr_merge_watch.py."""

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
        CheckItemWire, CommitWire, FreeText, GraphqlReplyWire, JsonScalar, Mergeability,
        PullWire, RollupConnectionWire, RollupNodeWire, WorkflowRunWire,
        parse_graphql_repository, parse_mergeability,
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

class RepoWire(TypedDict, total=False):
    default_branch: str | None
    delete_branch_on_merge: bool | None
    allow_squash_merge: bool
    allow_merge_commit: bool
    allow_rebase_merge: bool

class RefNameWire(TypedDict, total=False):
    include: list[str]
    exclude: list[str]

class RulesetConditionsWire(TypedDict, total=False):
    ref_name: RefNameWire | None

class RulesetRuleWire(TypedDict, total=False):
    type: str

class RulesetWire(TypedDict, total=False):
    id: int
    name: str | None
    rules: list[RulesetRuleWire]
    target: str
    enforcement: str
    conditions: RulesetConditionsWire | None

ENQUEUE_GRACE_POLLS = 3

MERGE_GROUP_FAILURES = {"failure", "timed_out", "startup_failure", "action_required"}

MERGE_QUEUE_QUERY = """
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      state
      baseRefName
      autoMergeRequest { enabledAt }
      mergeQueueEntry { state position enqueuedAt headCommit { oid } }
      timelineItems(last: 1, itemTypes: [REMOVED_FROM_MERGE_QUEUE_EVENT]) {
        nodes { ... on RemovedFromMergeQueueEvent { reason createdAt } }
      }
    }
  }
}
"""

class QueueEntryState(Enum):
    QUEUED = "QUEUED"
    AWAITING_CHECKS = "AWAITING_CHECKS"
    MERGEABLE = "MERGEABLE"
    UNMERGEABLE = "UNMERGEABLE"
    LOCKED = "LOCKED"
    UNKNOWN = "UNKNOWN"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: object) -> QueueEntryState | None:
        if value is None:
            return None
        raw = str(value).upper()
        if not raw:
            return None
        for member in cls:
            if member.value == raw:
                return member
        return cls.UNKNOWN

@dataclass
class QueueState:
    state: PRState
    base_ref: str
    auto_merge: bool
    entry_state: QueueEntryState | None
    position: int | None
    queue_sha: str | None
    removal_detail: str | None
    removed_at: datetime | None
    # When this entry joined the queue: older merge-group runs belong to an
    # earlier attempt and must not eject it again (#2481).
    enqueued_at: datetime | None = None

    @property
    def removal_reason(self) -> str | None:
        return self.removal_detail

@dataclass(frozen=True)
class QueueRemoval:
    detail: str | None
    removed_at: datetime | None

# pyrighter: edge
def _removal(pr: PullWire) -> QueueRemoval:
    nodes = (pr.get("timelineItems") or {}).get("nodes") or []
    node = nodes[-1] if nodes and isinstance(nodes[-1], dict) else {}
    stamp = node.get("createdAt")
    when = datetime.fromisoformat(stamp.replace("Z", "+00:00")) if isinstance(stamp, str) else None
    reason = node.get("reason")
    if reason is not None and not isinstance(reason, str):
        raise ValueError("invalid queue removal reason")
    return QueueRemoval((reason.strip() or None) if reason is not None else None, when)

def parse_queue_state(data: GraphqlReplyWire | None) -> QueueState | None:
    if not isinstance(data, dict) or data.get("errors"):
        return None
    pr = parse_queue_pull(parse_graphql_repository(data).get("pullRequest"))
    if pr is None:
        return None
    entry = pr.get("mergeQueueEntry") or {}
    try:
        removal = _removal(pr)
        reason, removed_at = removal.detail, removal.removed_at
        if removed_at is not None and removed_at.utcoffset() is None:
            return None
    except (ValueError, TypeError, AttributeError):
        return None
    return QueueState(
        state=PRState.from_wire(pr.get("state") or ""),
        base_ref=str(pr.get("baseRefName") or ""),
        auto_merge=bool(pr.get("autoMergeRequest")),
        entry_state=QueueEntryState.from_wire(entry.get("state")) if entry else None,
        position=entry.get("position") if entry else None,
        queue_sha=(entry.get("headCommit") or {}).get("oid") if entry else None,
        removal_detail=reason,
        removed_at=removed_at,
        enqueued_at=_stamp(entry.get("enqueuedAt")) if entry else None,
    )

def _stamp(value: str | None) -> datetime | None:
    if not isinstance(value, str):
        return None
    try:
        return datetime.fromisoformat(value.replace("Z", "+00:00"))
    except ValueError:
        return None

def parse_queue_pull(pr: PullWire | None) -> PullWire | None:
    """`pr` when it carries every queue field, else None: a partial GraphQL
    reply must not read as "not in the queue"."""
    state = pr.get("state") if isinstance(pr, dict) else None
    if (
        not isinstance(pr, dict)
        or not isinstance(state, str)
        or state not in {"OPEN", "CLOSED", "MERGED"}
    ):
        return None
    base = pr.get("baseRefName")
    if not isinstance(base, str) or not base:
        return None
    if "autoMergeRequest" not in pr or "mergeQueueEntry" not in pr:
        return None
    auto = pr.get("autoMergeRequest")
    if auto is not None and (
        not isinstance(auto, dict) or not isinstance(auto.get("enabledAt"), str)
    ):
        return None
    timeline = pr.get("timelineItems")
    if not isinstance(timeline, dict) or not isinstance(timeline.get("nodes"), list):
        return None
    nodes = timeline.get("nodes")
    if nodes and (
        not isinstance(nodes[-1], dict)
        or "reason" not in nodes[-1]
        or not isinstance(nodes[-1].get("createdAt"), str)
    ):
        return None
    entry = pr.get("mergeQueueEntry")
    if entry is None:
        return pr
    if (
        not isinstance(entry, dict)
        or not isinstance(entry.get("state"), str)
        or isinstance(entry.get("position"), bool)
        or not isinstance(entry.get("position"), int)
        or "headCommit" not in entry
    ):
        return None
    head = entry.get("headCommit")
    if head is not None and not (isinstance(head, dict) and isinstance(head.get("oid"), str)):
        return None
    return pr

def fetch_queue_state(repo: str, pr: int) -> QueueState | None:
    owner, _, name = repo.partition("/")
    data = _w().gh_json(
        "api",
        "graphql",
        "-f",
        f"query={MERGE_QUEUE_QUERY}",
        "-F",
        f"owner={owner}",
        "-F",
        f"name={name}",
        "-F",
        f"number={pr}",
    )
    return parse_queue_state(data)

class MergeGroupRunJobs(NamedTuple):
    run: WorkflowRunWire
    jobs: list[CheckItemWire]

class FailedMergeGroupJob(NamedTuple):
    run: WorkflowRunWire
    job: CheckItemWire

@dataclass(frozen=True)
class QueuePosition:
    position: int | None
    entry_state: QueueEntryState

@dataclass(frozen=True)
class RemovalCandidate:
    removed_at: datetime
    detail: str

class QueueExit(NamedTuple):
    code: int
    detail: str

def failed_merge_group_job(
    jobs_by_run: Sequence[MergeGroupRunJobs],
    required: set[str] | None,
) -> FailedMergeGroupJob | None:
    """The first required failed job on the queue's commit, with its run."""
    for run, jobs in jobs_by_run:
        for job in jobs:
            conclusion = _w()._lower(job.get("conclusion"))
            name = str(job.get("name") or "")
            if conclusion not in MERGE_GROUP_FAILURES or (required and name not in required):
                continue
            return FailedMergeGroupJob(run, job)
    return None

def merge_group_failure(
    jobs_by_run: Sequence[MergeGroupRunJobs], required: set[str] | None
) -> str | None:
    """The first required failed job on the queue's commit, as `workflow / job`."""
    found = failed_merge_group_job(jobs_by_run, required)
    if found is None:
        return None
    run, job = found
    conclusion = _w()._lower(job.get("conclusion"))
    name = str(job.get("name") or "")
    return f"{run.get('name') or 'workflow'} / {name}: {conclusion} {job.get('html_url') or ''}".rstrip()

def merge_group_cause(repo: str, run: WorkflowRunWire, job: CheckItemWire) -> str:
    """The ejecting job's first error line, so no follow-up log read is needed."""
    first_err, _label, unavailable = _w().classify_failure_explained(
        repo,
        _id_text(run.get("id")),
        _id_text(job.get("id")),
    )
    if first_err:
        return f"\n  first error: {first_err}"
    return f"\n  log unavailable: {unavailable}" if unavailable else ""

def _id_text(value: JsonScalar) -> str | None:
    return str(value) if value not in (None, "") else None

# pyrighter: edge
def fetch_merge_group_jobs(
    repo: str,
    sha: str,
    since: datetime | None = None,
) -> list[MergeGroupRunJobs]:
    data = _w().gh_json(
        "api", f"repos/{repo}/actions/runs?head_sha={sha}&event=merge_group&per_page=100"
    )
    runs = data.get("workflow_runs") if isinstance(data, dict) else None
    result: list[MergeGroupRunJobs] = []
    for run in current_attempt_runs(runs if isinstance(runs, list) else [], since):
        jobs = _w().gh_json("api", f"repos/{repo}/actions/runs/{run.get('id')}/jobs?per_page=100")
        listed = jobs.get("jobs") if isinstance(jobs, dict) else None
        result.append(MergeGroupRunJobs(run, listed if isinstance(listed, list) else []))
    return result

# pyrighter: edge
def current_attempt_runs(
    runs: list[WorkflowRunWire], since: datetime | None
) -> list[WorkflowRunWire]:
    """Runs from this queue attempt; one created before `since` is stale (#2481)."""
    kept = []
    for run in runs:
        if not isinstance(run, dict):
            continue
        created = _stamp(run.get("created_at"))
        if since is not None and created is not None and created < since:
            continue
        kept.append(run)
    return kept

@dataclass
class MergeFollow:
    """What the follower has seen so far, carried from poll to poll."""

    started: datetime
    enqueued: bool = False
    polls: int = 0
    required: set[str] | None = None
    required_read: bool = False
    api_failures: int = 0
    # A run of transient read failures: when it began and how many so far.
    outage_started: float | None = None
    outage_polls: int = 0
    last_queue: QueuePosition | None = None
    unmergeable_polls: int = 0
    removal_candidate: RemovalCandidate | None = None
    enqueues: int = 0
    refused: str | None = None

def _queue_verdict(q: QueueState, seen: MergeFollow) -> QueueExit | None:
    """Exit for a PR state that settles the wait without reading any run."""
    if q.state is PRState.MERGED:
        return QueueExit(EXIT_GREEN, "merged")
    if q.state is PRState.CLOSED:
        return QueueExit(EXIT_PR_CLOSED, "closed")
    removed_now = q.removed_at is not None and q.removed_at >= seen.started
    if (
        q.entry_state is None
        and (seen.enqueued or removed_now)
        and (_w().EXPLICIT_MERGE_WAIT or not q.auto_merge)
    ):
        reason = (q.removal_reason or "").strip()
        if removed_now and q.removed_at is not None and reason and parse_queue_drop_reason(reason) is not QueueDropReason.MERGED:
            candidate = RemovalCandidate(q.removed_at, reason)
            if seen.removal_candidate == candidate:
                return QueueExit(EXIT_EJECTED, f"removed from the merge queue: {reason}")
            seen.removal_candidate = candidate
        else:
            seen.removal_candidate = None
        # A missing entry or a "merged" removal is not an authoritative PR state.
        return None
    seen.removal_candidate = None
    if (
        not _w().EXPLICIT_MERGE_WAIT
        and q.entry_state is None
        and not q.auto_merge
        and not seen.enqueued
        and seen.polls >= ENQUEUE_GRACE_POLLS
    ):
        return QueueExit(
            EXIT_NOT_ENQUEUED, "open, not in the merge queue and not set to auto-merge"
        )
    return None

def _merge_group_verdict(repo: str, q: QueueState, seen: MergeFollow) -> QueueExit | None:
    if not q.queue_sha:
        return None
    if not seen.required_read:
        seen.required = _w().fetch_required_check_names(repo, q.base_ref) if q.base_ref else None
        seen.required_read = True
    jobs = _w().fetch_merge_group_jobs(repo, q.queue_sha, q.enqueued_at)
    failed = merge_group_failure(jobs, seen.required)
    found = failed_merge_group_job(jobs, seen.required)
    if not failed or found is None:
        return None
    cause = merge_group_cause(repo, found.run, found.job)
    return QueueExit(EXIT_EJECTED, f"required merge-group check failed: {failed}{cause}")

READY_QUERY = """
query($owner: String!, $name: String!, $number: Int!) {
  repository(owner: $owner, name: $name) {
    pullRequest(number: $number) {
      id state isDraft mergeable mergeStateStatus headRefOid baseRefName
      mergeQueueEntry { position state }
      commits(last: 1) { nodes { commit { oid statusCheckRollup { contexts(first: 100) {
        pageInfo { hasNextPage }
        nodes {
          ... on CheckRun { name status conclusion isRequired(pullRequestNumber: $number) }
          ... on StatusContext { context state isRequired(pullRequestNumber: $number) }
        }
      } } } } }
    }
  }
}
"""

ENQUEUE_MUTATION = """
mutation($id: ID!, $sha: GitObjectID!) {
  enqueuePullRequest(input: {pullRequestId: $id, expectedHeadOid: $sha}) {
    mergeQueueEntry { position state }
  }
}
"""

_GREEN_CONCLUSIONS = {"SUCCESS", "NEUTRAL", "SKIPPED"}

@dataclass
class Readiness:
    ready: bool
    detail: str
    code: str = ""
    pr_id: str = ""
    head_sha: str = ""
    queued_position: int | None = None
    base_ref: str = ""

    @property
    def reason(self) -> str:
        return self.detail

_PENDING_STATUS_STATES = {"PENDING", "EXPECTED"}

@dataclass(frozen=True)
class ReadinessProblem:
    code: str
    detail: str

class RequiredCheckState(Enum):
    GREEN = "green"
    PENDING = "pending"
    FAILING = "failing"

def parse_required_status(node: RollupNodeWire) -> RequiredCheckState:
    """A `StatusContext`, by its state."""
    state = node.get("state")
    if state == "SUCCESS":
        return RequiredCheckState.GREEN
    if state in _PENDING_STATUS_STATES:
        return RequiredCheckState.PENDING
    return RequiredCheckState.FAILING

def parse_required_check_run(node: RollupNodeWire) -> RequiredCheckState:
    """A `CheckRun`, by its status and then its conclusion."""
    if node.get("status") != "COMPLETED":
        return RequiredCheckState.PENDING
    if node.get("conclusion") in _GREEN_CONCLUSIONS:
        return RequiredCheckState.GREEN
    return RequiredCheckState.FAILING

def _status_problem(node: RollupNodeWire) -> ReadinessProblem | None:
    required = parse_required_status(node)
    if required is RequiredCheckState.GREEN:
        return None
    code = "check-pending" if required is RequiredCheckState.PENDING else "check-failing"
    return ReadinessProblem(
        code, f"required status {node.get('context')} is {node.get('state')}"
    )

# pyrighter: edge
def _required_check_problem(contexts: RollupConnectionWire) -> ReadinessProblem | None:
    """(NOT-READY code, detail) for the first unready required check, else None."""
    if (contexts.get("pageInfo") or {}).get("hasNextPage"):
        return ReadinessProblem(
            "checks-unreadable", "check list truncated; required checks not all readable"
        )
    for node in contexts.get("nodes") or []:
        if not isinstance(node, dict) or not node.get("isRequired"):
            continue
        if node.get("context") is not None:
            problem = _status_problem(node)
            if problem:
                return problem
            continue
        required = parse_required_check_run(node)
        if required is RequiredCheckState.PENDING:
            return ReadinessProblem(
                "check-pending",
                f"required check {node.get('name')} is pending ({node.get('status')})",
            )
        if required is RequiredCheckState.FAILING:
            return ReadinessProblem(
                "check-failing",
                f"required check {node.get('name')} is {node.get('conclusion')}",
            )
    return None

_STATE_CODES = {
    "BLOCKED": "blocked",
    "DIRTY": "dirty",
    "BEHIND": "behind",
    "UNSTABLE": "unstable",
    "UNKNOWN": "state-unknown",
    "HAS_HOOKS": "has-hooks",
}

def parse_last_commit(pr: PullWire) -> CommitWire | None:
    """The PR's last commit; empty when its node is malformed, None without nodes."""
    commits = pr.get("commits")
    nodes = commits.get("nodes") if isinstance(commits, dict) else None
    if not isinstance(nodes, list) or not nodes:
        return None
    last = nodes[-1]
    commit = last.get("commit") if isinstance(last, dict) else None
    return commit if isinstance(commit, dict) else {}

def parse_rollup_contexts(commit: CommitWire) -> RollupConnectionWire:
    """The commit's check contexts; empty when it has no rollup."""
    rollup = commit.get("statusCheckRollup")
    contexts = rollup.get("contexts") if isinstance(rollup, dict) else None
    return contexts if isinstance(contexts, dict) else {}

def judge_readiness(data: GraphqlReplyWire | None) -> Readiness:
    """Whether a PR may be enqueued now, from one READY_QUERY response."""
    pr = parse_graphql_repository(data).get("pullRequest")
    commit = parse_last_commit(pr) if isinstance(pr, dict) else None
    if not isinstance(pr, dict) or commit is None:
        return Readiness(False, "PR state unreadable")
    entry = pr.get("mergeQueueEntry")
    if isinstance(entry, dict):
        pos = entry.get("position")
        return Readiness(False, "already queued", "queued", queued_position=pos if isinstance(pos, int) else None)
    head = pr.get("headRefOid")
    gate = _pr_gate_problem(pr)
    if gate:
        return Readiness(False, gate.detail, gate.code, head_sha=str(head or ""))
    if not head or commit.get("oid") != head:
        return Readiness(False, "head commit checks unreadable", "checks-unreadable")
    problem = _required_check_problem(parse_rollup_contexts(commit))
    if problem:
        return Readiness(False, problem.detail, problem.code, head_sha=str(head))
    return Readiness(
        True,
        "ready",
        "ready",
        pr_id=str(pr.get("id") or ""),
        head_sha=str(head),
        base_ref=str(pr.get("baseRefName") or ""),
    )

def _pr_gate_problem(pr: PullWire) -> ReadinessProblem | None:
    """(code, detail) when the PR's own state forbids landing it."""
    if PRState.from_wire(pr.get("state")) is not PRState.OPEN:
        return ReadinessProblem("not-open", f"PR is {pr.get('state')}")
    if pr.get("isDraft"):
        return ReadinessProblem("draft", "draft")
    if parse_mergeability(pr.get("mergeable")) is Mergeability.CONFLICTING:
        return ReadinessProblem("conflict", "merge conflict with the base (mergeable=CONFLICTING)")
    status = pr.get("mergeStateStatus")
    if MergeState.from_wire(status) is not MergeState.CLEAN:
        return ReadinessProblem(
            _STATE_CODES.get(str(status), "not-clean"), f"mergeStateStatus={status}"
        )
    return None

def fetch_readiness(repo: str, pr: int) -> Readiness:
    owner, _, name = repo.partition("/")
    data = _w().gh_json(
        "api",
        "graphql",
        "-f",
        f"query={READY_QUERY}",
        "-F",
        f"owner={owner}",
        "-F",
        f"name={name}",
        "-F",
        f"number={pr}",
    )
    return judge_readiness(data)

# pyrighter: edge
def enqueue_pr(pr_id: str, head_sha: str) -> int | None:
    """Submit to the merge queue (no jump), pinned to the judged head; the position."""
    data = _w().gh_json(
        "api",
        "graphql",
        "-f",
        f"query={ENQUEUE_MUTATION}",
        "-F",
        f"id={pr_id}",
        "-F",
        f"sha={head_sha}",
    )
    reply = data.get("data") if isinstance(data, dict) else None
    payload = reply.get("enqueuePullRequest") if isinstance(reply, dict) else None
    entry = payload.get("mergeQueueEntry") if isinstance(payload, dict) else None
    return entry.get("position") if isinstance(entry, dict) else None

def maybe_enqueue(repo: str, pr: int, seen: MergeFollow) -> bool:
    """Enqueue a ready, unqueued PR at most MAX_ENQUEUES times; True when submitted."""
    if seen.enqueues >= _w().MAX_ENQUEUES:
        if parse_enqueue_refusal(seen.refused) is not EnqueueRefusal.CAP:
            print(f"ENQUEUE-CAP  #{pr} dropped {seen.enqueues} times; not re-enqueueing")
            seen.refused = "cap"
        return False
    ready = fetch_readiness(repo, pr)
    if not ready.ready:
        if ready.queued_position is None and ready.reason != seen.refused:
            print(f"NOT-READY {ready.code}  #{pr} not enqueued: {ready.reason}")
            seen.refused = ready.reason
        return False
    position = enqueue_pr(ready.pr_id, ready.head_sha)
    if position is None:
        print(f"ENQUEUE-FAILED  #{pr} enqueuePullRequest returned no entry")
        return False
    seen.enqueues += 1
    seen.refused = None
    again = " (re-enqueue after drop)" if seen.enqueues > 1 else ""
    print(f"ENQUEUED-BY-WATCH  #{pr} position={position} head={ready.head_sha[:12]}{again}")
    return True

def is_timeout_drop(reason: FreeText | None) -> bool:
    """A queue removal caused by merge-group checks timing out, not by the PR."""
    text = (reason or "").casefold().replace("_", " ")
    return bool(_TIMEOUT_DROP_RE.search(text))

def _drop_allows_requeue(pr: int, q: QueueState, seen: MergeFollow) -> bool:
    """After our own entry vanished: re-enqueue only a checks_timed_out drop."""
    if seen.enqueues == 0:
        return True
    if q.removed_at is None or q.removed_at < seen.started:
        return False  # entry gone with no removal reason yet: wait for the event
    reason = q.removal_reason or ""
    if parse_queue_drop_reason(reason) is QueueDropReason.MERGED:
        return False
    if is_timeout_drop(reason):
        if seen.refused != f"drop:{q.removed_at}":
            print(
                f"DROPPED-TIMEOUT  #{pr} merge-group checks timed out ({reason}); "
                "not a PR failure, re-enqueueing"
            )
            seen.refused = f"drop:{q.removed_at}"
        return True
    if seen.refused != f"drop:{q.removed_at}":
        print(
            f"DROPPED  #{pr} removed from the merge queue: {reason or 'no reason'}; "
            "a real failure, not re-enqueueing"
        )
        seen.refused = f"drop:{q.removed_at}"
    return False

def _enqueue_step(repo: str, pr: int, q: QueueState, seen: MergeFollow) -> bool:
    """With --enqueue-when-ready / --land-when-ready, act on an open, unqueued PR."""
    if not (
        (_w().ENQUEUE_WHEN_READY or _w().LAND_WHEN_READY)
        and q.state is PRState.OPEN
        and q.entry_state is None
    ):
        return False
    if _w().LAND_WHEN_READY:
        strategy = cached_strategy(repo, q.base_ref)
        if strategy is None:
            if parse_enqueue_refusal(seen.refused) is not EnqueueRefusal.RULESETS_UNREADABLE:
                print(
                    f"NOT-READY rulesets-unreadable  #{pr} merge policy unknown; "
                    "refusing to merge directly (could bypass a queue)"
                )
                seen.refused = "rulesets-unreadable"
            return False
        if strategy.kind is StrategyKind.DIRECT:
            return maybe_merge_direct(repo, pr, seen)
    if not _drop_allows_requeue(pr, q, seen):
        return False
    if not _w().maybe_enqueue(repo, pr, seen):
        return False
    seen.enqueued = True
    seen.removal_candidate = None
    return True

@dataclass(frozen=True)
class StrategyKey:
    repo: str
    base: str

@dataclass(frozen=True)
class MergeMethodChoice:
    method: str | None
    detail: str

class FollowBudget(NamedTuple):
    interval: int
    deadline: float

class HeadBranchDecision(NamedTuple):
    decision: str
    detail: str

MERGE_QUEUE_PROBE = """
query($owner: String!, $name: String!, $branch: String!) {
  repository(owner: $owner, name: $name) { mergeQueue(branch: $branch) { id } }
}
"""

class StrategyKind(Enum):
    QUEUE = "queue"
    DIRECT = "direct"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

@dataclass
class Strategy:
    kind: StrategyKind
    evidence: str
    repo_info: RepoWire

# pyrighter: edge
def _ruleset_targets(ruleset: RulesetWire, base: str, default_branch: str) -> bool:
    if (
        parse_ruleset_target(ruleset.get("target", "branch")) is not RulesetTarget.BRANCH
        or parse_ruleset_enforcement(ruleset.get("enforcement")) is not RulesetEnforcement.ACTIVE
    ):
        return False
    ref = ((ruleset.get("conditions") or {}).get("ref_name")) or {}
    names = {base, f"refs/heads/{base}"}

    def hit(patterns: list[str] | None) -> bool:
        for pat in patterns if isinstance(patterns, list) else []:
            pat = str(pat)
            if pat == "~ALL" or (pat == "~DEFAULT_BRANCH" and base == default_branch):
                return True
            if any(fnmatch.fnmatchcase(n, pat) for n in names):
                return True
        return False

    if not ref:
        return True  # no ref condition: applies to every branch
    return hit(ref.get("include")) and not hit(ref.get("exclude"))

# pyrighter: edge
def _queue_rulesets(repo: str, base: str, default_branch: str) -> list[str] | None:
    """`id:name` of every active ruleset with a merge_queue rule on `base`; None if unreadable."""
    listed = _w().gh_json("api", f"repos/{repo}/rulesets?includes_parents=true&per_page=100")
    if not isinstance(listed, list):
        return None
    hits = []
    for item in listed:
        if not isinstance(item, dict) or item.get("id") is None:
            return None
        full: RulesetWire | None = _w().gh_json("api", f"repos/{repo}/rulesets/{item['id']}")
        rules = full.get("rules") if isinstance(full, dict) else None
        if not isinstance(full, dict) or not isinstance(rules, list):
            return None
        if not _ruleset_targets(full, base, default_branch):
            continue
        if any(isinstance(r, dict) and parse_ruleset_rule_type(r.get("type")) is RulesetRuleType.MERGE_QUEUE for r in rules):
            hits.append(f"{full.get('id')}:{full.get('name') or '?'}")
    return hits

# pyrighter: edge
def _queue_probe(repo: str, base: str) -> bool | None:
    """GitHub's own answer to "does `base` have a merge queue"; None if unreadable."""
    owner, _, name = repo.partition("/")
    data: GraphqlReplyWire | None = _w().gh_json(
        "api",
        "graphql",
        "-f",
        f"query={MERGE_QUEUE_PROBE}",
        "-F",
        f"owner={owner}",
        "-F",
        f"name={name}",
        "-F",
        f"branch={base}",
    )
    return parse_graphql_repository(data).get("mergeQueue") is not None

# pyrighter: edge
def detect_strategy(repo: str, base: str) -> Strategy | None:
    """Queue vs direct from the base branch's rulesets, cross-checked; None = refuse."""
    info: RepoWire | None = _w().gh_json("api", f"repos/{repo}")
    if not isinstance(info, dict) or not base:
        return None
    hits = _queue_rulesets(repo, base, str(info.get("default_branch") or ""))
    probe = _queue_probe(repo, base)
    if hits is None or probe is None:
        return None
    if hits:
        return Strategy(StrategyKind.QUEUE, f"merge_queue rule in ruleset {', '.join(hits)}", info)
    if probe:
        # A queue the rulesets do not explain (classic protection): still a queue.
        return Strategy(StrategyKind.QUEUE, f"mergeQueue({base}) exists outside rulesets", info)
    return Strategy(
        StrategyKind.DIRECT,
        f"no active ruleset on {base} has a merge_queue rule; mergeQueue({base}) is null",
        info,
    )

def cached_strategy(repo: str, base: str) -> Strategy | None:
    key = StrategyKey(repo, base)
    if key not in _w()._STRATEGY_CACHE:
        strategy = detect_strategy(repo, base)
        if strategy is not None:
            print(f"STRATEGY {strategy.kind.to_wire()}  {repo}@{base}: {strategy.evidence}")
            _w()._STRATEGY_CACHE[key] = strategy
        return strategy
    return _w()._STRATEGY_CACHE[key]

_METHOD_FLAGS = {
    "squash": "allow_squash_merge",
    "merge": "allow_merge_commit",
    "rebase": "allow_rebase_merge",
}

# pyrighter: edge
def _history_uses_merge_commits(repo: str, base: str) -> bool:
    commits = _w().gh_json("api", f"repos/{repo}/commits?sha={base}&per_page=20")
    return isinstance(commits, list) and any(
        isinstance(c, dict) and len(c.get("parents") or []) > 1 for c in commits
    )

def choose_merge_method(
    repo: str,
    base: str,
    info: RepoWire,
    explicit: str | None,
) -> MergeMethodChoice:
    """Chosen merge method and explanation; method None means refuse."""
    allowed = [m for m, flag in _METHOD_FLAGS.items() if info.get(flag)]
    if explicit:
        if explicit in allowed:
            return MergeMethodChoice(explicit, f"--merge-method {explicit}")
        return MergeMethodChoice(
            None,
            f"--merge-method {explicit} not allowed by {repo} (allows {allowed or 'none'})",
        )
    if not allowed:
        return MergeMethodChoice(None, f"{repo} allows no merge method")
    if MergeMethodKind.SQUASH in parse_merge_methods(allowed):
        return MergeMethodChoice("squash", "squash allowed (preferred)")
    if len(allowed) == 1:
        return MergeMethodChoice(allowed[0], f"only {allowed[0]} allowed")
    merge = _history_uses_merge_commits(repo, base)
    return MergeMethodChoice(
        "merge" if merge else "rebase",
        f"history convention of {base}: {'merge commits' if merge else 'linear'}",
    )

# pyrighter: edge
def merge_pr_direct(repo: str, pr: int, head_sha: str, method: str) -> str | None:
    """REST merge pinned to `head_sha` (GitHub rejects a moved head); the merge sha."""
    data = _w().gh_json(
        "api",
        "--method",
        "PUT",
        f"repos/{repo}/pulls/{pr}/merge",
        "-f",
        f"sha={head_sha}",
        "-f",
        f"merge_method={method}",
    )
    if isinstance(data, dict) and data.get("merged") and isinstance(data.get("sha"), str):
        return data["sha"]
    return None

def _refuse(pr: int, seen: MergeFollow, code: str, detail: str) -> bool:
    if seen.refused != code + detail:
        print(f"NOT-READY {code}  #{pr} not merged: {detail}")
        seen.refused = code + detail
    return False

def maybe_merge_direct(repo: str, pr: int, seen: MergeFollow) -> bool:
    """Merge a ready PR on a repo with no queue; re-validate once on a rejection."""
    ready = fetch_readiness(repo, pr)
    if not ready.ready:
        return _refuse(pr, seen, ready.code, ready.reason)
    strategy = _w()._STRATEGY_CACHE.get(StrategyKey(repo, ready.base_ref)) if ready.base_ref else None
    info: RepoWire | None = (
        strategy.repo_info if strategy else _w().gh_json("api", f"repos/{repo}")
    )
    chosen = choose_merge_method(
        repo, ready.base_ref, info if isinstance(info, dict) else {}, _w().MERGE_METHOD
    )
    method, why = chosen.method, chosen.detail
    if method is None:
        return _refuse(pr, seen, "method-not-allowed", why)
    sha = merge_pr_direct(repo, pr, ready.head_sha, method)
    if sha is None:
        return _merge_rejected(repo, pr, seen, ready.head_sha)
    seen.refused = None
    print(f"MERGED-BY-WATCH  #{pr} method={method} ({why}) head={ready.head_sha[:12]}")
    print(f"MERGE-COMMIT  #{pr} sha={sha} mergedAt={_w().fetch_merged_at(repo, pr) or 'unknown'}")
    seen.enqueued = True
    return True

def _merge_rejected(repo: str, pr: int, seen: MergeFollow, validated: str) -> bool:
    """One re-validation after GitHub refused the merge; report, never retry blindly."""
    again = fetch_readiness(repo, pr)
    if again.head_sha and again.head_sha != validated:
        return _refuse(
            pr,
            seen,
            "head-moved",
            f"head moved {validated[:12]} -> {(again.head_sha or '?')[:12]} "
            "between validation and merge",
        )
    if not again.ready:
        return _refuse(pr, seen, again.code, f"merge rejected; re-validated: {again.reason}")
    return _refuse(
        pr,
        seen,
        "merge-rejected",
        f"GitHub refused the merge ({_w().LAST_GH_ERROR.strip()[:200] or 'no detail'}) "
        "though the PR re-validated ready; not retrying",
    )

# pyrighter: edge
def fetch_merged_at(repo: str, pr: int) -> str | None:
    data = _w().gh_json("pr", "view", str(pr), "--repo", repo, "--json", "mergedAt")
    return data.get("mergedAt") if isinstance(data, dict) else None

_UNTIL_MERGED_LABELS = {
    EXIT_GREEN: "MERGED",
    EXIT_PR_CLOSED: "PR-STATE CLOSED",
    EXIT_EJECTED: "EJECTED",
    EXIT_NOT_ENQUEUED: "NOT-ENQUEUED",
    EXIT_UNMERGEABLE: "UNMERGEABLE",
}

# The 2026-12-31 outage failed every read for over ten minutes, so the watch
# must outlast that; a poll count cannot say how long GitHub has been away.
TRANSIENT_OUTAGE_LIMIT_SEC = 1800.0

TRANSIENT_BACKOFF_BASE_SEC = 5.0

TRANSIENT_BACKOFF_MAX_SEC = 120.0

class ReadFailure(Enum):
    TRANSIENT = "transient"
    PERMANENT = "permanent"
    UNKNOWN = "unknown"

_TRANSIENT_ERROR = re.compile(
    r"timed out after|timeout|timed out|error connecting to|dial tcp|no such host"
    r"|could not resolve host|connection (?:reset|refused|closed)|network is unreachable"
    r"|no route to host|unexpected eof|broken pipe|rate limit|abuse detection"
    r"|http 5\d\d|http 429"
    # ghd's own refusals: it asks the caller to wait, GitHub may be fine.
    r"|^ghd: .*(?:retry (?:later|the read)|fenced)",
    re.I | re.M,
)

_PERMANENT_ERROR = re.compile(
    r"bad credentials|gh auth login|could not resolve to an? |not accessible by"
    r"|required scopes|http 40[134]",
    re.I,
)

def classify_read_failure(error: str) -> ReadFailure:
    """Whether a failed gh read can heal by waiting. Transient is judged
    first: GitHub sends its rate limits as HTTP 403."""
    if _TRANSIENT_ERROR.search(error):
        return ReadFailure.TRANSIENT
    if _PERMANENT_ERROR.search(error):
        return ReadFailure.PERMANENT
    return ReadFailure.UNKNOWN

def _last_line(error: str) -> str:
    """The end of gh's error; a timeout message starts with the whole query."""
    return error.strip().rpartition("\n")[2][-200:]

def _transient_delay(error: str, polls: int) -> float:
    if _w().is_secondary_rate_limit(error):
        return _w().rate_limit_delay(error, polls)
    return min(TRANSIENT_BACKOFF_BASE_SEC * 2 ** min(polls - 1, 10), TRANSIENT_BACKOFF_MAX_SEC)

def _note_outage(error: str, seen: MergeFollow, started: float, log: WatchLog | None) -> None:
    """Count one transient failure; exits once the outage has lasted too long."""
    if seen.outage_started is None:
        seen.outage_started = started
    seen.outage_polls += 1
    outage = time.monotonic() - seen.outage_started
    if outage >= TRANSIENT_OUTAGE_LIMIT_SEC:
        _w()._exit_unreachable(f"merge queue state unreadable for {outage:.0f}s", log)
    print(
        f"NOTE  merge queue state unreadable for {outage:.0f}s "
        f"({_last_line(error)}); retrying",
        file=sys.stderr,
        flush=True,
    )
    if log:
        log.emit(
            "api_degraded",
            source="merge_queue",
            reason="fetch_failed",
            detail=error[-200:],
            consecutive=seen.outage_polls,
        )

def _read_queue(repo: str, pr: int, seen: MergeFollow, log: WatchLog | None) -> QueueState | None:
    """One queue read; None on an unreadable poll. Exits at once on a permanent
    error, and on any other once it has lasted too long."""
    started = time.monotonic()
    # Judge this read by its own error, never by an older call's.
    _w().LAST_GH_ERROR = ""
    q = _w().fetch_queue_state(repo, pr)
    if q is None:
        seen.unmergeable_polls = 0
        seen.removal_candidate = None
        error = _w().LAST_GH_ERROR
        failure = classify_read_failure(error)
        if failure is ReadFailure.TRANSIENT:
            _note_outage(error, seen, started, log)
            return None
        seen.outage_started, seen.outage_polls = None, 0
        seen.api_failures += 1
        if (
            failure is ReadFailure.PERMANENT
            or seen.api_failures >= _w().MAX_CONSECUTIVE_API_FAILURES
        ):
            _w()._exit_unreachable("merge queue state unreadable", log)
        return None
    seen.api_failures = 0
    seen.outage_started, seen.outage_polls = None, 0
    seen.polls += 1
    return q

def _poll_queue(repo: str, pr: int, seen: MergeFollow, log: WatchLog | None) -> QueueExit | None:
    q = _read_queue(repo, pr, seen, log)
    if q is None or _enqueue_step(repo, pr, q, seen):
        return None
    verdict = _queue_verdict(q, seen)
    if verdict is None and (_w().EXPLICIT_MERGE_WAIT or _w().ENQUEUE_WHEN_READY or _w().LAND_WHEN_READY):
        seen.unmergeable_polls = (
            seen.unmergeable_polls + 1 if q.entry_state is QueueEntryState.UNMERGEABLE else 0
        )
        if seen.unmergeable_polls >= 2:
            return QueueExit(
                EXIT_UNMERGEABLE,
                "queue entry remained UNMERGEABLE (conflict against the "
                "merge-group result); not re-enqueued",
            )
    if not _w().EXPLICIT_MERGE_WAIT:
        verdict = verdict or _merge_group_verdict(repo, q, seen)
    if verdict is None and q.entry_state is not None:
        current = QueuePosition(q.position, q.entry_state)
        if not seen.enqueued or (_w().EXPLICIT_MERGE_WAIT and current != seen.last_queue):
            print(f"ENQUEUED  #{pr} position={q.position} state={q.entry_state.to_wire()}")
        seen.last_queue = current
        seen.enqueued = True
    elif q.entry_state is None:
        seen.last_queue = None
    if log:
        log.emit(
            "queue",
            state=q.state.to_wire(),
            entry=q.entry_state.to_wire() if q.entry_state is not None else None,
            position=q.position,
            queue_sha=q.queue_sha,
            auto_merge=q.auto_merge,
        )
    return verdict

def follow_merge(pr: int, repo: str | None, log: WatchLog | None) -> int:
    interval, deadline = _w().FOLLOW
    seen = MergeFollow(started=_w()._utc_now())
    while time.monotonic() < deadline:  # ci-lint: allow GHAPI-001 bounded deadline + terminal stop
        started = time.monotonic()
        verdict = _w()._poll_queue(str(repo), pr, seen, log)
        if verdict is not None:
            code, why = verdict
            print(f"{_UNTIL_MERGED_LABELS[code]}  #{pr} {why}")
            if code == EXIT_GREEN and repo:
                print(f"MERGED-AT  #{pr} {_w().fetch_merged_at(repo, pr) or 'unknown'}")
                after_merge_branch(repo, pr)
            _w()._finish_exit(code, why.split(":")[0], log)
        if seen.outage_polls:
            # From now, not from the poll's start: a 30 s timeout has already
            # used up the interval, and retrying at once is no backoff.
            delay = _transient_delay(_w().LAST_GH_ERROR, seen.outage_polls)
            time.sleep(min(delay, max(0.0, deadline - time.monotonic())))
            continue
        wait_interval = min(interval, max(0.0, deadline - started))
        _w()._sleep_remaining_interval(started, wait_interval)
    if seen.outage_polls:
        print(
            f"TIMEOUT  #{pr} merge state unknown; GitHub unreadable for the last "
            f"{seen.outage_polls} polls: {_last_line(_w().LAST_GH_ERROR)}"
        )
    elif seen.enqueued and seen.last_queue is None:
        print(f"TIMEOUT  #{pr} queue state unconfirmed; merge or removal not established")
    else:
        print(f"TIMEOUT  #{pr} not merged yet (queued={seen.enqueued})")
    _w()._finish_exit(EXIT_TIMEOUT, "timeout", log)
    return EXIT_TIMEOUT

# pyrighter: edge
def head_branch_decision(
    view: PullWire, setting: bool | None, ref_sha: str | None, stacked: list[int], keep: bool
) -> HeadBranchDecision:
    """Pure: ("delete" | "keep" | "gone", reason) for a merged PR's head branch.

    Deletes only a same-repo head that still points at the merged head commit,
    with no open PR stacked on it, when GitHub will not delete it itself."""
    branch = view.get("headRefName") or ""
    labels = {(lbl or {}).get("name") for lbl in view.get("labels") or []}
    if keep or _w().KEEP_BRANCH_LABEL in labels:
        return HeadBranchDecision("keep", "kept on request (--keep-branch / keep-branch label)")
    if view.get("isCrossRepository"):
        return HeadBranchDecision("keep", "head is in a fork")
    if ref_sha is None:
        return HeadBranchDecision("gone", "not found (already deleted)")
    if setting is True:
        return HeadBranchDecision("keep", "GitHub deletes it (delete_branch_on_merge on)")
    if ref_sha != view.get("headRefOid"):
        return HeadBranchDecision(
            "keep", f"moved after the merge ({ref_sha[:12]}); holds unmerged work"
        )
    if stacked:
        return HeadBranchDecision("keep", "base of open PR " + ", ".join(f"#{n}" for n in stacked))
    if not branch:
        return HeadBranchDecision("keep", "head branch unknown")
    return HeadBranchDecision("delete", "merged at its exact head")

# pyrighter: edge
def _stacked_pr_numbers(raw: object) -> list[int]:
    if not isinstance(raw, list):
        return []
    return [
        num
        for item in raw
        if isinstance(item, dict) and (num := _w()._as_int(item.get("number"))) is not None
    ]

# pyrighter: edge
def after_merge_branch(repo: str, pr: int) -> None:
    """DD-230: once merged, delete the head branch on GitHub when the repo's
    own `delete_branch_on_merge` is off, and name the local cleanup. Best
    effort: it never changes the watch's exit code."""
    if _w()._env_is_one(EnvKey.CLUD_PR_MERGE_WATCH_NO_BRANCH_CLEANUP):
        return
    try:
        view: PullWire | None = _w().gh_json(
            "pr",
            "view",
            str(pr),
            "--repo",
            repo,
            "--json",
            "headRefName,headRefOid,isCrossRepository,labels",
        )
        if not isinstance(view, dict) or not view.get("headRefName"):
            return
        branch = str(view.get("headRefName"))
        info = _w().gh_json("api", f"repos/{repo}")
        setting = info.get("delete_branch_on_merge") if isinstance(info, dict) else None
        ref = _w().gh_json("api", f"repos/{repo}/git/ref/heads/{branch}")
        ref_sha = ((ref or {}).get("object") or {}).get("sha") if isinstance(ref, dict) else None
        branch_view = HeadBranchView(
            head_ref_name=branch,
            delete_branch_on_merge=setting if isinstance(setting, bool) else None,
            ref_sha=ref_sha if isinstance(ref_sha, str) else None,
        )
        stacked_raw = _w().gh_json(
            "pr",
            "list",
            "--repo",
            repo,
            "--state",
            "open",
            "--base",
            branch_view.head_ref_name,
            "--json",
            "number",
        )  # ci-lint: allow GHAPI-001 once per merge, after the watch ended
        stacked = _stacked_pr_numbers(stacked_raw)
        action, why = head_branch_decision(
            view, branch_view.delete_branch_on_merge, branch_view.ref_sha, stacked, _w().KEEP_BRANCH
        )
        if parse_head_branch_action(action) is HeadBranchAction.DELETE:
            res = _w().gh("api", "-X", "DELETE", f"repos/{repo}/git/refs/heads/{branch}")
            action, why = (
                ("deleted", why)
                if res.ok
                else ("keep", f"delete failed: {res.stderr.strip()[:200]}")
            )
        print(f"HEAD-BRANCH  #{pr} {branch} {action}: {why}")
        if setting is False:
            print(
                f"WARN  {repo} has delete_branch_on_merge off; every merged PR leaves its "
                f"branch. Enable it: {_w().ENABLE_DELETE_ON_MERGE.format(repo=repo)}"
            )
        print(
            f"RETIRE-LOCAL  #{pr} in the checkout holding {branch}, run "
            f"{_w().RETIRE_LOCAL_COMMAND} (switches back to the default branch, deletes it)"
        )
    except Exception as exc:  # best effort: never changes the verdict
        print(f"HEAD-BRANCH  #{pr} not handled: {exc}")
