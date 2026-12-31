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
    from pr_merge_watch import PRSnapshot
    from pr_merge_watch_models import (
        CodeRabbitLogWire, CommitStatusWire, ExitFieldsWire, FreeText, GraphqlReplyWire, ReviewConnectionWire,
        ReviewNodeWire, RollupConnectionWire, RollupNodeWire, parse_graphql_repository,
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

CODERABBIT_LOGINS = {"coderabbitai", "coderabbitai[bot]", "coderabbit[bot]"}

def _is_coderabbit(login: str | None) -> bool:
    return isinstance(login, str) and login.lower() in CODERABBIT_LOGINS

class ReviewVerdict(Enum):
    CHANGES_REQUESTED = "CHANGES_REQUESTED"
    COMMENTED = "COMMENTED"
    OTHER = "other"

# The human reviews that end a watch: they ask for something.
_ACTIONABLE_REVIEWS = {ReviewVerdict.CHANGES_REQUESTED, ReviewVerdict.COMMENTED}

def parse_review_verdict(raw: str | None) -> ReviewVerdict:
    for member in ReviewVerdict:
        if member.value == raw:
            return member
    return ReviewVerdict.OTHER

class RollupKind(Enum):
    CHECK_RUN = "CheckRun"
    STATUS_CONTEXT = "StatusContext"
    OTHER = "other"

def parse_rollup_kind(node: RollupNodeWire) -> RollupKind:
    raw = node.get("__typename")
    for member in RollupKind:
        if member.value == raw:
            return member
    return RollupKind.OTHER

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

# pyrighter: edge
def probe_coderabbit(repo: str) -> CodeRabbitProbe:
    recent = _w().gh_json(
        "pr", "list", "--repo", repo, "--state", "merged", "--limit", "5", "--json", "number"
    )
    if not isinstance(recent, list):
        return CodeRabbitProbe(CodeRabbitProbeState.DEGRADED, 0)
    sampled = 0
    for item in recent:
        if not isinstance(item, dict) or not isinstance(item.get("number"), int):
            continue
        sampled += 1
        reviews = _w().gh_json("api", f"repos/{repo}/pulls/{item['number']}/reviews?per_page=100")
        if not isinstance(reviews, list):
            return CodeRabbitProbe(CodeRabbitProbeState.DEGRADED, sampled)
        if any(
            isinstance(review, dict) and _is_coderabbit((review.get("user") or {}).get("login"))
            for review in reviews
        ):
            return CodeRabbitProbe(CodeRabbitProbeState.DETECTED, sampled)
    return CodeRabbitProbe(CodeRabbitProbeState.NOT_DETECTED, sampled)

# pyrighter: edge
def classify_coderabbit(  # noqa: C901
    threads: list[ReviewNodeWire],
    status_comments: list[ReviewNodeWire],
) -> CodeRabbitObservation:
    ids: set[int] = set()
    unresolved = 0
    for thread in threads:
        if not isinstance(thread, dict) or thread.get("isResolved") is True:
            continue
        nodes = (thread.get("comments") or {}).get("nodes", [])
        if not isinstance(nodes, list):
            continue
        coderabbit_comments = [
            comment
            for comment in nodes
            if isinstance(comment, dict)
            and _is_coderabbit((comment.get("author") or {}).get("login"))
        ]
        if not coderabbit_comments:
            continue
        unresolved += 1
        for comment in coderabbit_comments:
            comment_id = comment.get("databaseId")
            if isinstance(comment_id, int):
                ids.add(comment_id)
    if unresolved:
        return CodeRabbitObservation(
            CodeRabbitState.ACTIONABLE,
            actionable=True,
            unresolved_threads=unresolved,
            ids=frozenset(ids),
        )

    for comment in reversed(status_comments):
        if not isinstance(comment, dict):
            continue
        if not _is_coderabbit((comment.get("user") or {}).get("login")):
            continue
        body = str(comment.get("body", ""))
        credit_subject = r"credits?|quota|usage\s+limit"
        unavailable = r"exhaust(?:ed|ion)?|out\s+of|deplet(?:ed|ion)?|paused|unavailable"
        credits = re.search(
            rf"(?:{credit_subject}).{{0,100}}(?:{unavailable})|"
            rf"(?:{unavailable}).{{0,100}}(?:{credit_subject})",
            body,
            re.IGNORECASE | re.DOTALL,
        )
        if credits:
            return CodeRabbitObservation(CodeRabbitState.SKIPPED, detail="credits_exhausted")
        if re.search(r"review\s+skipped", body, re.IGNORECASE):
            return CodeRabbitObservation(CodeRabbitState.SKIPPED, detail="review_skipped")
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

_CONCLUSION_BUCKETS = {
    CheckConclusion.SUCCESS: "pass",
    CheckConclusion.NEUTRAL: "pass",
    CheckConclusion.SKIPPED: "skipping",
    CheckConclusion.CANCELLED: "cancel",
}

_COMMIT_STATUS_BUCKETS = {
    CommitStatusState.SUCCESS: "pass",
    CommitStatusState.PENDING: "pending",
    CommitStatusState.EXPECTED: "pending",
}

def _rollup_check(node: RollupNodeWire) -> CheckRow | None:
    kind = parse_rollup_kind(node)
    if kind is RollupKind.CHECK_RUN:
        name = str(node.get("name", ""))
        status = str(node.get("status", "")).upper()
        conclusion = str(node.get("conclusion") or "").upper()
        if parse_check_status(status) is not CheckRunStatus.COMPLETED:
            bucket = "pending"
        else:
            bucket = _CONCLUSION_BUCKETS.get(parse_conclusion(conclusion), "fail")
        return CheckRow(
            name,
            bucket,
            CheckRowState.from_wire(conclusion or status),
            node.get("detailsUrl") or None,
        )
    if kind is RollupKind.STATUS_CONTEXT:
        name = str(node.get("context", ""))
        state = str(node.get("state", "")).upper()
        bucket = _COMMIT_STATUS_BUCKETS.get(parse_commit_status_state(state), "fail")
        return CheckRow(name, bucket, CheckRowState.from_wire(state), node.get("targetUrl") or None)
    return None

# pyrighter: edge
def _connection_truncated(
    connection: ReviewConnectionWire | None, *, from_end: bool = False
) -> bool:
    if not isinstance(connection, dict):
        return True
    page_info = connection.get("pageInfo")
    if not isinstance(page_info, dict):
        return True
    key = "hasPreviousPage" if from_end else "hasNextPage"
    value = page_info.get(key)
    return not isinstance(value, bool) or value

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

# pyrighter: edge
def _all_rollup_contexts(
    owner: str, name: str, head_sha: str, contexts: RollupConnectionWire | None
) -> list[RollupNodeWire] | None:
    """Return every rollup context, following `contexts` pagination (#1604).

    Later pages are pinned to `head_sha`, the commit the first page came
    from, so a push mid-walk cannot splice two commits' checks together.
    Any failed, malformed or unbounded page yields None: a partial rollup is
    never reported as the whole one.
    """
    collected: list[RollupNodeWire] = []
    for _ in range(_MAX_ROLLUP_PAGES):
        if not isinstance(contexts, dict):
            return None
        nodes = contexts.get("nodes")
        page_info = contexts.get("pageInfo")
        if not isinstance(nodes, list) or not isinstance(page_info, dict):
            return None
        collected.extend(node for node in nodes if isinstance(node, dict))
        has_next = page_info.get("hasNextPage")
        if has_next is False:
            return collected
        cursor = page_info.get("endCursor")
        if has_next is not True or not isinstance(cursor, str) or not cursor or not head_sha:
            return None
        data: GraphqlReplyWire | None = _w().gh_json(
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
            f"after={cursor}",
        )
        commit = parse_graphql_repository(data).get("object")
        rollup = commit.get("statusCheckRollup") if isinstance(commit, dict) else None
        contexts = rollup.get("contexts") if isinstance(rollup, dict) else None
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

def parse_connection(node: ReviewNodeWire | None, field: str) -> ReviewConnectionWire | None:
    return node.get(field) if isinstance(node, dict) else None

# pyrighter: edge
def _all_node_connection(
    node_id: str | int | None, field: str, query: str, first: ReviewConnectionWire | None
) -> list[ReviewNodeWire] | None:
    """Return every node of `field`, paging through `node(id:)` (#1617).

    Follow-up pages are pinned to `node_id` (the pull request or review
    thread the first page came from). Same fail-closed rules as
    `_all_rollup_contexts`: any failed, malformed or unbounded page yields
    None, so a partial list is never treated as the whole one.
    """
    collected: list[ReviewNodeWire] = []
    connection: ReviewConnectionWire | None = first
    for _ in range(_MAX_ROLLUP_PAGES):
        if not isinstance(connection, dict):
            return None
        nodes = connection.get("nodes")
        page_info = connection.get("pageInfo")
        if not isinstance(nodes, list) or not isinstance(page_info, dict):
            return None
        collected.extend(node for node in nodes if isinstance(node, dict))
        has_next = page_info.get("hasNextPage")
        if has_next is False:
            return collected
        cursor = page_info.get("endCursor")
        if (
            has_next is not True
            or not isinstance(cursor, str)
            or not cursor
            or not isinstance(node_id, str)
            or not node_id
        ):
            return None
        data = _w().gh_json(
            "api", "graphql", "-f", f"query={query}", "-f", f"id={node_id}", "-f", f"after={cursor}"
        )
        node = ((data or {}).get("data") or {}).get("node") if isinstance(data, dict) else None
        connection = parse_connection(node, field)
    return None

def _snapshot_gap(reason: FreeText) -> None:
    """Record why no snapshot was produced, so logs name the real cause."""
    _w().LAST_SNAPSHOT_FAILURE = reason
    return None

# pyrighter: edge
def fetch_gate_snapshot(repo: str, pr: int, *, include_coderabbit: bool) -> GateSnapshot | None:  # noqa: C901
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
    repository = parse_graphql_repository(data)
    pull = repository.get("pullRequest")
    if not isinstance(pull, dict):
        return None

    pull_id = pull.get("id")
    review_nodes = _all_node_connection(
        pull_id, "reviews", _REVIEWS_PAGE_QUERY, pull.get("reviews")
    )
    if review_nodes is None:
        return _snapshot_gap("reviews pagination failed or was malformed")

    commit_nodes = (pull.get("commits") or {}).get("nodes") or []
    rollup_nodes: list[RollupNodeWire] = []
    if isinstance(commit_nodes, list) and commit_nodes and isinstance(commit_nodes[-1], dict):
        commit = commit_nodes[-1].get("commit")
        if not isinstance(commit, dict):
            return None
        rollup = commit.get("statusCheckRollup")
        if rollup is not None:
            if not isinstance(rollup, dict):
                return None
            paged = _all_rollup_contexts(
                owner, name, str(pull.get("headRefOid") or ""), rollup.get("contexts")
            )
            if paged is None:
                return _snapshot_gap("check-context pagination failed or was malformed")
            rollup_nodes = paged
    else:
        return None
    checks = [row for node in rollup_nodes if (row := _rollup_check(node)) is not None]
    # GitHub already keeps only the newest status per context in the rollup.
    statuses: list[CommitStatusWire] = [
        {
            "context": node.get("context"),
            "state": str(node.get("state", "")).lower(),
            "target_url": node.get("targetUrl"),
        }
        for node in rollup_nodes
        if parse_rollup_kind(node) is RollupKind.STATUS_CONTEXT
    ]

    human_ids = frozenset(
        review_id
        for review in review_nodes
        if isinstance(review_id := review.get("databaseId"), int)
        and "[bot]" not in str((review.get("author") or {}).get("login", ""))
        and parse_review_verdict(review.get("state")) in _ACTIONABLE_REVIEWS
    )

    probe: CodeRabbitProbe | None = None
    observation: CodeRabbitObservation | None = None
    if include_coderabbit:
        comments_connection = pull.get("comments")
        if not isinstance(comments_connection, dict) or _connection_truncated(
            comments_connection, from_end=True
        ):
            return _snapshot_gap("PR comments truncated (more than 100)")
        threads = _all_node_connection(
            pull_id, "reviewThreads", _THREADS_PAGE_QUERY, pull.get("reviewThreads")
        )
        if threads is None:
            return _snapshot_gap("review-thread pagination failed or was malformed")
        full_threads: list[ReviewNodeWire] = []
        for thread in threads:
            thread_comments = _all_node_connection(
                thread.get("id"), "comments", _THREAD_COMMENTS_PAGE_QUERY, thread.get("comments")
            )
            if thread_comments is None:
                return _snapshot_gap("review-thread comment pagination failed or was malformed")
            full_threads.append({**thread, "comments": {"nodes": thread_comments}})
        recent = repository.get("recent")
        recent_nodes = (recent.get("nodes") or []) if isinstance(recent, dict) else None
        sampled = 0
        detected = False
        if isinstance(recent_nodes, list):
            for recent in recent_nodes:
                if not isinstance(recent, dict) or not isinstance(recent.get("number"), int):
                    continue
                sampled += 1
                recent_reviews = recent.get("reviews")
                if not isinstance(recent_reviews, dict) or _connection_truncated(recent_reviews):
                    return _snapshot_gap("recent PR reviews truncated (more than 100)")
                reviews = recent_reviews.get("nodes") or []
                if isinstance(reviews, list) and any(
                    isinstance(review, dict)
                    and _is_coderabbit((review.get("author") or {}).get("login"))
                    for review in reviews
                ):
                    detected = True
                    break
            probe = CodeRabbitProbe(
                CodeRabbitProbeState.DETECTED if detected else CodeRabbitProbeState.NOT_DETECTED,
                sampled,
            )
        else:
            probe = CodeRabbitProbe(CodeRabbitProbeState.DEGRADED, 0)
        comments = comments_connection.get("nodes") or []
        if not isinstance(comments, list):
            observation = CodeRabbitObservation(
                CodeRabbitState.DEGRADED, detail="malformed_payload"
            )
        else:
            normalized_comments: list[ReviewNodeWire] = [
                {"user": comment.get("author") or {}, "body": comment.get("body", "")}
                for comment in comments
                if isinstance(comment, dict)
            ]
            observation = classify_coderabbit(full_threads, normalized_comments)

    return GateSnapshot(
        pr=_w().PRSnapshot(
            number=int(pull.get("number", pr)),
            state=PRState.from_wire(pull.get("state", "UNKNOWN")),
            mergeable=str(pull.get("mergeable", "UNKNOWN")),
            head_sha=str(pull.get("headRefOid", "")),
            base_ref=str(pull.get("baseRefName", "main")),
            head_ref=str(pull.get("headRefName") or ""),
            merge_state=MergeState.from_wire(pull.get("mergeStateStatus") or "UNKNOWN"),
            merge_pending=bool(pull.get("mergeQueueEntry") or pull.get("autoMergeRequest")),
        ),
        checks=checks,
        human_review_ids=human_ids,
        coderabbit_probe=probe,
        coderabbit=observation,
        head_checks=_w().fetch_head_checks(repo, str(pull.get("headRefOid", "")), statuses),
    )

# pyrighter: edge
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
    thread_data = _w().gh_json(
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
    threads = (
        (((thread_data.get("data") or {}).get("repository") or {}).get("pullRequest") or {})
        .get("reviewThreads", {})
        .get("nodes", [])
    )
    if not isinstance(threads, list):
        return CodeRabbitObservation(CodeRabbitState.DEGRADED, detail="malformed_payload")
    return classify_coderabbit(threads, comments)

def _is_coderabbit_context(context: str | None) -> bool:
    return isinstance(context, str) and context.strip().lower() == CODERABBIT_STATUS_CONTEXT

def newest_coderabbit_status(statuses: list[CommitStatusWire]) -> CommitStatusWire | None:
    """The newest `CodeRabbit` commit status (highest id), or None."""
    found = [
        s for s in statuses if isinstance(s, dict) and _is_coderabbit_context(s.get("context"))
    ]
    if not found:
        return None
    # The REST list is newest first; the id orders it when present.
    return max(enumerate(found), key=lambda item: (_w()._as_int(item[1].get("id")) or 0, -item[0]))[1]

class CodeRabbitStatusRead(NamedTuple):
    read_ok: bool
    record: CommitStatusWire | None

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
    data = _w().gh_json("api", f"repos/{repo}/commits/{sha}/statuses?per_page=100")
    if not isinstance(data, list):
        return CodeRabbitStatusRead(False, None)
    return CodeRabbitStatusRead(True, newest_coderabbit_status(data))

def coderabbit_status_age(status: CommitStatusWire | None) -> float | None:
    """Seconds since a pending `CodeRabbit` status was created, or None.

    The age outlives one watch, so a chaperone's short re-watches share one
    CodeRabbit wait instead of each starting (or clipping) its own.
    """
    if not status or parse_coderabbit_outcome(status.get("state")) is not CodeRabbitOutcome.PENDING:
        return None
    raw = status.get("created_at")
    if not isinstance(raw, str):
        return None
    try:
        created = datetime.fromisoformat(raw.replace("Z", "+00:00"))
    except ValueError:
        return None
    return max(0.0, _w()._wall_now() - created.timestamp())

def coderabbit_status_outcome(status: CommitStatusWire) -> str:
    """pending | completed | rate_limited | skipped | <other final state>."""
    state = _w()._lower(status.get("state"))
    if parse_coderabbit_outcome(state) is CodeRabbitOutcome.PENDING:
        return "pending"
    description = str(status.get("description") or "")
    if re.search(r"rate[\s-]*limit", description, re.IGNORECASE):
        return "rate_limited"
    if re.search(r"\bskip", description, re.IGNORECASE):
        return "skipped"
    return "completed" if parse_coderabbit_outcome(state) is CodeRabbitOutcome.SUCCESS else state or "completed"

def coderabbit_gate_note(
    read_ok: bool, status: CommitStatusWire | None, waited: float, wait_cap: float
) -> str | None:
    """Pure: the note to go green with, or None to keep waiting (#1332).

    A head with no `CodeRabbit` status gets a short grace
    (`CODERABBIT_ABSENT_GRACE_SEC`, within the cap) and is then `absent`.
    With `wait_cap <= 0` (`--coderabbit-wait 0`) the status is reported as it
    stands and nothing is waited for.
    """
    if read_ok and status is not None:
        outcome = coderabbit_status_outcome(status)
        if parse_coderabbit_outcome(outcome) is not CodeRabbitOutcome.PENDING:
            return outcome
    elif read_ok:
        # CodeRabbit is active here but has not started on this head yet:
        # give it a short grace to post its status before going green.
        if waited >= min(wait_cap, float(CODERABBIT_ABSENT_GRACE_SEC)):
            return "absent"
        return None
    if wait_cap <= 0:
        return "pending" if status is not None else "unreadable"
    if waited >= wait_cap:
        return "timeout"
    return None

_YAML_FALSE = {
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
            return value.strip("'\"").lower() in _YAML_FALSE
        if keys == ["reviews", "auto_review"] and value.startswith("{"):
            flow = re.search(r"\benabled\s*:\s*['\"]?(\w+)", value)
            return bool(flow) and flow.group(1).lower() in _YAML_FALSE
        if not value:
            path.append(YamlPathEntry(indent, key))
    return False

# pyrighter: edge
def fetch_coderabbit_suppressed(repo: str, ref: str) -> bool:
    """The repo turns CodeRabbit's auto review off on `ref` (read once per watch).

    A missing file or a failed read is "not suppressed"; with the default
    no-wait policy that still never stalls green.
    """
    for name in CODERABBIT_CONFIG_FILES:
        data = _w().gh_json("api", f"repos/{repo}/contents/{name}?ref={ref}")
        if not isinstance(data, dict) or not isinstance(data.get("content"), str):
            continue
        try:
            text = base64.b64decode(data["content"]).decode("utf-8", "replace")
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

    # pyrighter: edge
    def update(self, pr: int, repo: str | None, log: WatchLog | None = None) -> bool:
        repo_arg = repo or _w()._resolve_origin_repo()
        if not repo_arg:
            if log:
                log.emit("api_degraded", source="reviews", reason="repo_unresolved")
            return False
        reviews = _w().gh_json("api", f"repos/{repo_arg}/pulls/{pr}/reviews?per_page=100")
        human_ids: set[int] = set()
        if isinstance(reviews, list):
            for review in reviews:
                if not isinstance(review, dict):
                    continue
                user = str((review.get("user") or {}).get("login", ""))
                rid = review.get("id")
                if (
                    isinstance(rid, int)
                    and "[bot]" not in user
                    and parse_review_verdict(review.get("state")) in _ACTIONABLE_REVIEWS
                ):
                    human_ids.add(rid)
        elif log:
            log.emit("api_degraded", source="reviews", reason="api_error")

        observation = _w().fetch_coderabbit(repo_arg, pr) if self.coderabbit_enabled else None
        return self.update_prefetched(frozenset(human_ids), observation, log)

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

# pyrighter: edge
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
    runs = _w().paginate(f"repos/{repo_arg}/actions/runs?head_sha={head_sha}", "workflow_runs")
    if runs is None:
        if log:
            log.emit("api_degraded", source="cancel_runs", reason="fetch_failed")
        return 0
    by_id = {r["id"]: r for r in runs if isinstance(r, dict) and isinstance(r.get("id"), int)}
    attempts = 0
    for r in runs:
        if not isinstance(r, dict):
            continue
        rid = r.get("id")
        status = r.get("status", "")
        if (
            parse_check_status(status) is CheckRunStatus.COMPLETED
            or parse_conclusion(status) is CheckConclusion.CANCELLED
            or not isinstance(rid, int)
        ):
            continue
        run_head_sha = r.get("head_sha")
        if not isinstance(run_head_sha, str) or run_head_sha != head_sha:
            if log:
                log.emit(
                    "cancel_item",
                    mode="runs",
                    run_id=rid,
                    status="skipped",
                    reason=("head_sha_mismatch" if run_head_sha else "head_sha_missing"),
                )
            continue
        if scope is not None:
            limit = scope.get(_w()._workflow_key(r))
            if limit is None or not (rid == limit or _w()._created_before(r, by_id.get(limit))):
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
        if opts.mode is CancelMode.RUNS:
            attempts += 1
            if opts.dry_run:
                print(f"CANCEL  workflow_run={rid} status=DRY-RUN")
                if log:
                    log.emit("cancel_item", mode="runs", run_id=rid, status="dry_run")
                continue
            cancel = _w().gh("api", "-X", "POST", f"repos/{repo_arg}/actions/runs/{rid}/cancel")
            _report_cancel(rid, cancel, opts, log, CancelMode.RUNS)
        elif opts.mode is CancelMode.JOBS:
            jobs_resp = _w().gh_json(
                "api", f"repos/{repo_arg}/actions/runs/{rid}/jobs?per_page=100"
            )  # ci-lint: allow GHAPI-001 on exit only: the jobs of a run being cancelled
            if not isinstance(jobs_resp, dict):
                if log:
                    log.emit(
                        "api_degraded",
                        source="cancel_jobs",
                        reason="fetch_failed",
                        run_id=rid,
                    )
                continue
            jobs = jobs_resp.get("jobs", [])
            if not isinstance(jobs, list):
                if log:
                    log.emit(
                        "api_degraded",
                        source="cancel_jobs",
                        reason="malformed_payload",
                        run_id=rid,
                    )
                continue
            for j in jobs:
                if not isinstance(j, dict) or parse_check_status(j.get("status")) is CheckRunStatus.COMPLETED:
                    continue
                jid = j.get("id")
                if not isinstance(jid, int):
                    continue
                attempts += 1
                if opts.dry_run:
                    print(f"CANCEL  job={jid} status=DRY-RUN")
                    if log:
                        log.emit("cancel_item", mode="jobs", item_id=jid, status="dry_run")
                    continue
                cancel = _w().gh("api", "-X", "POST", f"repos/{repo_arg}/actions/jobs/{jid}/cancel")
                _report_cancel(jid, cancel, opts, log, CancelMode.JOBS)
    return attempts

# pyrighter: edge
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
    elif any(parse_check_status(j.get("status")) is CheckRunStatus.IN_PROGRESS for j in jobs):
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

# pyrighter: edge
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
    try:
        return json.loads(res.stdout).get("nameWithOwner")
    except json.JSONDecodeError:
        return None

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
