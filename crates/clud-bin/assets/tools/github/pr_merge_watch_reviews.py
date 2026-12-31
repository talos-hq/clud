#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""CodeRabbit, GraphQL gate snapshot, cancellation, and PR selector helpers for pr_merge_watch.py."""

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
import types
from collections.abc import Sequence
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime
from enum import Enum
from pathlib import Path
from typing import TYPE_CHECKING, Any, NamedTuple, NoReturn, TextIO, Unpack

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
        CheckRunStatus, ClassifierRule, CodeRabbitLogWire, CodeRabbitOutcome, CommitStatusState,
        DEFAULT_CODERABBIT_WAIT_SEC, DEFAULT_NO_CHECKS_GRACE_SEC, DEFAULT_TIMEOUT_SEC,
        EXIT_APPROVAL_REQUIRED, EXIT_CONFLICT, EXIT_EJECTED, EXIT_GITHUB_UNREACHABLE,
        EXIT_GREEN, EXIT_NEVER_REPORTED, EXIT_NOT_ENQUEUED, EXIT_NO_CHECKS, EXIT_PR_CLOSED,
        EXIT_QUEUED, EXIT_REQUIRED_FAIL, EXIT_REVIEW_ACTIVITY, EXIT_STALE, EXIT_TIMEOUT,
        EXIT_UNMERGEABLE, EXIT_USAGE, EnqueueRefusal, EnvKey, ExitFieldsWire, FreeText,
        GENERIC_STEP_EXIT, GHA_ANNOTATION, GH_CALL_TIMEOUT_SEC, GhBackend, GhResult, GhSubcmd,
        GhdOutcome, HeadBranchAction, JudgmentState, LOG_LINE_PREFIX, LegacyCommitStatus,
        MAX_CONSECUTIVE_API_FAILURES, MAX_LOG_LINES, MERGEABLE_UNKNOWN_MAX_POLLS,
        MergeMethodKind, MergeState, NO_CHECKS_SETTLE_SEC, PRState, QUEUED_STATUSES,
        QueueDropReason, RulesetEnforcement, RulesetRuleType, RulesetTarget, RunIdMap,
        RunStatus, SKIP_CI_MARKER, VerdictState, WatchExit, WatchLog, WatchLogEvent,
        WorkflowEvent, _LEGACY_STATUS_WORKFLOW, _TIMEOUT_DROP_RE, _UsageParser, _as_int, _lower,
        _parse_bucket, _parse_iso, _print_triggers, _repo_slug, _resolve_cancel_options,
        _utc_now, _utc_text, _watch_root, check_counts, normalize_log, parse_args,
        parse_broker_outcome, parse_cancel_triggers, parse_check_status, parse_commit_status,
        parse_commit_status_state, parse_conclusion, parse_enqueue_refusal, parse_gh_subcmd,
        parse_ghd_outcome, parse_is_legacy_status_workflow, parse_queue_drop_reason,
        parse_ruleset_enforcement, parse_ruleset_rule_type, parse_ruleset_target,
        parse_watch_log_event, parse_workflow_event,
    )
    from pr_merge_watch_records import (
        CommitStatusWire, ConnectionField, GatePull, GraphqlReplyWire, PRSnapshot, RecentPull,
        ReviewConnectionWire, ReviewNode, ReviewNodeWire, ReviewPage, ReviewVerdict,
        RollupConnectionWire, RollupEntry, RollupNodeWire, RollupPage, _METHOD_FLAGS,
        parse_checks, parse_commit_statuses, parse_file_content, parse_gate_pull,
        parse_graphql_repository, parse_jobs_reply, parse_name_with_owner, parse_pull_numbers,
        parse_review_nodes, parse_review_reply, parse_rollup_reply, parse_thread_nodes,
        parse_workflow_runs,
    )
    from pr_merge_watch_checks import (
        ANSI_ESCAPE, CARGO_TEST_OK, CheckGroupKey, CheckJudgment, CheckRunEntry,
        FIRST_ERROR_CAP_CHARS, FIRST_ERROR_PATTERNS, FailureClassification,
        FailureClassificationExplained, FailureLogResult, FailureReport, HeadChecks,
        LOG_EMPTY_RETRY_DELAY_SEC, LOG_PROBE_TIMEOUT_SEC, MAX_PAGES, PANIC_THREAD,
        PASSING_CONCLUSIONS, PER_PAGE, ROOT_CAUSE_REPORTS, RunAttemptKey, RunOrderKey, Verdict,
        _created_before, _effective, _find_zero_step_cancelled_ids, _from_older_attempt,
        _is_cancelled, _is_head_workflow_run, _is_skipped, _log_failure_reason, _matching_job,
        _pass_is_superseded, _run_order, _run_succeeded, classify_failure,
        classify_failure_explained, fetch_checks, fetch_failure_log,
        fetch_failure_log_explained, fetch_head_checks, fetch_head_workflow_runs,
        fetch_required_check_names, first_error_line, has_active_head_workflow_run,
        is_zero_step_cancelled_job, judge_check_runs, root_cause_reports, strip_ansi,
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

CODERABBIT_LOGINS = {"coderabbitai", "coderabbitai[bot]", "coderabbit[bot]"}

def _is_coderabbit(login: str | None) -> bool:
    return isinstance(login, str) and login.lower() in CODERABBIT_LOGINS

# The human reviews that end a watch: they ask for something.
_ACTIONABLE_REVIEWS = {ReviewVerdict.CHANGES_REQUESTED, ReviewVerdict.COMMENTED}

class CodeRabbitProbeState(Enum):
    DETECTED = "detected"
    NOT_DETECTED = "not_detected"
    DEGRADED = "degraded"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

class CodeRabbitState(Enum):
    QUIET = "quiet"
    SKIPPED = "skipped"
    ACTIONABLE = "actionable"
    DEGRADED = "degraded"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

@dataclass(frozen=True)
class CodeRabbitProbe:
    state: CodeRabbitProbeState
    sampled_merged_prs: int

@dataclass(frozen=True)
class CodeRabbitObservation:
    state: CodeRabbitState
    detail: str | None = None
    actionable: bool = False
    unresolved_threads: int = 0
    ids: frozenset[int] = frozenset()

    @property
    def reason(self) -> str | None:
        return self.detail

def probe_coderabbit(repo: str) -> CodeRabbitProbe:
    recent = _w().gh_json(
        "pr", "list", "--repo", repo, "--state", "merged", "--limit", "5", "--json", "number"
    )
    if not isinstance(recent, list):
        return CodeRabbitProbe(CodeRabbitProbeState.DEGRADED, 0)
    sampled = 0
    for number in parse_pull_numbers(recent):
        sampled += 1
        reviews = parse_review_nodes(
            _w().gh_json("api", f"repos/{repo}/pulls/{number}/reviews?per_page=100")
        )
        if reviews is None:
            return CodeRabbitProbe(CodeRabbitProbeState.DEGRADED, sampled)
        if any(_is_coderabbit(review.login) for review in reviews):
            return CodeRabbitProbe(CodeRabbitProbeState.DETECTED, sampled)
    return CodeRabbitProbe(CodeRabbitProbeState.NOT_DETECTED, sampled)

def _skip_note(body: str) -> str | None:
    """Why CodeRabbit says it is not reviewing, or None."""
    credit_subject = r"credits?|quota|usage\s+limit"
    unavailable = r"exhaust(?:ed|ion)?|out\s+of|deplet(?:ed|ion)?|paused|unavailable"
    credits = re.search(
        rf"(?:{credit_subject}).{{0,100}}(?:{unavailable})|"
        rf"(?:{unavailable}).{{0,100}}(?:{credit_subject})",
        body,
        re.IGNORECASE | re.DOTALL,
    )
    if credits:
        return "credits_exhausted"
    return "review_skipped" if re.search(r"review\s+skipped", body, re.IGNORECASE) else None

def classify_coderabbit(
    threads: list[ReviewNode],
    status_comments: list[ReviewNode],
) -> CodeRabbitObservation:
    ids: set[int] = set()
    unresolved = 0
    for thread in threads:
        if thread.resolved or thread.comments is None:
            continue
        found = [comment for comment in thread.comments.nodes if _is_coderabbit(comment.login)]
        if not found:
            continue
        unresolved += 1
        ids.update(c.database_id for c in found if c.database_id is not None)
    if unresolved:
        return CodeRabbitObservation(
            CodeRabbitState.ACTIONABLE,
            actionable=True,
            unresolved_threads=unresolved,
            ids=frozenset(ids),
        )

    for comment in reversed(status_comments):
        note = _skip_note(comment.body) if _is_coderabbit(comment.login) else None
        if note is not None:
            return CodeRabbitObservation(CodeRabbitState.SKIPPED, detail=note)
    return CodeRabbitObservation(CodeRabbitState.QUIET)

@dataclass(frozen=True)
class GateSnapshot:
    pr: PRSnapshot
    checks: list[CheckRow]
    human_review_ids: frozenset[int]
    coderabbit_probe: CodeRabbitProbe | None
    coderabbit: CodeRabbitObservation | None
    # REST check runs + workflow runs for the head commit (#1330); None when
    # unavailable, in which case the rollup rows above are judged instead.
    head_checks: HeadChecks | None = None

_ROLLUP_PAGE_QUERY = """
query($owner:String!,$name:String!,$oid:GitObjectID!,$after:String!){
  repository(owner:$owner,name:$name){
    object(oid:$oid){... on Commit{statusCheckRollup{contexts(first:100,after:$after){nodes{
      __typename
      ... on CheckRun{name status conclusion detailsUrl}
      ... on StatusContext{context state targetUrl}
    } pageInfo{hasNextPage endCursor}}}}}
  }
}
"""

_MAX_ROLLUP_PAGES = 50

def _all_rollup_contexts(
    owner: str, name: str, head_sha: str, first: RollupPage | None
) -> list[RollupEntry] | None:
    """Return every rollup context, following `contexts` pagination (#1604).

    Later pages are pinned to `head_sha`, the commit the first page came
    from, so a push mid-walk cannot splice two commits' checks together.
    Any failed, malformed or unbounded page yields None: a partial rollup is
    never reported as the whole one.
    """
    collected: list[RollupEntry] = []
    page = first
    for _ in range(_MAX_ROLLUP_PAGES):
        if page is None:
            return None
        collected.extend(page.entries)
        if page.has_next is False:
            return collected
        if page.has_next is None or page.cursor is None or not head_sha:
            return None
        reply = _w().gh_json(
            "api",
            "graphql",
            "-f",
            f"query={_ROLLUP_PAGE_QUERY}",
            "-F",
            f"owner={owner}",
            "-F",
            f"name={name}",
            "-f",
            f"oid={head_sha}",
            "-f",
            f"after={page.cursor}",
        )
        page = parse_rollup_reply(reply)
    return None

_REVIEWS_PAGE_QUERY = """
query($id:ID!,$after:String!){
  node(id:$id){... on PullRequest{
    reviews(first:100,after:$after){
      nodes{databaseId state author{login}} pageInfo{hasNextPage endCursor}
    }
  }}
}
"""

_THREADS_PAGE_QUERY = """
query($id:ID!,$after:String!){
  node(id:$id){... on PullRequest{
    reviewThreads(first:100,after:$after){
      nodes{id isResolved comments(first:20){
        nodes{databaseId body author{login}} pageInfo{hasNextPage endCursor}
      }}
      pageInfo{hasNextPage endCursor}
    }
  }}
}
"""

_THREAD_COMMENTS_PAGE_QUERY = """
query($id:ID!,$after:String!){
  node(id:$id){... on PullRequestReviewThread{
    comments(first:100,after:$after){
      nodes{databaseId body author{login}} pageInfo{hasNextPage endCursor}
    }
  }}
}
"""

def _all_node_connection(
    node_id: str | None, field: ConnectionField, query: str, first: ReviewPage | None
) -> list[ReviewNode] | None:
    """Return every node of `field`, paging through `node(id:)` (#1617).

    Follow-up pages are pinned to `node_id` (the pull request or review
    thread the first page came from). Same fail-closed rules as
    `_all_rollup_contexts`: any failed, malformed or unbounded page yields
    None, so a partial list is never treated as the whole one.
    """
    collected: list[ReviewNode] = []
    page = first
    for _ in range(_MAX_ROLLUP_PAGES):
        if page is None or not page.complete:
            return None
        collected.extend(page.nodes)
        if page.has_next is False:
            return collected
        if page.has_next is None or page.cursor is None or not node_id:
            return None
        reply = _w().gh_json(
            "api",
            "graphql",
            "-f",
            f"query={query}",
            "-f",
            f"id={node_id}",
            "-f",
            f"after={page.cursor}",
        )
        page = parse_review_reply(reply, field)
    return None

def _snapshot_gap(reason: FreeText) -> None:
    """Record why no snapshot was produced, so logs name the real cause."""
    _w().LAST_SNAPSHOT_FAILURE = reason
    return None

def _probe_recent_pulls(recent: list[RecentPull] | None) -> CodeRabbitProbe | None:
    """Whether CodeRabbit reviews recent PRs here; None when a review list is cut."""
    if recent is None:
        return CodeRabbitProbe(CodeRabbitProbeState.DEGRADED, 0)
    sampled = 0
    for pull in recent:
        sampled += 1
        if pull.reviews is None or pull.reviews.has_next is not False:
            return None
        if any(_is_coderabbit(review.login) for review in pull.reviews.nodes):
            return CodeRabbitProbe(CodeRabbitProbeState.DETECTED, sampled)
    return CodeRabbitProbe(CodeRabbitProbeState.NOT_DETECTED, sampled)

class CodeRabbitGate(NamedTuple):
    probe: CodeRabbitProbe
    observation: CodeRabbitObservation

def _fetch_coderabbit_gate(pull: GatePull) -> CodeRabbitGate | None:
    """The CodeRabbit half of the gate; None (with the gap recorded) when cut."""
    comments = pull.comments
    if comments is None or comments.has_previous is not False:
        return _snapshot_gap("PR comments truncated (more than 100)")
    threads = _all_node_connection(
        pull.node_id, ConnectionField.REVIEW_THREADS, _THREADS_PAGE_QUERY, pull.threads
    )
    if threads is None:
        return _snapshot_gap("review-thread pagination failed or was malformed")
    full_threads: list[ReviewNode] = []
    for thread in threads:
        nodes = _all_node_connection(
            thread.node_id, ConnectionField.COMMENTS, _THREAD_COMMENTS_PAGE_QUERY, thread.comments
        )
        if nodes is None:
            return _snapshot_gap("review-thread comment pagination failed or was malformed")
        full_threads.append(replace(thread, comments=ReviewPage(nodes)))
    probe = _probe_recent_pulls(pull.recent)
    if probe is None:
        return _snapshot_gap("recent PR reviews truncated (more than 100)")
    if comments.malformed:
        observation = CodeRabbitObservation(CodeRabbitState.DEGRADED, detail="malformed_payload")
    else:
        observation = classify_coderabbit(full_threads, comments.nodes)
    return CodeRabbitGate(probe, observation)

def fetch_gate_snapshot(repo: str, pr: int, *, include_coderabbit: bool) -> GateSnapshot | None:
    _snapshot_gap("GraphQL call failed or returned no pull request")
    owner, separator, name = repo.partition("/")
    if not separator or not owner or not name:
        return None
    query = """
query($owner:String!,$name:String!,$number:Int!,$includeCoderabbit:Boolean!){
  repository(owner:$owner,name:$name){
    pullRequest(number:$number){
      id number state mergeable mergeStateStatus headRefOid baseRefName headRefName
      autoMergeRequest{enabledAt} mergeQueueEntry{state}
      reviews(first:100){
        nodes{databaseId state author{login}} pageInfo{hasNextPage endCursor}
      }
      reviewThreads(first:100) @include(if:$includeCoderabbit){
        nodes{id isResolved comments(first:20){
          nodes{databaseId body author{login}} pageInfo{hasNextPage endCursor}
        }}
        pageInfo{hasNextPage endCursor}
      }
      comments(last:100) @include(if:$includeCoderabbit){
        nodes{body author{login}} pageInfo{hasPreviousPage}
      }
      commits(last:1){nodes{commit{statusCheckRollup{contexts(first:100){nodes{
        __typename
        ... on CheckRun{name status conclusion detailsUrl}
        ... on StatusContext{context state targetUrl}
      } pageInfo{hasNextPage endCursor}}}}}}
    }
    recent:pullRequests(first:5,states:MERGED,orderBy:{field:UPDATED_AT,direction:DESC})
      @include(if:$includeCoderabbit){
      nodes{number reviews(first:100){nodes{author{login}} pageInfo{hasNextPage}}}
    }
  }
}
"""
    data: GraphqlReplyWire | None = _w().gh_json(
        "api",
        "graphql",
        "-f",
        f"query={query}",
        "-F",
        f"owner={owner}",
        "-F",
        f"name={name}",
        "-F",
        f"number={pr}",
        "-F",
        f"includeCoderabbit={'true' if include_coderabbit else 'false'}",
    )
    pull = parse_gate_pull(data, pr)
    if pull is None:
        return None
    reviews = _all_node_connection(
        pull.node_id, ConnectionField.REVIEWS, _REVIEWS_PAGE_QUERY, pull.reviews
    )
    if reviews is None:
        return _snapshot_gap("reviews pagination failed or was malformed")
    if not pull.commit_readable:
        return None
    head_sha = pull.snapshot.head_sha
    rollup: list[RollupEntry] | None = []
    if pull.has_rollup:
        rollup = _all_rollup_contexts(owner, name, head_sha, pull.rollup)
    if rollup is None:
        return _snapshot_gap("check-context pagination failed or was malformed")
    coderabbit: CodeRabbitGate | None = None
    if include_coderabbit:
        coderabbit = _fetch_coderabbit_gate(pull)
        if coderabbit is None:
            return None
    # GitHub already keeps only the newest status per context in the rollup.
    statuses = [entry.status for entry in rollup if entry.status is not None]
    return GateSnapshot(
        pr=pull.snapshot,
        checks=[entry.row for entry in rollup],
        human_review_ids=_actionable_human_ids(reviews),
        coderabbit_probe=coderabbit.probe if coderabbit is not None else None,
        coderabbit=coderabbit.observation if coderabbit is not None else None,
        head_checks=_w().fetch_head_checks(repo, head_sha, statuses),
    )

def _actionable_human_ids(reviews: list[ReviewNode]) -> frozenset[int]:
    return frozenset(
        review.database_id
        for review in reviews
        if review.database_id is not None
        and not review.by_bot
        and review.verdict in _ACTIONABLE_REVIEWS
    )

def fetch_coderabbit(repo: str, pr: int) -> CodeRabbitObservation:
    owner, separator, name = repo.partition("/")
    if not separator or not owner or not name:
        return CodeRabbitObservation(CodeRabbitState.DEGRADED, detail="invalid_repo")
    query = """
query($owner:String!,$name:String!,$number:Int!){
  repository(owner:$owner,name:$name){
    pullRequest(number:$number){
      reviewThreads(first:100){
        nodes{isResolved comments(first:20){nodes{databaseId body author{login}}}}
      }
    }
  }
}
"""
    thread_data: GraphqlReplyWire | None = _w().gh_json(
        "api",
        "graphql",
        "-f",
        f"query={query}",
        "-F",
        f"owner={owner}",
        "-F",
        f"name={name}",
        "-F",
        f"number={pr}",
    )
    comments = _w().gh_json("api", f"repos/{repo}/issues/{pr}/comments?per_page=100")
    if not isinstance(thread_data, dict) or not isinstance(comments, list):
        return CodeRabbitObservation(CodeRabbitState.DEGRADED, detail="api_error")
    threads = parse_thread_nodes(thread_data)
    if threads is None:
        return CodeRabbitObservation(CodeRabbitState.DEGRADED, detail="malformed_payload")
    return classify_coderabbit(threads, parse_review_nodes(comments) or [])

def _is_coderabbit_context(context: str | None) -> bool:
    return isinstance(context, str) and context.strip().lower() == CODERABBIT_STATUS_CONTEXT

def newest_coderabbit_status(statuses: list[LegacyCommitStatus]) -> LegacyCommitStatus | None:
    """The newest `CodeRabbit` commit status (highest id), or None."""
    # The REST list is newest first, so `max` keeps the newer one on equal ids.
    found = [status for status in statuses if _is_coderabbit_context(status.context)]
    return max(found, key=lambda status: status.status_id, default=None)

class CodeRabbitStatusRead(NamedTuple):
    read_ok: bool
    record: LegacyCommitStatus | None

@dataclass(frozen=True)
class YamlPathEntry:
    indent: int
    key: str

@dataclass(frozen=True)
class CodeRabbitSignature:
    cr_state: CodeRabbitState
    detail: str | None

def fetch_coderabbit_status(repo: str, sha: str) -> CodeRabbitStatusRead:
    """(read ok, newest `CodeRabbit` status) on one commit (#1332)."""
    statuses = parse_commit_statuses(
        _w().gh_json("api", f"repos/{repo}/commits/{sha}/statuses?per_page=100")
    )
    if statuses is None:
        return CodeRabbitStatusRead(False, None)
    return CodeRabbitStatusRead(True, newest_coderabbit_status(statuses))

def coderabbit_status_age(status: LegacyCommitStatus | None) -> float | None:
    """Seconds since a pending `CodeRabbit` status was created, or None.

    The age outlives one watch, so a chaperone's short re-watches share one
    CodeRabbit wait instead of each starting (or clipping) its own.
    """
    if status is None or status.state is not CommitStatusState.PENDING:
        return None
    created = _parse_iso(status.created_at)
    return max(0.0, _w()._wall_now() - created) if created is not None else None

@dataclass(frozen=True)
class CodeRabbitNote:
    """How the CodeRabbit gate ended, and the word a green verdict prints for it."""

    outcome: CodeRabbitOutcome
    text: str

def _coderabbit_note(outcome: CodeRabbitOutcome) -> CodeRabbitNote:
    return CodeRabbitNote(outcome, outcome.to_wire())

def coderabbit_status_outcome(status: LegacyCommitStatus) -> CodeRabbitNote:
    """What the review's commit status says; another final state keeps its own word."""
    if status.state is CommitStatusState.PENDING:
        return _coderabbit_note(CodeRabbitOutcome.PENDING)
    if re.search(r"rate[\s-]*limit", status.description, re.IGNORECASE):
        return _coderabbit_note(CodeRabbitOutcome.RATE_LIMITED)
    if re.search(r"\bskip", status.description, re.IGNORECASE):
        return _coderabbit_note(CodeRabbitOutcome.SKIPPED)
    if status.state is CommitStatusState.SUCCESS or not status.wire_text:
        return _coderabbit_note(CodeRabbitOutcome.COMPLETED)
    return CodeRabbitNote(CodeRabbitOutcome.OTHER, status.wire_text)

def coderabbit_gate_note(
    read_ok: bool, status: LegacyCommitStatus | None, waited: float, wait_cap: float
) -> CodeRabbitNote | None:
    """Pure: the note to go green with, or None to keep waiting (#1332).

    A head with no `CodeRabbit` status gets a short grace
    (`CODERABBIT_ABSENT_GRACE_SEC`, within the cap) and is then `absent`.
    With `wait_cap <= 0` (`--coderabbit-wait 0`) the status is reported as it
    stands and nothing is waited for.
    """
    if read_ok and status is not None:
        note = coderabbit_status_outcome(status)
        if note.outcome is not CodeRabbitOutcome.PENDING:
            return note
    elif read_ok:
        # CodeRabbit is active here but has not started on this head yet:
        # give it a short grace to post its status before going green.
        if waited >= min(wait_cap, float(CODERABBIT_ABSENT_GRACE_SEC)):
            return _coderabbit_note(CodeRabbitOutcome.ABSENT)
        return None
    if wait_cap <= 0:
        return _coderabbit_note(
            CodeRabbitOutcome.PENDING if status is not None else CodeRabbitOutcome.UNREADABLE
        )
    if waited >= wait_cap:
        return _coderabbit_note(CodeRabbitOutcome.TIMEOUT)
    return None

def parse_yaml_false(raw: str) -> bool:
    return raw.lower() in {
        "false",
        "no",
        "off",
    }  # env-flag-ok: YAML boolean literals for .coderabbit.yaml, not env var

def coderabbit_config_disables_auto_review(text: str) -> bool:
    """Pure: `reviews.auto_review.enabled` is false in a `.coderabbit.yaml`.

    A small reader for exactly that key, block or flow style, so the script
    needs no YAML dependency. Anything it cannot read is "not disabled".
    """
    path: list[YamlPathEntry] = []
    for raw in text.splitlines():
        line = raw.split(" #", 1)[0].rstrip()
        if not line.strip() or line.lstrip().startswith(("#", "-")):
            continue
        indent = len(line) - len(line.lstrip())
        key, sep, value = line.strip().partition(":")
        if not sep:
            continue
        key = key.strip().strip("'\"")
        value = value.strip()
        while path and path[-1].indent >= indent:
            path.pop()
        keys = [entry.key for entry in path] + [key]
        if keys == ["reviews", "auto_review", "enabled"]:
            return parse_yaml_false(value.strip("'\""))
        if keys == ["reviews", "auto_review"] and value.startswith("{"):
            flow = re.search(r"\benabled\s*:\s*['\"]?(\w+)", value)
            return flow is not None and parse_yaml_false(flow.group(1))
        if not value:
            path.append(YamlPathEntry(indent, key))
    return False

def fetch_coderabbit_suppressed(repo: str, ref: str) -> bool:
    """The repo turns CodeRabbit's auto review off on `ref` (read once per watch).

    A missing file or a failed read is "not suppressed"; with the default
    no-wait policy that still never stalls green.
    """
    for name in CODERABBIT_CONFIG_FILES:
        content = parse_file_content(
            _w().gh_json("api", f"repos/{repo}/contents/{name}?ref={ref}")
        )
        if content is None:
            continue
        try:
            text = base64.b64decode(content).decode("utf-8", "replace")
        except ValueError:
            continue
        return coderabbit_config_disables_auto_review(text)
    return False

@dataclass
class ReviewState:
    """Tracks new human reviews and actionable CodeRabbit threads."""

    coderabbit_enabled: bool = False
    # CodeRabbit said it skipped this PR: never re-enable it by re-checking.
    coderabbit_skipped: bool = False
    seen_review_ids: set[int] = field(default_factory=set)
    seen_coderabbit_ids: set[int] = field(default_factory=set)
    initialized: bool = False
    last_coderabbit_state: CodeRabbitSignature | None = None

    def update(self, pr: int, repo: str | None, log: WatchLog | None = None) -> bool:
        repo_arg = repo or _w()._resolve_origin_repo()
        if not repo_arg:
            if log:
                log.emit("api_degraded", source="reviews", reason="repo_unresolved")
            return False
        reviews = parse_review_nodes(
            _w().gh_json("api", f"repos/{repo_arg}/pulls/{pr}/reviews?per_page=100")
        )
        if reviews is None and log:
            log.emit("api_degraded", source="reviews", reason="api_error")

        observation = _w().fetch_coderabbit(repo_arg, pr) if self.coderabbit_enabled else None
        return self.update_prefetched(_actionable_human_ids(reviews or []), observation, log)

    def update_prefetched(
        self,
        human_ids: frozenset[int],
        observation: CodeRabbitObservation | None,
        log: WatchLog | None = None,
    ) -> bool:
        coderabbit_actionable = False
        if self.coderabbit_enabled and observation is not None:
            signature = CodeRabbitSignature(observation.state, observation.reason)
            if signature != self.last_coderabbit_state and log:
                payload: CodeRabbitLogWire = {"state": observation.state.to_wire()}
                if observation.reason:
                    payload["reason"] = observation.reason
                if observation.unresolved_threads:
                    payload["unresolved_threads"] = observation.unresolved_threads
                log.emit("coderabbit", coderabbit=payload)
            self.last_coderabbit_state = signature
            if observation.state is CodeRabbitState.SKIPPED:
                self.coderabbit_enabled = False
                self.coderabbit_skipped = True
            if observation.actionable:
                new_ids = set(observation.ids) - self.seen_coderabbit_ids
                coderabbit_actionable = bool(new_ids) or not self.initialized
                self.seen_coderabbit_ids.update(observation.ids)

        if not self.initialized:
            self.seen_review_ids = set(human_ids)
            self.initialized = True
            return coderabbit_actionable
        new_human = set(human_ids) - self.seen_review_ids
        self.seen_review_ids = set(human_ids)
        return bool(new_human) or coderabbit_actionable

class CancelMode(Enum):
    RUNS = "runs"
    JOBS = "jobs"
    NONE = "none"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: str) -> CancelMode:
        return cls(value)

@dataclass
class CancelOptions:
    on: set[str]
    mode: CancelMode
    timeout: int
    require: bool
    dry_run: bool
    ignore_permission_errors: bool
    no_retry: bool
    # The head SHA the watch started on (#1418); runs on any other SHA are
    # never cancelled, so an orphaned watch cannot kill a fix's fresh CI.
    pinned_sha: str | None = None

def cancel_pr_runs(  # noqa: C901
    pr: int,
    repo: str | None,
    head_sha: str,
    opts: CancelOptions,
    log: WatchLog | None = None,
    *,
    scope: dict[str, int] | None = None,
) -> int:
    """Cancel non-completed workflow runs on the PR's head SHA.

    `scope` (workflow key -> failing run id) limits cancellation to the
    failing run itself and runs of its workflow provably created before it:
    never a newer run, never another workflow (#1330), and never a run whose
    order is ambiguous, such as one created in the same second (#1710).

    Returns the number of cancel attempts. Failures are surfaced as
    `CANCEL <id> status=…` lines on stdout.
    """
    if opts.mode is CancelMode.NONE:
        return 0
    if not head_sha:
        if log:
            log.emit("cancel_item", status="skipped", reason="head_sha_missing")
        return 0
    repo_arg = repo if repo else _w()._resolve_origin_repo()
    if not repo_arg:
        print(f"CANCEL  skipped: could not resolve repo for PR #{pr}")
        if log:
            log.emit("cancel_item", status="skipped", reason="repo_unresolved")
        return 0
    listed = _w().paginate(f"repos/{repo_arg}/actions/runs?head_sha={head_sha}", "workflow_runs")
    if listed is None:
        if log:
            log.emit("api_degraded", source="cancel_runs", reason="fetch_failed")
        return 0
    runs = parse_workflow_runs(listed)
    by_id = {run.run_id: run for run in runs}
    attempts = 0
    for run in runs:
        if run.status in (RunStatus.COMPLETED, RunStatus.CANCELLED):
            continue
        rid = run.run_id
        if run.head_sha != head_sha:
            if log:
                log.emit(
                    "cancel_item",
                    mode="runs",
                    run_id=rid,
                    status="skipped",
                    reason=("head_sha_mismatch" if run.head_sha else "head_sha_missing"),
                )
            continue
        if scope is not None:
            limit = scope.get(run.workflow_key)
            if limit is None or not (rid == limit or _w()._created_before(run, by_id.get(limit))):
                if log:
                    log.emit(
                        "cancel_item",
                        mode=opts.mode.to_wire(),
                        run_id=rid,
                        status="skipped",
                        reason="out_of_scope",
                    )
                continue
            if rid == limit and _keep_failing_run(repo_arg, rid, log, opts.mode):
                continue
        if opts.mode is CancelMode.JOBS:
            attempts += _cancel_run_jobs(repo_arg, rid, opts, log)
            continue
        attempts += 1
        if opts.dry_run:
            print(f"CANCEL  workflow_run={rid} status=DRY-RUN")
            if log:
                log.emit("cancel_item", mode="runs", run_id=rid, status="dry_run")
            continue
        cancel = _w().gh("api", "-X", "POST", f"repos/{repo_arg}/actions/runs/{rid}/cancel")
        _report_cancel(rid, cancel, opts, log, CancelMode.RUNS)
    return attempts

def _cancel_run_jobs(repo: str, run_id: int, opts: CancelOptions, log: WatchLog | None) -> int:
    """`--cancel-mode jobs`: cancel each unfinished job of one run; the attempts made."""
    read = parse_jobs_reply(
        _w().gh_json("api", f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100")
    )  # ci-lint: allow GHAPI-001 on exit only: the jobs of a run being cancelled
    if read.problem is not None:
        if log:
            log.emit(
                "api_degraded",
                source="cancel_jobs",
                reason=read.problem.to_wire(),
                run_id=run_id,
            )
        return 0
    attempts = 0
    for job in read.jobs:
        if job.status is RunStatus.COMPLETED or job.check_id is None:
            continue
        attempts += 1
        if opts.dry_run:
            print(f"CANCEL  job={job.check_id} status=DRY-RUN")
            if log:
                log.emit("cancel_item", mode="jobs", item_id=job.check_id, status="dry_run")
            continue
        cancel = _w().gh("api", "-X", "POST", f"repos/{repo}/actions/jobs/{job.check_id}/cancel")
        _report_cancel(job.check_id, cancel, opts, log, CancelMode.JOBS)
    return attempts

def _keep_failing_run(repo: str, run_id: int, log: WatchLog | None, mode: CancelMode) -> bool:
    """True when the failing run must not be cancelled (obs-rust/obs-studio#13).

    GitHub cancels whole runs only; it has no per-job cancel. Cancelling the
    failing run would throw away every sibling job still in progress (a full
    build an hour in) along with its timing and result. So the failing run is
    cancelled only when nothing in it is running any more: its remaining jobs
    are all queued or waiting, which costs nothing to drop. When its jobs
    cannot be read, it is kept: a lost result is not recoverable, CI minutes
    are.
    """
    jobs = _w().paginate(f"repos/{repo}/actions/runs/{run_id}/jobs", "jobs")
    if jobs is None:
        reason = "jobs_unreadable"
    elif any(job.status is RunStatus.IN_PROGRESS for job in parse_checks(jobs)):
        reason = "jobs_in_progress"
    else:
        return False
    print(f"CANCEL  workflow_run={run_id} status=skipped  ({reason}: in-flight results kept)")
    if log:
        log.emit("cancel_item", mode=mode.to_wire(), run_id=run_id, status="skipped", reason=reason)
    return True

def _report_cancel(
    item_id: int,
    res: GhResult,
    opts: CancelOptions,
    log: WatchLog | None,
    mode: CancelMode,
) -> None:
    if res.ok:
        print(f"CANCEL  id={item_id} status=cancelled")
        if log:
            log.emit("cancel_item", mode=mode.to_wire(), item_id=item_id, status="cancelled")
        return
    stderr = res.stderr or ""
    err = stderr.strip().splitlines()
    err_first = err[0] if err else "unknown"
    if "HTTP 403" in stderr or "Resource not accessible" in stderr:
        print(f"CANCEL  id={item_id} status=permission_denied  ({err_first})")
        if log:
            log.emit(
                "cancel_item",
                mode=mode.to_wire(),
                item_id=item_id,
                status="permission_denied",
                required=opts.require,
            )
    elif "HTTP 404" in stderr or "HTTP 409" in stderr or "HTTP 422" in stderr:
        # 409: another watcher on the same PR already cancelled it (#1332).
        print(f"CANCEL  id={item_id} status=already_completed")
        if log:
            log.emit("cancel_item", mode=mode.to_wire(), item_id=item_id, status="already_completed")
    else:
        print(f"CANCEL  id={item_id} status=error  ({err_first})")
        if log:
            log.emit(
                "cancel_item",
                mode=mode.to_wire(),
                item_id=item_id,
                status="error",
                required=opts.require,
            )

_GITHUB_REMOTE = re.compile(
    r"^(?:[a-z][a-z0-9+.-]*://)?(?:[^@/\s]+@)?github\.com(?::\d+)?[:/]"
    r"([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+?)(?:\.git)?/?$",
    re.IGNORECASE,
)

def github_repo_from_url(url: str) -> str | None:
    """`owner/name` of a github.com remote URL (https, ssh, scp-style), or None."""
    match = _GITHUB_REMOTE.match(url.strip())
    return f"{match.group(1)}/{match.group(2)}" if match else None

_GITHUB_PR_URL = re.compile(
    r"^https?://github\.com/([A-Za-z0-9_.-]+)/([A-Za-z0-9_.-]+)/pull/(\d+)(?:[/?#].*)?$",
    re.IGNORECASE,
)

class PrUrlRef(NamedTuple):
    repo: str
    number: int

class SelectorError(NamedTuple):
    exit_code: int
    detail: str

def github_pr_from_url(url: str) -> PrUrlRef | None:
    """(`owner/name`, number) of a github.com pull-request URL, or None."""
    match = _GITHUB_PR_URL.match(url.strip())
    return PrUrlRef(f"{match.group(1)}/{match.group(2)}", int(match.group(3))) if match else None

def _git_origin_url() -> str | None:
    return _git_line("remote", "get-url", "origin")

def _git_line(*args: str) -> str | None:
    """The trimmed stdout of a git command, or None when it fails."""
    try:
        res = _w().RunningProcess.run(
            ["git", *args],
            capture_output=True,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=GH_CALL_TIMEOUT_SEC,
        )
    except (OSError, TimeoutError, TimeoutExpired):
        return None
    if res.returncode != 0:
        return None
    return (res.stdout or "").strip() or None

def _resolve_origin_repo() -> str | None:
    """The repository a watch without `--repo` targets (#1741).

    `origin` wins: a bare `gh pr view N` in a fork without `gh repo
    set-default` resolves to the *parent*, which watched nektos/act#1 instead
    of zackees/act2#1. gh's default repo is asked only when origin is not a
    github.com URL.
    """
    origin = _git_origin_url()
    repo = github_repo_from_url(origin) if origin else None
    if repo:
        return repo
    res = _w().gh("repo", "view", "--json", "nameWithOwner")
    if not res.ok:
        return None
    return parse_name_with_owner(res.stdout)

def parse_branch_name(raw: str | None) -> str | None:
    """A branch name; None for git's `HEAD` placeholder (detached) or nothing."""
    return raw if raw and raw != "HEAD" else None

def resolve_pr_selector(selector: str | None, repo: str | None) -> PrUrlRef | SelectorError:
    """(`owner/name`, PR number) for a PR selector, or (exit code, why).

    The selector is what `gh pr checks` accepts: a number, a branch, a PR URL,
    or nothing for the current branch. A URL names its own repository. Every
    other selector resolves on `--repo`, else on origin (#1741): a bare
    `gh pr view <branch>` in a fork looks the branch up on the parent.
    """
    if selector:
        from_url = github_pr_from_url(selector)
        if from_url:
            return from_url
    repo = repo or _w()._resolve_origin_repo()
    if not repo:
        return SelectorError(
            EXIT_GITHUB_UNREACHABLE, "no repository: pass --repo or add an `origin` remote"
        )
    if selector and selector.isdigit():
        return PrUrlRef(repo, int(selector))
    branch = parse_branch_name(selector or _git_line("rev-parse", "--abbrev-ref", "HEAD"))
    if branch is None:
        return SelectorError(EXIT_USAGE, "no PR selector and no current branch (detached HEAD?)")
    res = _w().gh("pr", "view", branch, "--repo", repo, "--json", "number", "--jq", ".number")
    number = res.stdout.strip()
    if not res.ok or not number.isdigit():
        detail = res.stderr.strip() or f"gh returned {number[:80]!r}"
        return SelectorError(EXIT_GITHUB_UNREACHABLE, f"no PR for {branch!r} in {repo}: {detail}")
    return PrUrlRef(repo, int(number))

def _exit_after_cancel(
    code: int,
    on_label: str,
    pr: int,
    repo: str | None,
    head_sha: str,
    opts: CancelOptions,
    log: WatchLog | None = None,
) -> None:
    """Cancel (if enabled) then exit `code`."""
    _cancel_for_exit(on_label, pr, repo, head_sha, opts, log)
    _finish_exit(code, on_label, log)

def _cancel_for_exit(
    on_label: str,
    pr: int,
    repo: str | None,
    head_sha: str,
    opts: CancelOptions,
    log: WatchLog | None = None,
    scope: dict[str, int] | None = None,
) -> None:
    if on_label in opts.on or CancelTrigger.ALWAYS in parse_cancel_triggers(opts.on):
        if opts.pinned_sha and head_sha != opts.pinned_sha:
            print(
                f"NOTE  head moved from {opts.pinned_sha[:7]} to {head_sha[:7]}; "
                "not cancelling runs this watch did not start on",
                file=sys.stderr,
            )
            if log:
                log.emit(
                    "cancel_skipped", reason="head_moved", pinned=opts.pinned_sha, head=head_sha
                )
            return
        if scope is None:
            attempts = _w().cancel_pr_runs(pr, repo, head_sha, opts, log)
        else:
            attempts = _w().cancel_pr_runs(pr, repo, head_sha, opts, log, scope=scope)
        if log:
            log.emit("cancel", trigger=on_label, attempts=attempts, mode=opts.mode.to_wire())

def _finish_exit(
    code: int,
    reason: FreeText,
    log: WatchLog | None = None,
    **fields: Unpack[ExitFieldsWire],
) -> None:
    if log:
        log.emit("EXIT", code=code, reason=reason, **fields)
        log.close()
    sys.exit(code)

def _exit_unreachable(why: str, log: WatchLog | None) -> None:
    detail = _w().LAST_GH_ERROR or "(no gh stderr captured)"
    print(f"GITHUB-UNREACHABLE  {why}: {detail}", file=sys.stderr)
    _finish_exit(EXIT_GITHUB_UNREACHABLE, "github_unreachable", log, why=why, stderr=detail)

class WatchKilled(Exception):
    """SIGINT/SIGTERM arrived; `main` writes the final `EXIT` event."""

    def __init__(self, signum: int) -> None:
        super().__init__(f"signal {signum}")
        self.signum = signum
        self.code = 128 + signum

def install_kill_handlers() -> None:
    """On SIGINT/SIGTERM unwind to `main`, which writes a final `EXIT` event
    and cancels nothing: the caller that killed the watch did not ask for
    cancellation (#1418)."""

    def on_signal(signum: int, _frame: types.FrameType | None) -> None:
        raise WatchKilled(int(signum))

    for sig in (signal.SIGINT, signal.SIGTERM):
        signal.signal(sig, on_signal)
