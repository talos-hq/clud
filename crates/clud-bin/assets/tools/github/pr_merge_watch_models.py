#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""Shared enums, constants, dataclasses, and CLI/log parsers for pr_merge_watch.py."""

from __future__ import annotations

import argparse
import fnmatch
import json
import os
import re
import socket
import sys
import time
from collections.abc import Sequence
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime
from enum import Enum, IntEnum
from pathlib import Path
from typing import (
    TYPE_CHECKING,
    Any,
    NamedTuple,
    NoReturn,
    Required,
    TextIO,
    TypeAlias,
    TypedDict,
    Unpack,
)

if TYPE_CHECKING:
    from pr_merge_watch import CancelOptions

_HOST: Any = None


def bind_host(mod: Any) -> None:
    global _HOST
    _HOST = mod


def _w() -> Any:
    return _HOST


# GitHub's (or a tool's) own spelling of a closed set, kept so it can be printed
# back unchanged. Compare it only through the matching `parse_*` enum.
WireSpelling: TypeAlias = str
# Prose or a caller-supplied label that no code branches on.
FreeText: TypeAlias = str
JsonScalar: TypeAlias = "str | int | float | bool | None"


# --- GitHub documents -------------------------------------------------------
# Declared shapes, not validated ones: a field can still be missing or have
# another type, so every reader keeps its own runtime checks.
class StepWire(TypedDict, total=False):
    """A job step, from REST (snake_case) or `gh run view` (camelCase)."""

    name: str | None
    number: int | None
    status: WireSpelling | None
    conclusion: WireSpelling | None
    started_at: str | None
    completed_at: str | None
    startedAt: str | None
    completedAt: str | None


class SuiteRefWire(TypedDict, total=False):
    id: int


class AppRefWire(TypedDict, total=False):
    slug: str | None


class CheckItemWire(TypedDict, total=False):
    """A check run or an Actions job: GitHub numbers both from one sequence."""

    id: int
    name: str | None
    head_sha: str | None
    status: WireSpelling | None
    conclusion: WireSpelling | None
    html_url: str | None
    details_url: str | None
    check_suite: SuiteRefWire | None
    app: AppRefWire | None
    labels: list[str] | None
    steps: list[StepWire] | None
    started_at: str | None
    completed_at: str | None
    startedAt: str | None
    completedAt: str | None


class WorkflowRunWire(TypedDict, total=False):
    id: Required[int]
    name: str | None
    path: str | None
    workflow_id: int
    check_suite_id: int
    head_sha: str | None
    head_branch: str | None
    event: str | None
    status: WireSpelling | None
    conclusion: WireSpelling | None
    created_at: str | None
    updated_at: str | None
    run_started_at: str | None
    run_number: int
    run_attempt: int
    html_url: str | None


class CommitStatusWire(TypedDict, total=False):
    id: int
    context: str | None
    state: WireSpelling | None
    target_url: str | None
    description: str | None
    created_at: str | None


class ListPageWire(TypedDict, total=False):
    """One page of a REST list; the endpoint decides which key it has."""

    jobs: list[CheckItemWire]
    check_runs: list[CheckItemWire]
    workflow_runs: list[WorkflowRunWire]


class PageInfoWire(TypedDict, total=False):
    hasNextPage: bool
    hasPreviousPage: bool
    endCursor: str | None


class ActorWire(TypedDict, total=False):
    login: str | None


class ReviewNodeWire(TypedDict, total=False):
    """A review, a review thread or a comment, from GraphQL or REST."""

    id: str | int
    databaseId: int
    state: WireSpelling | None
    body: str | None
    isResolved: bool
    author: ActorWire | None
    user: ActorWire | None
    comments: ReviewConnectionWire | None


class ReviewConnectionWire(TypedDict, total=False):
    nodes: list[ReviewNodeWire]
    pageInfo: PageInfoWire


# A `CheckRun` or `StatusContext` in a commit's check rollup. Functional form: a
# class body would mangle `__typename`.
RollupNodeWire = TypedDict(
    "RollupNodeWire",
    {
        "__typename": str,
        "name": "str | None",
        "status": "WireSpelling | None",
        "conclusion": "WireSpelling | None",
        "detailsUrl": "str | None",
        "context": "str | None",
        "state": "WireSpelling | None",
        "targetUrl": "str | None",
        "isRequired": bool,
    },
    total=False,
)


class RollupConnectionWire(TypedDict, total=False):
    nodes: list[RollupNodeWire]
    pageInfo: PageInfoWire


class RollupWire(TypedDict, total=False):
    contexts: RollupConnectionWire


class CommitWire(TypedDict, total=False):
    oid: str
    statusCheckRollup: RollupWire | None


class CommitNodeWire(TypedDict, total=False):
    commit: CommitWire


class CommitConnectionWire(TypedDict, total=False):
    nodes: list[CommitNodeWire]


class AutoMergeWire(TypedDict, total=False):
    enabledAt: str


class QueueEntryWire(TypedDict, total=False):
    state: WireSpelling
    position: int
    enqueuedAt: str | None
    headCommit: CommitWire | None


class RemovalNodeWire(TypedDict, total=False):
    reason: FreeText | None
    createdAt: str


class RemovalTimelineWire(TypedDict, total=False):
    nodes: list[RemovalNodeWire]


class LabelWire(TypedDict, total=False):
    name: str


class PullWire(TypedDict, total=False):
    """A pull request as GraphQL and `gh pr view --json` spell it."""

    id: str
    number: int
    state: WireSpelling
    isDraft: bool
    mergeable: str
    mergeStateStatus: WireSpelling | None
    mergedAt: str | None
    headRefOid: str
    headRefName: str | None
    baseRefName: str
    isCrossRepository: bool
    labels: list[LabelWire] | None
    autoMergeRequest: AutoMergeWire | None
    mergeQueueEntry: QueueEntryWire | None
    timelineItems: RemovalTimelineWire
    commits: CommitConnectionWire | None
    reviews: ReviewConnectionWire
    reviewThreads: ReviewConnectionWire
    comments: ReviewConnectionWire


class PullConnectionWire(TypedDict, total=False):
    nodes: list[PullWire]


class NodeRefWire(TypedDict, total=False):
    id: str


class RepositoryWire(TypedDict, total=False):
    pullRequest: PullWire | None
    mergeQueue: NodeRefWire | None
    object: CommitWire | None
    recent: PullConnectionWire


class EnqueuePayloadWire(TypedDict, total=False):
    mergeQueueEntry: QueueEntryWire | None


class GraphqlDataWire(TypedDict, total=False):
    repository: RepositoryWire | None
    enqueuePullRequest: EnqueuePayloadWire | None


class GraphqlErrorWire(TypedDict, total=False):
    message: str


class GraphqlReplyWire(TypedDict, total=False):
    data: GraphqlDataWire | None
    errors: list[GraphqlErrorWire]


class ApiDocWire(GraphqlReplyWire, ListPageWire, PullWire):
    """One JSON object `gh` printed; the call that asked for it knows which part."""


ApiReply: TypeAlias = "ApiDocWire | list[ApiDocWire]"


class TriggersWire(TypedDict):
    """`--triggers-for-base` output."""

    base: str
    pr_workflows: list[str]
    dispatchable: list[str]


# --- Event log --------------------------------------------------------------
class QueuedJobWire(TypedDict):
    name: str
    labels: list[str]


class StuckJobWire(QueuedJobWire):
    run_id: int


class FailedCheckWire(TypedDict):
    name: str
    state: WireSpelling
    link: str | None
    workflow: str


class CodeRabbitLogWire(TypedDict, total=False):
    state: Required[WireSpelling]
    sampled_merged_prs: int
    reason: FreeText
    unresolved_threads: int


class GhdCheckWire(TypedDict, total=False):
    name: str
    url: str


class GhdDocumentWire(TypedDict, total=False):
    """`ghd pr-wait` output; logged whole, so its other fields are kept."""

    outcome: WireSpelling
    reason: FreeText
    failing_checks: list[GhdCheckWire]


class MergeFieldsWire(TypedDict, total=False):
    mergeable: str
    merge_state_status: WireSpelling


class ExitFieldsWire(MergeFieldsWire, total=False):
    """Extra fields an `EXIT` event can have beside its code and reason."""

    why: str
    stderr: str
    signal: int


class LogFieldsWire(ExitFieldsWire, total=False):
    """Every field an event of the JSONL watch log can have."""

    attempts: int
    auto_merge: bool
    cancel_on: list[str]
    check: str | FailedCheckWire
    check_name: str
    checks: CheckCounts | dict[str, int] | list[str]
    classifier: str | None
    code: int
    coderabbit: str | CodeRabbitLogWire
    consecutive: int
    deferred_until_s: int | None
    detail: str
    entry: WireSpelling | None
    first_error: str
    ghd_exit: int
    head: str
    head_sha: str
    item_id: int
    jobs: list[StuckJobWire]
    max_queued_sec: int
    mode: WireSpelling
    new: str | None
    note: str
    old: str
    outcome: WireSpelling
    pinned: str
    position: int | None
    queue_sha: str | None
    reason: FreeText
    required: bool
    result: GhdDocumentWire
    retry_after_sec: float
    run_id: int
    source: str
    state: WireSpelling
    status: WireSpelling
    timeout: int
    timeout_sec: int
    trigger: str
    wait_cap_sec: float
    waited_sec: float


class LogRecordWire(LogFieldsWire, total=False):
    """One line of the watch log."""

    v: int
    ts: str
    elapsed_sec: float
    event: str
    repo: str
    pr: int
    log_path: str
    watcher_pid: int
    watcher_host: str


class WatchLogEvent(Enum):
    CANCEL_ITEM = "cancel_item"
    OTHER = "other"


class GhSubcmd(Enum):
    API = "api"
    GRAPHQL = "graphql"
    OTHER = "other"


class RulesetRuleType(Enum):
    REQUIRED_STATUS_CHECKS = "required_status_checks"
    MERGE_QUEUE = "merge_queue"
    OTHER = "other"


class RulesetTarget(Enum):
    BRANCH = "branch"
    OTHER = "other"


class RulesetEnforcement(Enum):
    ACTIVE = "active"
    OTHER = "other"


class CodeRabbitOutcome(Enum):
    PENDING = "pending"
    SUCCESS = "success"
    COMPLETED = "completed"
    RATE_LIMITED = "rate_limited"
    SKIPPED = "skipped"
    OTHER = "other"


class CancelTrigger(Enum):
    FAIL = "fail"
    REVIEW = "review"
    TIMEOUT = "timeout"
    ALWAYS = "always"
    NEVER = "never"
    OTHER = "other"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value


class BrokerOutcome(Enum):
    UNAVAILABLE = "unavailable"
    OTHER = "other"


class QueueDropReason(Enum):
    MERGED = "merged"
    OTHER = "other"


class EnqueueRefusal(Enum):
    CAP = "cap"
    RULESETS_UNREADABLE = "rulesets-unreadable"
    OTHER = "other"


class MergeMethodKind(Enum):
    SQUASH = "squash"
    MERGE = "merge"
    REBASE = "rebase"
    OTHER = "other"


class HeadBranchAction(Enum):
    DELETE = "delete"
    KEEP = "keep"
    OTHER = "other"


class GhdOutcome(Enum):
    MERGED = "merged"
    CLOSED = "closed"
    OTHER = "other"


_TIMEOUT_DROP_RE = re.compile(r"timed out|timeout", re.IGNORECASE)
_LEGACY_STATUS_WORKFLOW = "status"


# pyrighter: edge
def parse_watch_log_event(raw: str) -> WatchLogEvent:
    return WatchLogEvent.CANCEL_ITEM if raw == "cancel_item" else WatchLogEvent.OTHER


# pyrighter: edge
def parse_gh_subcmd(raw: str) -> GhSubcmd:
    if raw == "api":
        return GhSubcmd.API
    if raw == "graphql":
        return GhSubcmd.GRAPHQL
    return GhSubcmd.OTHER


# pyrighter: edge
def parse_is_legacy_status_workflow(workflow: str | None) -> bool:
    return workflow == _LEGACY_STATUS_WORKFLOW


# pyrighter: edge
def parse_ruleset_rule_type(raw: object) -> RulesetRuleType:
    if raw == "required_status_checks":
        return RulesetRuleType.REQUIRED_STATUS_CHECKS
    if raw == "merge_queue":
        return RulesetRuleType.MERGE_QUEUE
    return RulesetRuleType.OTHER


# pyrighter: edge
def parse_ruleset_target(raw: object) -> RulesetTarget:
    return RulesetTarget.BRANCH if raw == "branch" else RulesetTarget.OTHER


# pyrighter: edge
def parse_ruleset_enforcement(raw: object) -> RulesetEnforcement:
    return RulesetEnforcement.ACTIVE if raw == "active" else RulesetEnforcement.OTHER


# pyrighter: edge
def parse_coderabbit_outcome(raw: object) -> CodeRabbitOutcome:
    text = raw.strip().lower() if isinstance(raw, str) else ""
    if text == "pending":
        return CodeRabbitOutcome.PENDING
    if text == "success":
        return CodeRabbitOutcome.SUCCESS
    if text == "completed":
        return CodeRabbitOutcome.COMPLETED
    if text == "rate_limited":
        return CodeRabbitOutcome.RATE_LIMITED
    if text == "skipped":
        return CodeRabbitOutcome.SKIPPED
    return CodeRabbitOutcome.OTHER


# pyrighter: edge
def parse_cancel_triggers(raw_items: object) -> set[CancelTrigger]:
    out: set[CancelTrigger] = set()
    if not isinstance(raw_items, (set, list, tuple, frozenset)):
        return out
    for item in raw_items:
        if item == "fail":
            out.add(CancelTrigger.FAIL)
        elif item == "review":
            out.add(CancelTrigger.REVIEW)
        elif item == "timeout":
            out.add(CancelTrigger.TIMEOUT)
        elif item == "always":
            out.add(CancelTrigger.ALWAYS)
        elif item == "never":
            out.add(CancelTrigger.NEVER)
    return out


# pyrighter: edge
def parse_broker_outcome(raw: object) -> BrokerOutcome:
    return BrokerOutcome.UNAVAILABLE if raw == "unavailable" else BrokerOutcome.OTHER


# pyrighter: edge
def parse_queue_drop_reason(raw: str | None) -> QueueDropReason:
    if isinstance(raw, str) and raw.casefold() == "merged":
        return QueueDropReason.MERGED
    return QueueDropReason.OTHER


# pyrighter: edge
def parse_enqueue_refusal(raw: str | None) -> EnqueueRefusal:
    if raw == "cap":
        return EnqueueRefusal.CAP
    if raw == "rulesets-unreadable":
        return EnqueueRefusal.RULESETS_UNREADABLE
    return EnqueueRefusal.OTHER


# pyrighter: edge
def parse_merge_methods(raw_items: object) -> set[MergeMethodKind]:
    out: set[MergeMethodKind] = set()
    if not isinstance(raw_items, (set, list, tuple, frozenset)):
        return out
    for item in raw_items:
        if item == "squash":
            out.add(MergeMethodKind.SQUASH)
        elif item == "merge":
            out.add(MergeMethodKind.MERGE)
        elif item == "rebase":
            out.add(MergeMethodKind.REBASE)
    return out


# pyrighter: edge
def parse_head_branch_action(raw: object) -> HeadBranchAction:
    if raw == "delete":
        return HeadBranchAction.DELETE
    if raw == "keep":
        return HeadBranchAction.KEEP
    return HeadBranchAction.OTHER


# pyrighter: edge
def parse_ghd_outcome(raw: object) -> GhdOutcome:
    if raw == "merged":
        return GhdOutcome.MERGED
    if raw == "closed":
        return GhdOutcome.CLOSED
    return GhdOutcome.OTHER


def parse_broker_flag(raw: str | None) -> bool:
    """`CLUD_GH_READ_BROKER`: clud sets exactly `1`; anything else is off."""
    return raw == "1"


class DaemonInfoWire(TypedDict, total=False):
    """The part of the session daemon's `daemon.json` read here."""

    dashboard_port: int
    dashboard_token: str


class WatchRequestWire(TypedDict):
    """The body of a `/gh/watch` request."""

    gh: str
    hostname: str | None
    env: list[list[str]]
    session_id: str | None
    endpoints: list[str] | None
    seen: list[str | None]
    wait_ms: int


class WatchReplyWire(TypedDict, total=False):
    digests: list[str | None]
    changed: bool
    deferred_until_s: int | None


@dataclass(frozen=True)
class DaemonAddress:
    port: int
    token: str


@dataclass(frozen=True)
class WatchReply:
    digests: list[str | None]
    changed: bool
    deferred_until: int | None


def parse_daemon_address(text: str) -> DaemonAddress | None:
    """Where the daemon listens; ValueError when `text` is not JSON."""
    info: DaemonInfoWire = json.loads(text)
    port = info.get("dashboard_port") if isinstance(info, dict) else None
    token = info.get("dashboard_token") if isinstance(info, dict) else None
    if not isinstance(port, int) or not isinstance(token, str) or not token:
        return None
    return DaemonAddress(port, token)


def parse_watch_reply(raw: bytes) -> WatchReply | None:
    reply: WatchReplyWire = json.loads(raw)
    digests = reply.get("digests") if isinstance(reply, dict) else None
    if not isinstance(digests, list):
        return None
    return WatchReply(digests, bool(reply.get("changed")), reply.get("deferred_until_s"))


def parse_graphql_repository(reply: GraphqlReplyWire | None) -> RepositoryWire:
    """`data.repository` of a GraphQL reply; empty when any level is missing."""
    data = reply.get("data") if isinstance(reply, dict) else None
    repository = data.get("repository") if isinstance(data, dict) else None
    return repository if isinstance(repository, dict) else {}


class WatchExit(IntEnum):
    GREEN = 0
    REQUIRED_FAIL = 1
    PR_CLOSED = 3
    TIMEOUT = 4
    GITHUB_UNREACHABLE = 10
    QUEUED = 11
    EJECTED = 13

class EnvKey(Enum):
    """Typed environment keys read by standalone pr_merge_watch.py (ENV-01..06)."""

    CLUD_GH_BACKEND = "CLUD_GH_BACKEND"
    CLUD_GH_READ_BROKER = "CLUD_GH_READ_BROKER"
    CLUD_GH_SHIM_TARGET = "CLUD_GH_SHIM_TARGET"
    CLUD_PR_MERGE_WATCH_DRY_RUN = "CLUD_PR_MERGE_WATCH_DRY_RUN"
    CLUD_PR_MERGE_WATCH_LEGACY = "CLUD_PR_MERGE_WATCH_LEGACY"
    CLUD_PR_MERGE_WATCH_NO_BRANCH_CLEANUP = "CLUD_PR_MERGE_WATCH_NO_BRANCH_CLEANUP"
    GH_HOST = "GH_HOST"

class GhBackend(Enum):
    GHD = "ghd"
    DEFAULT = "default"

class CheckBucket(Enum):
    PASS = "pass"
    FAIL = "fail"
    CANCEL = "cancel"
    SKIPPING = "skipping"
    SKIP = "skip"
    PENDING = "pending"

class CheckRunStatus(Enum):
    COMPLETED = "completed"
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    PENDING = "pending"
    CANCELLED = "cancelled"
    OTHER = "other"

class CheckConclusion(Enum):
    SUCCESS = "success"
    NEUTRAL = "neutral"
    SKIPPED = "skipped"
    CANCELLED = "cancelled"
    ACTION_REQUIRED = "action_required"
    STALE = "stale"
    STARTUP_FAILURE = "startup_failure"
    FAILURE = "failure"
    TIMED_OUT = "timed_out"
    OTHER = "other"

class WorkflowEvent(Enum):
    MERGE_GROUP = "merge_group"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"

class CommitStatusState(Enum):
    SUCCESS = "success"
    PENDING = "pending"
    EXPECTED = "expected"
    OTHER = "other"

def _parse_bucket(raw: str) -> CheckBucket:
    lowered = raw.lower()
    for member in CheckBucket:
        if member is not CheckBucket.PENDING and member.value == lowered:
            return member
    return CheckBucket.PENDING

def parse_check_status(item: object) -> CheckRunStatus:
    raw = item.get("status") if isinstance(item, dict) else item
    lowered = _w()._lower(raw)
    for member in CheckRunStatus:
        if member is not CheckRunStatus.OTHER and member.value == lowered:
            return member
    return CheckRunStatus.OTHER

def parse_raw_status_text(item: object) -> str:
    return _w()._lower(item.get("status")) if isinstance(item, dict) else _w()._lower(item)

def parse_conclusion(item: object) -> CheckConclusion:
    raw = item.get("conclusion") if isinstance(item, dict) else item
    lowered = _w()._lower(raw)
    for member in CheckConclusion:
        if member is not CheckConclusion.OTHER and member.value == lowered:
            return member
    return CheckConclusion.OTHER

def parse_workflow_event(item: object) -> WorkflowEvent:
    raw = item.get("event") if isinstance(item, dict) else item
    if raw == WorkflowEvent.MERGE_GROUP.value:
        return WorkflowEvent.MERGE_GROUP
    if raw == WorkflowEvent.WORKFLOW_DISPATCH.value:
        return WorkflowEvent.WORKFLOW_DISPATCH
    return WorkflowEvent.OTHER

def parse_run_head_sha(item: object) -> str:
    return str(item.get("head_sha") or "") if isinstance(item, dict) else ""

def parse_commit_status_state(raw: object) -> CommitStatusState:
    lowered = _w()._lower(raw)
    for member in CommitStatusState:
        if member is not CommitStatusState.OTHER and member.value == lowered:
            return member
    return CommitStatusState.OTHER

@dataclass(frozen=True)
class LegacyCommitStatus:
    """Typed boundary view of one GitHub legacy commit status object (DCT)."""

    status_id: int
    context: str
    state: CommitStatusState
    wire_text: str
    target_url: str | None

def parse_commit_status(raw: object) -> LegacyCommitStatus | None:
    if not isinstance(raw, dict):
        return None
    context = raw.get("context")
    if not isinstance(context, str):
        return None
    wire_text = _w()._lower(raw.get("state"))
    target_url = raw.get("target_url")
    return LegacyCommitStatus(
        status_id=_w()._as_int(raw.get("id")) or 0,
        context=context,
        state=parse_commit_status_state(wire_text),
        wire_text=wire_text,
        target_url=target_url if isinstance(target_url, str) and target_url else None,
    )

@dataclass(frozen=True)
class HeadBranchView:
    """Typed boundary view of PR head-branch cleanup metadata (DCT)."""

    head_ref_name: str
    delete_branch_on_merge: bool | None
    ref_sha: str | None

EXIT_GREEN = WatchExit.GREEN

EXIT_REQUIRED_FAIL = WatchExit.REQUIRED_FAIL

EXIT_REVIEW_ACTIVITY = 2

EXIT_PR_CLOSED = WatchExit.PR_CLOSED

EXIT_TIMEOUT = WatchExit.TIMEOUT

EXIT_APPROVAL_REQUIRED = 5

EXIT_NEVER_REPORTED = 6

EXIT_STALE = 7

EXIT_NO_CHECKS = 8

EXIT_CONFLICT = 9

EXIT_GITHUB_UNREACHABLE = WatchExit.GITHUB_UNREACHABLE

EXIT_QUEUED = WatchExit.QUEUED

EXIT_NOT_ENQUEUED = 12

EXIT_EJECTED = WatchExit.EJECTED

EXIT_UNMERGEABLE = 14

EXIT_USAGE = 64

DEFAULT_TIMEOUT_SEC = 3600

DEFAULT_NO_CHECKS_GRACE_SEC = 60

GH_CALL_TIMEOUT_SEC = 30.0

MAX_CONSECUTIVE_API_FAILURES = 3

MERGEABLE_UNKNOWN_MAX_POLLS = 6

NO_CHECKS_SETTLE_SEC = 5

SKIP_CI_MARKER = re.compile(r"\[(?:skip ci|ci skip|no ci|skip actions|actions skip)\]", re.I)

QUEUED_STATUSES = {"queued", "waiting", "pending", "requested"}

ACTIVE_RUN_STATUSES = QUEUED_STATUSES | {"in_progress"}

CANCEL_ON_CHOICES = {"fail", "review", "timeout", "closed", "always", "never"}

CANCEL_ON_DEFAULTS: set[str] = set()

CANCEL_MODE_CHOICES = {"runs", "jobs", "none"}

CODERABBIT_RECHECK_POLLS = 3

DEFAULT_CODERABBIT_WAIT_SEC = 900

CODERABBIT_ABSENT_GRACE_SEC = 180

CODERABBIT_CONFIG_FILES = (".coderabbit.yaml", ".coderabbit.yml")

CODERABBIT_STATUS_CONTEXT = "coderabbit"  # compared case-insensitively

def _utc_now() -> datetime:
    return datetime.now(UTC)

def _utc_text(value: datetime) -> str:
    return value.astimezone(UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")

def _watch_root() -> Path:
    """The per-user clud home that holds watch logs (#2042).

    Never the watched repository: an untracked `.clud/logs/` there breaks
    every tool that needs a clean working tree.
    """
    return Path.home() / ".clud"

def _repo_slug(repo: str | None) -> str:
    """`owner__repo` for the log directory; `origin` when unresolved."""
    name = repo or _w()._resolve_origin_repo() or "origin"
    return re.sub(r"[^A-Za-z0-9._-]", "_", name.replace("/", "__"))

@dataclass
class WatchLog:
    """Immediately announced JSONL event log under the per-user clud home."""

    path: Path
    display_path: str
    started_monotonic: float
    stream: TextIO
    closed: bool = False

    @classmethod
    def create(cls, pr: int, repo: str | None, *, root: Path | None = None) -> WatchLog:
        started_at = _w()._utc_now()
        started_monotonic = time.monotonic()
        millis = started_at.microsecond // 1000
        stamp = f"{started_at:%Y%m%dT%H%M%S}.{millis:03d}Z-pr-{pr}"
        log_dir = (root or _w()._watch_root()) / "logs" / "pr-merge-watch" / _repo_slug(repo)
        log_dir.mkdir(parents=True, exist_ok=True)
        path = log_dir / f"{stamp}.jsonl"
        suffix = 2
        while path.exists():
            path = log_dir / f"{stamp}-{suffix}.jsonl"
            suffix += 1
        display_path = str(path)
        stream = path.open("w", encoding="utf-8", newline="\n")
        log = cls(path, display_path, started_monotonic, stream)
        log._write(
            {
                "v": 1,
                "ts": _utc_text(started_at),
                "elapsed_sec": 0.0,
                "event": "START",
                "repo": repo or "origin",
                "pr": pr,
                "log_path": display_path,
            }
        )
        print(f"LOG {display_path}", file=sys.stderr, flush=True)
        return log

    def _write(self, record: LogRecordWire) -> None:
        self.stream.write(json.dumps(record, separators=(",", ":")) + "\n")
        self.stream.flush()

    def emit(self, event: str, **fields: Unpack[LogFieldsWire]) -> None:
        if self.closed:
            return
        record: LogRecordWire = {
            "v": 1,
            "elapsed_sec": round(max(0.0, time.monotonic() - self.started_monotonic), 2),
            "event": event,
        }
        if parse_watch_log_event(event) is WatchLogEvent.CANCEL_ITEM:
            # Which watcher cancelled what: with several watchers on one PR the
            # log must say whose cancel this was (#1332).
            record["watcher_pid"] = os.getpid()
            record["watcher_host"] = socket.gethostname()
        self._write({**record, **fields})

    def close(self) -> None:
        if self.closed:
            return
        self.stream.close()
        self.closed = True

LOG_LINE_PREFIX = re.compile(r"^(?:[^\t]*\t[^\t]*\t)?\d{4}-\d{2}-\d{2}T[\d:.]+Z\s?")

GHA_ANNOTATION = re.compile(r"^##\[(?:error|warning)\]")

GENERIC_STEP_EXIT = re.compile(r"^##\[error\]Process completed with exit code \d+\.?$")

CARGO_TEST_OUTCOME = re.compile(r"^test \S+ \.\.\. (ok|ignored)\b")

MAX_LOG_LINES = 100_000

def normalize_log(text: str) -> str:
    """Strip the runner's per-line prefix so anchored patterns mean what they say."""
    lines = text.splitlines()[:MAX_LOG_LINES]
    return "\n".join(LOG_LINE_PREFIX.sub("", line) for line in lines)

class ClassifierRule(NamedTuple):
    pattern: re.Pattern[str]
    label: str

CLASSIFIERS: list[ClassifierRule] = [
    ClassifierRule(re.compile(r"^Diff in .*?:\d+:|run `cargo fmt", re.MULTILINE), "rustfmt drift"),
    ClassifierRule(
        re.compile(r"^error: .*?clippy::|warning:.*?clippy::", re.MULTILINE), "clippy warning"
    ),
    ClassifierRule(
        re.compile(r"^error\[E\d+\]:|^error: could not compile", re.MULTILINE), "compile error"
    ),
    ClassifierRule(
        re.compile(
            r"^thread .*? panicked at"
            r"|FAILED \(\d+\)"
            r"|test result: FAILED"
            # A harness that died rather than reported: GitHub's step
            # annotation is all that survives when the process aborts.
            r"|^##\[error\]failing Rust harnesses:"
            # pytest: the summary line and the inline per-test marker. Without
            # these a timed-out pytest case matched "timed out" below and was
            # mislabelled transient.
            r"|^FAILED \S+::"
            r"|short test summary info"
            r"|^E\s+\w*(?:Error|Exception|AssertionError)",
            re.MULTILINE,
        ),
        "test failure",
    ),
    ClassifierRule(
        re.compile(r"^ruff (check|format).*?(failed|error)", re.MULTILINE | re.IGNORECASE),
        "ruff violation",
    ),
    ClassifierRule(
        re.compile(
            r"timed out|connection refused|temporary failure|EAI_AGAIN|503 Service",
            re.MULTILINE | re.IGNORECASE,
        ),
        "network/transient",
    ),
]

@dataclass
class GhResult:
    """Outcome of one gh CLI call."""

    exit_code: int
    stdout: str
    stderr: str

    @property
    def ok(self) -> bool:
        return self.exit_code == 0

class PRState(Enum):
    OPEN = "OPEN"
    MERGED = "MERGED"
    CLOSED = "CLOSED"
    UNKNOWN = "UNKNOWN"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: object) -> PRState:
        raw = str(value or "").upper()
        for member in cls:
            if member.value == raw:
                return member
        return cls.UNKNOWN

class MergeState(Enum):
    CLEAN = "CLEAN"
    DIRTY = "DIRTY"
    BEHIND = "BEHIND"
    BLOCKED = "BLOCKED"
    UNSTABLE = "UNSTABLE"
    HAS_HOOKS = "HAS_HOOKS"
    DRAFT = "DRAFT"
    UNKNOWN = "UNKNOWN"

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: object) -> MergeState:
        raw = str(value or "").upper()
        for member in cls:
            if member.value == raw:
                return member
        return cls.UNKNOWN

class CheckRowState(Enum):
    SUCCESS = "SUCCESS"
    FAILURE = "FAILURE"
    PENDING = "PENDING"
    IN_PROGRESS = "IN_PROGRESS"
    CANCELLED = "CANCELLED"
    SKIPPED = "SKIPPED"
    NEUTRAL = "NEUTRAL"
    TIMED_OUT = "TIMED_OUT"
    ACTION_REQUIRED = "ACTION_REQUIRED"
    STALE = "STALE"
    STARTUP_FAILURE = "STARTUP_FAILURE"
    QUEUED = "QUEUED"
    WAITING = "WAITING"
    REQUESTED = "REQUESTED"
    ERROR = "ERROR"
    EXPECTED = "EXPECTED"
    UNKNOWN = "UNKNOWN"
    EMPTY = ""

    # stringly: edge
    def to_wire(self) -> str:
        return self.value

    # stringly: edge
    @classmethod
    def from_wire(cls, value: object) -> CheckRowState:
        raw = str(value or "").upper()
        for member in cls:
            if member.value == raw:
                return member
        return cls.UNKNOWN

class Mergeability(Enum):
    MERGEABLE = "MERGEABLE"
    CONFLICTING = "CONFLICTING"
    UNKNOWN = "UNKNOWN"
    OTHER = "other"


def parse_mergeability(raw: str | None) -> Mergeability:
    for member in Mergeability:
        if member.value == raw:
            return member
    return Mergeability.OTHER


class NoChecksReason(Enum):
    """Why an empty check rollup will stay empty."""

    NO_WORKFLOWS = "no_workflows"
    NO_TRIGGER_FOR_BASE = "no_trigger_for_base"
    SKIP_CI_MARKER = "skip_ci_marker"
    EMPTY_AFTER_GRACE = "empty_after_grace"

    def to_wire(self) -> str:
        return self.value


class JudgmentState(Enum):
    PASS = "pass"
    FAIL = "fail"
    PENDING = "pending"
    APPROVAL_REQUIRED = "approval_required"
    STALE = "stale"
    SUPERSEDED = "superseded"

class RunStatus(Enum):
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    COMPLETED = "completed"
    WAITING = "waiting"
    REQUESTED = "requested"
    PENDING = "pending"
    NONE = ""

    # stringly: edge
    @classmethod
    def from_wire(cls, value: object) -> RunStatus:
        raw = str(value or "").lower()
        for member in cls:
            if member.value == raw:
                return member
        return cls.NONE

class VerdictState(Enum):
    PENDING = "pending"
    PASS = "pass"
    FAIL = "fail"
    APPROVAL_REQUIRED = "approval_required"
    NEVER_REPORTED = "never_reported"
    STALE = "stale"

@dataclass
class CheckRow:
    name: str
    bucket: str  # pass | fail | pending | skipping
    state: CheckRowState
    link: str | None = None
    job_id: str | None = None  # populated lazily for failing checks

class CheckCounts(dict[str, int]):
    """Check counts by bucket (total, pending, failed, succeeded, skipped)."""

class RunIdMap(dict[str, int]):
    """Workflow key -> newest failing run id."""

def check_counts(checks: list[CheckRow]) -> CheckCounts:
    counts = CheckCounts(
        {"total": len(checks), "pending": 0, "failed": 0, "succeeded": 0, "skipped": 0}
    )
    for check in checks:
        bucket = _parse_bucket(check.bucket)
        if bucket is CheckBucket.PASS:
            counts["succeeded"] += 1
        elif bucket in (CheckBucket.FAIL, CheckBucket.CANCEL):
            counts["failed"] += 1
        elif bucket in (CheckBucket.SKIPPING, CheckBucket.SKIP):
            counts["skipped"] += 1
        else:
            counts["pending"] += 1
    return counts

class _UsageParser(argparse.ArgumentParser):
    """argparse, but a usage error exits 64, not 2 (2 is "review activity")."""

    def error(self, message: str) -> NoReturn:
        self.print_usage(sys.stderr)
        self.exit(EXIT_USAGE, f"{self.prog}: error: {message}\n")

def parse_args(argv: list[str]) -> argparse.Namespace:
    p = _UsageParser(
        prog="pr_merge_watch",
        description="Fail-fast PR-check waiter for clud (issue #408).",
        formatter_class=argparse.RawDescriptionHelpFormatter,
        epilog=(
            "exit codes: 0 green (after CodeRabbit finishes the head commit, when active), "
            "1 required check failed, 2 review activity, "
            "3 PR closed, 4 timeout (never cancels), 5 approval required, 6 required check never "
            "reported, 7 stale (re-run needed), 8 no checks will ever report, "
            "9 merge conflict, 10 GitHub unreachable, 11 queued too long, "
            "12 auto-merge withdrawn before queueing, 13 ejected from the merge queue, "
            "64 usage error (fix the command; not a verdict), "
            "124 clud watchdog stopped the watch (retry), 130/143 killed\n\n"
            "supersession rule (#1330): checks on the PR's current head commit are "
            "grouped by (workflow file, check name) and ordered by check-run id. A "
            "cancelled check is replaced by any newer check, even a queued one; a "
            "completed result only by a newer check that actually ran (not skipped). "
            "A cancelled check (or a failure in a cancelled run) with no newer check, "
            "no newer run of its workflow and no live sibling run fails; runs are "
            "ordered by created_at, never by run id. success, neutral and skipped "
            "pass. A cancellation-derived failure is acted on only after re-reading "
            "the head; on failure only the failing run and older runs of its "
            "workflow are cancelled."
        ),
    )
    p.add_argument(
        "--triggers-for-base",
        metavar="BRANCH",
        default=None,
        help="print JSON {pr_workflows, dispatchable} for a PR into BRANCH, read "
        "from the default branch's workflows on --repo, and exit (#1893)",
    )
    p.add_argument(
        "pr",
        nargs="?",
        default=None,
        help="PR to watch: a number, a branch, or a PR URL (default: the current "
        "branch's PR). Anything but a URL resolves on --repo",
    )
    p.add_argument(
        "--repo",
        help="owner/name (default: the repo of `git remote get-url origin`, so a fork "
        "watches its own PR, not the parent's; gh's default repo only when origin is "
        "not a github.com URL). Every gh call carries it explicitly",
    )
    p.add_argument(
        "--interval",
        type=int,
        default=20,
        help="seconds between polls (default 20)",
    )
    p.add_argument("--legacy", action="store_true", help="use clud's bundled PR watcher")
    p.add_argument(
        "--timeout",
        type=int,
        default=_w()._env_int("CLUD_PR_MERGE_WATCH_TIMEOUT", DEFAULT_TIMEOUT_SEC),
        help="overall wait cap in seconds (default $CLUD_PR_MERGE_WATCH_TIMEOUT, else "
        "3600); the tool runner accepts at most 86400 seconds",
    )
    merge_mode = p.add_mutually_exclusive_group()
    merge_mode.add_argument(
        "--until",
        choices=["merged"],
        default=None,
        help="wait for the PR to merge, reporting queue changes (#2141)",
    )
    merge_mode.add_argument(
        "--no-merge-wait",
        dest="merge_wait",
        action="store_false",
        help="stop at green on the PR's own checks; do not follow a merge queue or "
        "auto-merge to the merge itself (#2035)",
    )
    p.add_argument(
        "--enqueue-when-ready",
        action="store_true",
        help="submit the PR to the merge queue (enqueuePullRequest, never jump) once it is "
        "CLEAN, non-draft and every required check is green; re-enqueue a dropped entry at "
        "most --max-enqueues times. Default off: the watch only observes",
    )
    p.add_argument(
        "--land-when-ready",
        action="store_true",
        help="land the PR on either repo shape (implies --until merged): detect the base "
        "branch's strategy from its rulesets (merge_queue rule -> enqueue like "
        "--enqueue-when-ready; none -> merge directly, pinned to the validated head). "
        "Unreadable rulesets refuse; auto-merge is never relied on",
    )
    p.add_argument(
        "--merge-method",
        choices=["squash", "merge", "rebase"],
        default=None,
        help="direct strategy only: force this method (refused if the repo disallows it); "
        "default squash when allowed, else the only allowed method, else history convention",
    )
    p.add_argument(
        "--keep-branch",
        action="store_true",
        help="after a merge, leave the head branch on GitHub (default: delete it when the "
        "repo's delete_branch_on_merge is off and it still points at the merged head; a "
        "keep-branch label on the PR does the same)",
    )
    p.add_argument(
        "--max-enqueues",
        type=int,
        default=3,
        help="cap on enqueuePullRequest calls per watch with --enqueue-when-ready (default 3)",
    )
    p.add_argument(
        "--no-checks-grace",
        type=int,
        default=_w()._env_int("CLUD_PR_MERGE_WATCH_NO_CHECKS_GRACE", _w().DEFAULT_NO_CHECKS_GRACE_SEC),
        help="seconds an empty rollup is waited for before exiting 8 NO_CHECKS "
        "(default $CLUD_PR_MERGE_WATCH_NO_CHECKS_GRACE, else 60)",
    )
    p.add_argument(
        "--max-queued",
        type=int,
        default=None,
        help="exit 11 when a run has waited this many seconds for a runner (default: off)",
    )
    p.add_argument(
        "--no-broker-wait",
        dest="broker_wait",
        action="store_false",
        help="in a clud session with the gh read broker, poll at --interval instead of "
        "waiting on the broker for a change between polls (#1743)",
    )
    p.add_argument(
        "--coderabbit-wait",
        type=int,
        default=DEFAULT_CODERABBIT_WAIT_SEC,
        help="once CI is green, seconds to wait for a pending CodeRabbit review of the "
        f"head commit (default {DEFAULT_CODERABBIT_WAIT_SEC}; 0 never waits; measured from "
        "the pending status's created_at, so re-watches share it; a --timeout reached "
        "first exits 4). A repo whose .coderabbit.yaml disables auto review, or where "
        "CodeRabbit is not active, never waits. The wait never fails or cancels",
    )
    p.add_argument(
        "--require",
        default=None,
        help="regex of check names to treat as required; overrides branch protection. "
        "Use --require '.*' to wait for all reported checks, including advisory lanes. "
        "Without this option, use branch-required checks (all reported checks when "
        "protection is absent or inaccessible)",
    )
    # Cancellation control (#3008: opt-in only)
    p.add_argument(
        "--cancel-on",
        default=",".join(sorted(_w().CANCEL_ON_DEFAULTS)) or "never",
        help="comma-separated subset of "
        f"{sorted(CANCEL_ON_CHOICES)} (default: never; cancellation is opt-in)",
    )
    p.add_argument(
        "--cancel-on-failure",
        action="store_true",
        help="opt in to cancelling the failing run and older runs of its workflow on failure "
        "(shortcut for --cancel-on=fail)",
    )
    p.add_argument(
        "--cancel-mode",
        default="runs",
        choices=sorted(CANCEL_MODE_CHOICES),
        help="granularity of cancellation (default: runs)",
    )
    p.add_argument(
        "--cancel-timeout",
        type=int,
        default=30,
        help="seconds to wait for cancellations to settle (default 30)",
    )
    p.add_argument("--no-cancel", action="store_true", help="shortcut for --cancel-on=never")
    p.add_argument(
        "--require-cancel",
        action="store_true",
        help="mark cancellation API errors as required in the event log",
    )
    p.add_argument(
        "--dry-run-cancel",
        action="store_true",
        help="list workflow runs that would be cancelled without POSTing",
    )
    p.add_argument(
        "--ignore-permission-errors",
        dest="ignore_perm",
        action="store_true",
        default=True,
        help="warn + continue on cancel 403s (default; --no-ignore-permission-errors flips)",
    )
    p.add_argument("--no-ignore-permission-errors", dest="ignore_perm", action="store_false")
    p.add_argument(
        "--quiet",
        action="store_true",
        help="suppress per-poll progress lines; print only the final verdict (#2368)",
    )
    p.add_argument(
        "--no-retry", action="store_true", help="disable backoff/retry on cancel API calls"
    )
    # #1839: the tool runner forwards a `--` placed after the PR number as
    # data (`1835 -- --no-cancel`), and argparse then reads every later flag as a
    # positional and exits 64 -- in the background, silently wasting a CI
    # wait. This tool takes no passthrough, so a literal `--` is only ever
    # that forwarding separator.
    ns = p.parse_args([arg for arg in argv if arg != "--"])
    command_cap = _w()._env_int("CLUD_TOOL_COMMAND_TIMEOUT_SECS", 0)
    if command_cap > 0:
        ns.timeout = min(ns.timeout, max(1, command_cap - 60))
    return ns

def _resolve_cancel_options(ns: argparse.Namespace) -> CancelOptions:
    raw = "never" if ns.no_cancel else ns.cancel_on
    parts = {p.strip() for p in raw.split(",") if p.strip()}
    invalid = parts - CANCEL_ON_CHOICES
    if invalid:
        raise SystemExit(
            f"--cancel-on: invalid values {sorted(invalid)}; "
            f"choices are {sorted(CANCEL_ON_CHOICES)}"
        )
    parsed_parts = parse_cancel_triggers(parts)
    if CancelTrigger.NEVER in parsed_parts:
        parts = set()
    elif CancelTrigger.ALWAYS in parsed_parts:
        parts = CANCEL_ON_CHOICES - {"never", "always"}
        parts.add("always")
    if not ns.no_cancel and getattr(ns, "cancel_on_failure", False):
        parts.add("fail")
    return _w().CancelOptions(
        on=parts,
        mode=_w().CancelMode.NONE
        if (ns.no_cancel or not parts)
        else _w().CancelMode.from_wire(ns.cancel_mode),
        timeout=ns.cancel_timeout,
        require=ns.require_cancel,
        dry_run=ns.dry_run_cancel,
        ignore_permission_errors=ns.ignore_perm,
        no_retry=ns.no_retry,
    )

# pyrighter: edge
def _print_triggers(repo: str | None, base: str) -> int:
    repo = repo or _w()._resolve_origin_repo()
    if not repo:
        print("UNRESOLVED  --triggers-for-base needs --repo OWNER/NAME", file=sys.stderr)
        return EXIT_USAGE
    default = _w().gh_json("api", f"repos/{repo}")
    ref = default.get("default_branch") if isinstance(default, dict) else None
    texts = _w().fetch_workflow_texts(repo, str(ref or "HEAD"))
    if texts is None:
        print(f"UNREACHABLE  could not read {repo} workflows", file=sys.stderr)
        return EXIT_GITHUB_UNREACHABLE
    triggers = _w().triggers_for_base(texts, base)
    report: TriggersWire = {
        "base": base,
        "pr_workflows": triggers["pr_workflows"],
        "dispatchable": triggers["dispatchable"],
    }
    print(json.dumps(report))
    return EXIT_GREEN
