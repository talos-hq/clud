#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""GitHub documents as pr_merge_watch.py reads them, and the records they decode to.

Every `parse_*` function here turns one JSON document into a frozen record;
the watcher, the merge and the cancel logic read only those records.
"""

from __future__ import annotations

import json
from dataclasses import dataclass
from enum import Enum
from typing import TYPE_CHECKING, Any, Required, TypeAlias, TypedDict

if TYPE_CHECKING:
    from pr_merge_watch_models import (
        CheckConclusion, CheckRow, CheckRowState, CommitStatusState, FreeText,
        LegacyCommitStatus, MergeMethodKind, MergeState, Mergeability, PRState,
        RulesetEnforcement, RulesetRuleType, RulesetTarget, RunStatus, WireSpelling,
        WorkflowEvent, _as_int, _lower, _parse_iso, parse_commit_status,
        parse_commit_status_state, parse_conclusion, parse_merge_state, parse_mergeability,
        parse_ruleset_enforcement, parse_ruleset_rule_type, parse_ruleset_target,
        parse_workflow_event,
    )

_HOST: Any = None


def bind_host(mod: Any) -> None:
    global _HOST
    _HOST = mod


def _w() -> Any:
    return _HOST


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
    node: PullWire | None
    enqueuePullRequest: EnqueuePayloadWire | None


class GraphqlErrorWire(TypedDict, total=False):
    message: str


class GraphqlReplyWire(TypedDict, total=False):
    data: GraphqlDataWire | None
    errors: list[GraphqlErrorWire]


class ApiDocWire(GraphqlReplyWire, ListPageWire, PullWire):
    """One JSON object `gh` printed; the call that asked for it knows which part."""


ApiReply: TypeAlias = "ApiDocWire | list[ApiDocWire]"


class RepoWire(TypedDict, total=False):
    default_branch: str | None
    delete_branch_on_merge: bool | None
    allow_squash_merge: bool
    allow_merge_commit: bool
    allow_rebase_merge: bool


# --- Actions records --------------------------------------------------------
class StartEvidence(Enum):
    """What a job's record says about whether it ever started."""

    NEVER_STARTED = "never_started"
    STARTED = "started"
    NOT_RECORDED = "not_recorded"


@dataclass(frozen=True)
class Check:
    """One check run or Actions job."""

    check_id: int | None
    name: str | None
    head_sha: str | None
    status: RunStatus
    status_text: str
    conclusion: CheckConclusion
    conclusion_text: str
    html_url: str | None
    # `details_url`, else `html_url`: it names the owning run and job.
    link: str | None
    suite_id: int | None
    app_slug: str
    labels: tuple[str, ...]
    completed_at: float | None
    start: StartEvidence


@dataclass(frozen=True)
class WorkflowRun:
    run_id: int
    name: str | None
    # The workflow's file path (or id), never its display `name:`.
    workflow_key: str
    suite_id: int | None
    head_sha: str
    head_branch: str | None
    event: WorkflowEvent
    event_text: str
    status: RunStatus
    conclusion: CheckConclusion
    conclusion_text: str
    created_at: float | None
    started_at: float | None
    run_number: int
    attempt: int | None
    html_url: str | None


@dataclass(frozen=True)
class RunAttemptState:
    status: RunStatus
    attempt: int | None


class JobsReadProblem(Enum):
    FETCH_FAILED = "fetch_failed"
    MALFORMED_PAYLOAD = "malformed_payload"

    def to_wire(self) -> str:
        return self.value


@dataclass(frozen=True)
class JobsRead:
    jobs: list[Check]
    problem: JobsReadProblem | None = None


def _parse_text(raw: object) -> str | None:
    return raw if isinstance(raw, str) and raw else None


def _parse_step(step: StepWire | None) -> StartEvidence:
    if not isinstance(step, dict):
        return StartEvidence.NOT_RECORDED
    status = _lower(step.get("status"))
    began = step.get("conclusion") or step.get("started_at") or step.get("startedAt")
    if (status and RunStatus.from_wire(status) is not RunStatus.QUEUED) or began:
        return StartEvidence.STARTED
    return StartEvidence.NEVER_STARTED


def parse_start_evidence(item: CheckItemWire) -> StartEvidence:
    if "steps" in item:
        steps = item.get("steps")
        never = steps is None or (
            isinstance(steps, list)
            and not any(_parse_step(step) is StartEvidence.STARTED for step in steps)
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


def parse_check(item: CheckItemWire) -> Check:
    name = item.get("name")
    return Check(
        check_id=_as_int(item.get("id")),
        name=name if isinstance(name, str) else None,
        head_sha=item.get("head_sha"),
        status=RunStatus.from_wire(item.get("status")),
        status_text=_lower(item.get("status")),
        conclusion=parse_conclusion(item.get("conclusion")),
        conclusion_text=_lower(item.get("conclusion")),
        html_url=_parse_text(item.get("html_url")),
        link=_parse_text(item.get("details_url") or item.get("html_url")),
        suite_id=_as_int((item.get("check_suite") or {}).get("id")),
        app_slug=(item.get("app") or {}).get("slug") or "unknown",
        labels=tuple(item.get("labels") or []),
        completed_at=_parse_iso(item.get("completed_at")),
        start=parse_start_evidence(item),
    )


def parse_checks(items: list[CheckItemWire] | None) -> list[Check]:
    return [parse_check(item) for item in items or [] if isinstance(item, dict)]


def parse_jobs_reply(reply: ListPageWire | None) -> JobsRead:
    if not isinstance(reply, dict):
        return JobsRead([], JobsReadProblem.FETCH_FAILED)
    jobs = reply.get("jobs", [])
    if not isinstance(jobs, list):
        return JobsRead([], JobsReadProblem.MALFORMED_PAYLOAD)
    return JobsRead(parse_checks(jobs))


def parse_workflow_key(run: WorkflowRunWire) -> str:
    path = run.get("path")
    if isinstance(path, str) and path:
        return path.split("@", 1)[0]
    workflow_id = _as_int(run.get("workflow_id"))
    return f"workflow:{workflow_id}" if workflow_id is not None else f"run:{run.get('id')}"


def parse_workflow_run(run: WorkflowRunWire | None) -> WorkflowRun | None:
    """None for a record without the id every other field hangs on."""
    run_id = _as_int(run.get("id")) if isinstance(run, dict) else None
    if not isinstance(run, dict) or run_id is None:
        return None
    return WorkflowRun(
        run_id=run_id,
        name=_parse_text(run.get("name")),
        workflow_key=parse_workflow_key(run),
        suite_id=_as_int(run.get("check_suite_id")),
        head_sha=str(run.get("head_sha") or ""),
        head_branch=run.get("head_branch"),
        event=parse_workflow_event(run.get("event")),
        event_text=str(run.get("event")),
        status=RunStatus.from_wire(run.get("status")),
        conclusion=parse_conclusion(run.get("conclusion")),
        conclusion_text=_lower(run.get("conclusion")),
        created_at=_parse_iso(run.get("created_at")),
        started_at=_parse_iso(run.get("run_started_at")),
        run_number=_as_int(run.get("run_number")) or 0,
        attempt=_as_int(run.get("run_attempt")),
        html_url=_parse_text(run.get("html_url")),
    )


def parse_workflow_runs(items: list[WorkflowRunWire] | None) -> list[WorkflowRun]:
    return [run for item in items or [] if (run := parse_workflow_run(item)) is not None]


def parse_runs_reply(reply: ListPageWire | None) -> list[WorkflowRun]:
    runs = reply.get("workflow_runs") if isinstance(reply, dict) else None
    return parse_workflow_runs(runs if isinstance(runs, list) else None)


def parse_run_attempt_state(run: WorkflowRunWire | None) -> RunAttemptState | None:
    if not isinstance(run, dict):
        return None
    return RunAttemptState(
        RunStatus.from_wire(run.get("status")), _as_int(run.get("run_attempt"))
    )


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


def parse_run_view(run: WorkflowRunWire, jobs: list[CheckItemWire]) -> RunViewWire:
    """REST run and jobs in the shape `gh run view --json` prints."""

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
                "steps": [step(raw) for raw in job.get("steps") or [] if isinstance(raw, dict)],
            }
            for job in jobs
            if isinstance(job, dict)
        ],
    }


def parse_commit_statuses(
    items: list[CommitStatusWire] | None,
) -> list[LegacyCommitStatus] | None:
    """A commit's statuses; None when the reply is not a list."""
    if not isinstance(items, list):
        return None
    return [status for item in items if (status := parse_commit_status(item)) is not None]


# --- Repository records -----------------------------------------------------
class ListedName(TypedDict, total=False):
    name: str


class FileContentWire(TypedDict, total=False):
    content: str


class CommitMessageWire(TypedDict, total=False):
    message: str


class CommitReplyWire(TypedDict, total=False):
    commit: CommitMessageWire | None
    parents: list[NodeRefWire] | None


class GitObjectWire(TypedDict, total=False):
    sha: str


class GitRefWire(TypedDict, total=False):
    object: GitObjectWire | None


class MergeReplyWire(TypedDict, total=False):
    merged: bool
    sha: str


class RepoViewWire(TypedDict, total=False):
    nameWithOwner: str | None


# The merge methods in the order a refusal lists them.
_METHOD_FLAGS = {
    MergeMethodKind.SQUASH: "allow_squash_merge",
    MergeMethodKind.MERGE: "allow_merge_commit",
    MergeMethodKind.REBASE: "allow_rebase_merge",
}


@dataclass(frozen=True)
class RepoInfo:
    default_branch: str = ""
    delete_branch_on_merge: bool | None = None
    allowed_methods: tuple[MergeMethodKind, ...] = ()


def parse_repo_info(repo: RepoWire | None) -> RepoInfo | None:
    if not isinstance(repo, dict):
        return None
    setting = repo.get("delete_branch_on_merge")
    return RepoInfo(
        default_branch=str(repo.get("default_branch") or ""),
        delete_branch_on_merge=setting if isinstance(setting, bool) else None,
        allowed_methods=tuple(m for m, flag in _METHOD_FLAGS.items() if repo.get(flag)),
    )


def parse_workflow_file_names(stdout: str) -> list[str] | None:
    """The YAML files in a `.github/workflows` listing; None when unreadable."""
    try:
        entries: list[ListedName] = json.loads(stdout)
    except json.JSONDecodeError:
        return None
    if not isinstance(entries, list):
        return None
    names = [str(entry.get("name", "")) for entry in entries if isinstance(entry, dict)]
    return [name for name in names if name.endswith((".yml", ".yaml"))]


def parse_file_content(reply: FileContentWire | None) -> str | None:
    """The base64 `content` of a file read through the contents API."""
    content = reply.get("content") if isinstance(reply, dict) else None
    return content if isinstance(content, str) else None


def parse_commit_message(reply: CommitReplyWire | None) -> str | None:
    if not isinstance(reply, dict):
        return None
    message = (reply.get("commit") or {}).get("message")
    return message if isinstance(message, str) else None


def parse_parent_counts(commits: list[CommitReplyWire] | None) -> list[int]:
    if not isinstance(commits, list):
        return []
    return [len(commit.get("parents") or []) for commit in commits if isinstance(commit, dict)]


def parse_ref_sha(reply: GitRefWire | None) -> str | None:
    sha = (reply.get("object") or {}).get("sha") if isinstance(reply, dict) else None
    return sha if isinstance(sha, str) else None


def parse_merge_sha(reply: MergeReplyWire | None) -> str | None:
    """The merge commit, when GitHub says it merged."""
    if not isinstance(reply, dict) or not reply.get("merged"):
        return None
    sha = reply.get("sha")
    return sha if isinstance(sha, str) else None


def parse_name_with_owner(stdout: str) -> str | None:
    """`gh repo view --json nameWithOwner`; None when it is not JSON."""
    try:
        reply: RepoViewWire = json.loads(stdout)
    except json.JSONDecodeError:
        return None
    return reply.get("nameWithOwner")


# --- Rulesets ---------------------------------------------------------------
class RefNameWire(TypedDict, total=False):
    include: list[str]
    exclude: list[str]


class RulesetConditionsWire(TypedDict, total=False):
    ref_name: RefNameWire | None


class RequiredContextWire(TypedDict, total=False):
    context: str


class RuleParametersWire(TypedDict, total=False):
    required_status_checks: list[RequiredContextWire]


class RulesetRuleWire(TypedDict, total=False):
    type: str
    parameters: RuleParametersWire | None


class RulesetWire(TypedDict, total=False):
    id: int
    name: str | None
    target: str
    enforcement: str
    conditions: RulesetConditionsWire | None
    rules: list[RulesetRuleWire]


@dataclass(frozen=True)
class RefPatterns:
    include: tuple[str, ...]
    exclude: tuple[str, ...]


@dataclass(frozen=True)
class Ruleset:
    ruleset_id: int
    name: str
    target: RulesetTarget
    enforcement: RulesetEnforcement
    refs: RefPatterns | None  # None: no ref condition, so every branch
    has_merge_queue: bool


def _parse_patterns(raw: object) -> tuple[str, ...]:
    return tuple(str(pattern) for pattern in raw) if isinstance(raw, list) else ()


def parse_ruleset(reply: RulesetWire | None) -> Ruleset | None:
    rules = reply.get("rules") if isinstance(reply, dict) else None
    if not isinstance(reply, dict) or not isinstance(rules, list):
        return None
    ref = (reply.get("conditions") or {}).get("ref_name") or None
    return Ruleset(
        ruleset_id=reply.get("id") or 0,
        name=reply.get("name") or "?",
        target=parse_ruleset_target(reply.get("target", "branch")),
        enforcement=parse_ruleset_enforcement(reply.get("enforcement")),
        refs=None
        if ref is None
        else RefPatterns(_parse_patterns(ref.get("include")), _parse_patterns(ref.get("exclude"))),
        has_merge_queue=any(
            isinstance(rule, dict)
            and parse_ruleset_rule_type(rule.get("type")) is RulesetRuleType.MERGE_QUEUE
            for rule in rules
        ),
    )


def parse_ruleset_ids(listed: list[RulesetWire] | None) -> list[int] | None:
    """Every listed ruleset's id; None when the list or one entry is unreadable."""
    if not isinstance(listed, list):
        return None
    ids: list[int] = []
    for item in listed:
        ruleset_id = item.get("id") if isinstance(item, dict) else None
        if ruleset_id is None:
            return None
        ids.append(ruleset_id)
    return ids


def _parse_rule_contexts(rule: RulesetRuleWire | None) -> list[str]:
    """Required status check contexts of one branch-ruleset rule."""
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
        context
        for entry in checks
        if isinstance(entry, dict) and isinstance(context := entry.get("context"), str) and context
    ]


def parse_ruleset_required_checks(rules: list[RulesetRuleWire] | None) -> set[str] | None:
    """Required check contexts from `GET /repos/{repo}/rules/branches/{base}`."""
    if not isinstance(rules, list):
        return None
    return {context for rule in rules for context in _parse_rule_contexts(rule)}


class ClassicProtectionWire(TypedDict, total=False):
    contexts: list[str]
    checks: list[RequiredContextWire]


def parse_classic_required_checks(data: ClassicProtectionWire | None) -> set[str] | None:
    """Required check contexts from classic branch protection."""
    if not isinstance(data, dict):
        return None
    contexts = data.get("contexts")
    required = {str(context) for context in contexts} if isinstance(contexts, list) else set()
    checks = data.get("checks")
    if isinstance(checks, list):
        required.update(
            context
            for check in checks
            if isinstance(check, dict) and isinstance(context := check.get("context"), str)
        )
    return required


# --- Pull request records ---------------------------------------------------
@dataclass
class PRSnapshot:
    """One sample of the PR's gateable state."""

    number: int
    state: PRState
    mergeable: str  # MERGEABLE | CONFLICTING | UNKNOWN
    head_sha: str
    base_ref: str
    head_ref: str = ""
    merge_state: MergeState = MergeState.UNKNOWN
    # In a merge queue or set to auto-merge (#2035): GitHub, not the caller,
    # will merge it, so green is followed to the merge itself.
    merge_pending: bool = False

    @classmethod
    def fetch(cls, pr: int, repo: str | None) -> PRSnapshot | None:
        args = ["pr", "view", str(pr)]
        if repo:
            args += ["--repo", repo]
        args += [
            "--json",
            "number,state,mergeable,headRefOid,baseRefName,headRefName,mergeStateStatus",
        ]
        return parse_pr_snapshot(_w().gh_json(*args), pr)


def parse_pr_snapshot(pull: PullWire | None, number: int) -> PRSnapshot | None:
    if not isinstance(pull, dict):
        return None
    return PRSnapshot(
        number=int(pull.get("number", number)),
        state=PRState.from_wire(pull.get("state", "UNKNOWN")),
        mergeable=str(pull.get("mergeable", "UNKNOWN")),
        head_sha=str(pull.get("headRefOid", "")),
        base_ref=str(pull.get("baseRefName", "main")),
        head_ref=str(pull.get("headRefName") or ""),
        merge_state=MergeState.from_wire(pull.get("mergeStateStatus") or "UNKNOWN"),
        merge_pending=bool(pull.get("mergeQueueEntry") or pull.get("autoMergeRequest")),
    )


@dataclass(frozen=True)
class MergedPull:
    """What decides the fate of a merged PR's head branch."""

    head_ref: str
    head_sha: str | None
    labels: frozenset[str]
    cross_repository: bool


def parse_merged_pull(pull: PullWire | None) -> MergedPull | None:
    if not isinstance(pull, dict):
        return None
    return MergedPull(
        head_ref=str(pull.get("headRefName") or ""),
        head_sha=pull.get("headRefOid"),
        labels=frozenset(
            name for label in pull.get("labels") or [] if (name := (label or {}).get("name"))
        ),
        cross_repository=bool(pull.get("isCrossRepository")),
    )


def parse_merged_at(pull: PullWire | None) -> str | None:
    return pull.get("mergedAt") if isinstance(pull, dict) else None


def parse_pull_numbers(pulls: list[PullWire] | None) -> list[int]:
    if not isinstance(pulls, list):
        return []
    return [
        number
        for pull in pulls
        if isinstance(pull, dict) and (number := _as_int(pull.get("number"))) is not None
    ]


def parse_graphql_repository(reply: GraphqlReplyWire | None) -> RepositoryWire:
    """`data.repository` of a GraphQL reply; empty when any level is missing."""
    data = reply.get("data") if isinstance(reply, dict) else None
    repository = data.get("repository") if isinstance(data, dict) else None
    return repository if isinstance(repository, dict) else {}


def parse_has_merge_queue(reply: GraphqlReplyWire | None) -> bool | None:
    """Whether the probed branch has a merge queue; None if the reply does not say (#3711)."""
    if not isinstance(reply, dict) or reply.get("errors"):
        return None
    repository = parse_graphql_repository(reply)
    if "mergeQueue" not in repository:
        return None
    return repository["mergeQueue"] is not None


def parse_enqueue_position(reply: GraphqlReplyWire | None) -> int | None:
    data = reply.get("data") if isinstance(reply, dict) else None
    payload = data.get("enqueuePullRequest") if isinstance(data, dict) else None
    entry = payload.get("mergeQueueEntry") if isinstance(payload, dict) else None
    return entry.get("position") if isinstance(entry, dict) else None


# --- Readiness --------------------------------------------------------------
class RollupKind(Enum):
    CHECK_RUN = "CheckRun"
    STATUS_CONTEXT = "StatusContext"
    OTHER = "other"


class RequiredCheckState(Enum):
    GREEN = "green"
    PENDING = "pending"
    FAILING = "failing"


@dataclass(frozen=True)
class RequiredCheck:
    kind: RollupKind
    name: str | None
    state: RequiredCheckState
    wire_text: str | None  # GitHub's word for the state, for the report


@dataclass(frozen=True)
class ReadyPull:
    """One READY_QUERY response."""

    pr_id: str
    state: PRState
    state_text: str | None
    draft: bool
    mergeability: Mergeability
    merge_state: MergeState
    merge_state_text: str | None
    head_sha: str
    base_ref: str
    queued: bool
    queued_position: int | None
    commit_sha: str | None
    required: tuple[RequiredCheck, ...]
    checks_truncated: bool


def _parse_required_check(node: RollupNodeWire) -> RequiredCheck:
    if node.get("context") is not None:
        state = node.get("state")
        if state == "SUCCESS":
            required = RequiredCheckState.GREEN
        elif state in {"PENDING", "EXPECTED"}:
            required = RequiredCheckState.PENDING
        else:
            required = RequiredCheckState.FAILING
        return RequiredCheck(RollupKind.STATUS_CONTEXT, node.get("context"), required, state)
    status, conclusion = node.get("status"), node.get("conclusion")
    name = node.get("name")
    if status != "COMPLETED":
        return RequiredCheck(RollupKind.CHECK_RUN, name, RequiredCheckState.PENDING, status)
    green = conclusion in {"SUCCESS", "NEUTRAL", "SKIPPED"}
    required = RequiredCheckState.GREEN if green else RequiredCheckState.FAILING
    return RequiredCheck(RollupKind.CHECK_RUN, name, required, conclusion)


def _parse_last_commit(pull: PullWire) -> CommitWire | None:
    """The PR's last commit; empty when its node is malformed, None without nodes."""
    commits = pull.get("commits")
    nodes = commits.get("nodes") if isinstance(commits, dict) else None
    if not isinstance(nodes, list) or not nodes:
        return None
    last = nodes[-1]
    commit = last.get("commit") if isinstance(last, dict) else None
    return commit if isinstance(commit, dict) else {}


def parse_ready_pull(reply: GraphqlReplyWire | None) -> ReadyPull | None:
    pull = parse_graphql_repository(reply).get("pullRequest")
    commit = _parse_last_commit(pull) if isinstance(pull, dict) else None
    if not isinstance(pull, dict) or commit is None:
        return None
    rollup = commit.get("statusCheckRollup")
    found = rollup.get("contexts") if isinstance(rollup, dict) else None
    contexts: RollupConnectionWire = found if isinstance(found, dict) else {}
    entry = pull.get("mergeQueueEntry")
    position = entry.get("position") if isinstance(entry, dict) else None
    return ReadyPull(
        pr_id=str(pull.get("id") or ""),
        state=PRState.from_wire(pull.get("state")),
        state_text=pull.get("state"),
        draft=bool(pull.get("isDraft")),
        mergeability=parse_mergeability(pull.get("mergeable")),
        merge_state=parse_merge_state(pull.get("mergeStateStatus")),
        merge_state_text=pull.get("mergeStateStatus"),
        head_sha=str(pull.get("headRefOid") or ""),
        base_ref=str(pull.get("baseRefName") or ""),
        queued=isinstance(entry, dict),
        queued_position=position if isinstance(position, int) else None,
        commit_sha=commit.get("oid"),
        required=tuple(
            _parse_required_check(node)
            for node in contexts.get("nodes") or []
            if isinstance(node, dict) and node.get("isRequired")
        ),
        checks_truncated=bool((contexts.get("pageInfo") or {}).get("hasNextPage")),
    )


# --- Check rollup pages -----------------------------------------------------
@dataclass(frozen=True)
class RollupEntry:
    row: CheckRow
    status: LegacyCommitStatus | None  # set for a commit status, not a check run


@dataclass(frozen=True)
class RollupPage:
    entries: list[RollupEntry]
    has_next: bool | None  # None: GitHub did not say
    cursor: str | None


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


def parse_rollup_kind(node: RollupNodeWire) -> RollupKind:
    raw = node.get("__typename")
    for member in RollupKind:
        if member.value == raw:
            return member
    return RollupKind.OTHER


def parse_rollup_entry(node: RollupNodeWire) -> RollupEntry | None:
    kind = parse_rollup_kind(node)
    if kind is RollupKind.CHECK_RUN:
        status = str(node.get("status", "")).upper()
        conclusion = str(node.get("conclusion") or "").upper()
        if RunStatus.from_wire(status) is not RunStatus.COMPLETED:
            bucket = "pending"
        else:
            bucket = _CONCLUSION_BUCKETS.get(parse_conclusion(conclusion), "fail")
        state = CheckRowState.from_wire(conclusion or status)
        link = node.get("detailsUrl") or None
        return RollupEntry(CheckRow(str(node.get("name", "")), bucket, state, link), None)
    if kind is RollupKind.STATUS_CONTEXT:
        text = str(node.get("state", "")).upper()
        bucket = _COMMIT_STATUS_BUCKETS.get(parse_commit_status_state(text), "fail")
        link = node.get("targetUrl") or None
        row = CheckRow(str(node.get("context", "")), bucket, CheckRowState.from_wire(text), link)
        status_wire: CommitStatusWire = {
            "context": node.get("context"),
            "state": text.lower(),
            "target_url": node.get("targetUrl"),
        }
        return RollupEntry(row, parse_commit_status(status_wire))
    return None


def _parse_has_next(info: PageInfoWire) -> bool | None:
    has_next = info.get("hasNextPage")
    return has_next if isinstance(has_next, bool) else None


def parse_rollup_page(contexts: RollupConnectionWire | None) -> RollupPage | None:
    """One page of a rollup; None when it is malformed."""
    if not isinstance(contexts, dict):
        return None
    nodes, info = contexts.get("nodes"), contexts.get("pageInfo")
    if not isinstance(nodes, list) or not isinstance(info, dict):
        return None
    entries = [
        entry
        for node in nodes
        if isinstance(node, dict) and (entry := parse_rollup_entry(node)) is not None
    ]
    return RollupPage(entries, _parse_has_next(info), _parse_text(info.get("endCursor")))


def parse_rollup_reply(reply: GraphqlReplyWire | None) -> RollupPage | None:
    """The next rollup page, from `_ROLLUP_PAGE_QUERY`."""
    commit = parse_graphql_repository(reply).get("object")
    rollup = commit.get("statusCheckRollup") if isinstance(commit, dict) else None
    return parse_rollup_page(rollup.get("contexts") if isinstance(rollup, dict) else None)


# --- Review pages -----------------------------------------------------------
class ReviewVerdict(Enum):
    CHANGES_REQUESTED = "CHANGES_REQUESTED"
    COMMENTED = "COMMENTED"
    OTHER = "other"


class ConnectionField(Enum):
    """The review connections that are paged through `node(id:)`."""

    REVIEWS = "reviews"
    REVIEW_THREADS = "reviewThreads"
    COMMENTS = "comments"


@dataclass(frozen=True)
class ReviewNode:
    """A review, a review thread or a comment."""

    node_id: str | None  # GraphQL id
    database_id: int | None
    verdict: ReviewVerdict
    body: str
    login: str | None
    resolved: bool = False
    comments: ReviewPage | None = None

    @property
    def by_bot(self) -> bool:
        return "[bot]" in (self.login or "")


@dataclass(frozen=True)
class ReviewPage:
    nodes: list[ReviewNode]
    malformed: bool = False  # `nodes` was there, but not a list
    complete: bool = True  # `nodes` and `pageInfo` were both readable
    has_next: bool | None = None
    has_previous: bool | None = None
    cursor: str | None = None


def parse_review_verdict(raw: str | None) -> ReviewVerdict:
    for member in ReviewVerdict:
        if member.value == raw:
            return member
    return ReviewVerdict.OTHER


def parse_review_node(node: ReviewNodeWire) -> ReviewNode:
    node_id, database_id = node.get("id"), node.get("databaseId")
    if not isinstance(database_id, int):
        database_id = node_id if isinstance(node_id, int) else None
    login = (node.get("author") or node.get("user") or {}).get("login")
    return ReviewNode(
        node_id=node_id if isinstance(node_id, str) else None,
        database_id=database_id,
        verdict=parse_review_verdict(node.get("state")),
        body=str(node.get("body", "")),
        login=login if isinstance(login, str) else None,
        resolved=node.get("isResolved") is True,
        comments=parse_review_page(node.get("comments")),
    )


def parse_review_nodes(nodes: list[ReviewNodeWire] | None) -> list[ReviewNode] | None:
    """The reviews or comments of a REST list; None when it is not one."""
    if not isinstance(nodes, list):
        return None
    return [parse_review_node(node) for node in nodes if isinstance(node, dict)]


def parse_review_page(connection: ReviewConnectionWire | None) -> ReviewPage | None:
    if not isinstance(connection, dict):
        return None
    nodes, info = connection.get("nodes"), connection.get("pageInfo")
    parsed = parse_review_nodes(nodes)
    page_info: PageInfoWire = info if isinstance(info, dict) else {}
    has_previous = page_info.get("hasPreviousPage")
    return ReviewPage(
        nodes=parsed or [],
        malformed=parsed is None and bool(nodes),
        complete=parsed is not None and isinstance(info, dict),
        has_next=_parse_has_next(page_info),
        has_previous=has_previous if isinstance(has_previous, bool) else None,
        cursor=_parse_text(page_info.get("endCursor")),
    )


def parse_review_reply(
    reply: GraphqlReplyWire | None, field_name: ConnectionField
) -> ReviewPage | None:
    """The next page of `field_name` of the node a page query asked for."""
    data = reply.get("data") if isinstance(reply, dict) else None
    node = data.get("node") if isinstance(data, dict) else None
    if not isinstance(node, dict):
        return None
    if field_name is ConnectionField.REVIEWS:
        return parse_review_page(node.get("reviews"))
    if field_name is ConnectionField.REVIEW_THREADS:
        return parse_review_page(node.get("reviewThreads"))
    return parse_review_page(node.get("comments"))


def parse_thread_nodes(reply: GraphqlReplyWire | None) -> list[ReviewNode] | None:
    """The review threads of a PR; None when the reply is malformed."""
    pull = parse_graphql_repository(reply).get("pullRequest")
    threads = (pull or {}).get("reviewThreads", {})
    return parse_review_nodes(threads.get("nodes", []))


# --- The gate snapshot ------------------------------------------------------
@dataclass(frozen=True)
class RecentPull:
    number: int
    reviews: ReviewPage | None


@dataclass(frozen=True)
class GatePull:
    """The pull request part of the gate query, first pages only."""

    node_id: str | None
    snapshot: PRSnapshot
    reviews: ReviewPage | None
    # False: no readable last commit, so nothing can be said about checks.
    commit_readable: bool
    has_rollup: bool
    rollup: RollupPage | None
    comments: ReviewPage | None
    threads: ReviewPage | None
    recent: list[RecentPull] | None


def _parse_recent_pulls(recent: PullConnectionWire | None) -> list[RecentPull] | None:
    nodes = (recent.get("nodes") or []) if isinstance(recent, dict) else None
    if not isinstance(nodes, list):
        return None
    return [
        RecentPull(number, parse_review_page(node.get("reviews")))
        for node in nodes
        if isinstance(node, dict) and isinstance(number := node.get("number"), int)
    ]


def parse_gate_pull(reply: GraphqlReplyWire | None, number: int) -> GatePull | None:
    repository = parse_graphql_repository(reply)
    pull = repository.get("pullRequest")
    snapshot = parse_pr_snapshot(pull, number)
    if not isinstance(pull, dict) or snapshot is None:
        return None
    commits = (pull.get("commits") or {}).get("nodes") or []
    last = commits[-1] if isinstance(commits, list) and commits else None
    commit = last.get("commit") if isinstance(last, dict) else None
    rollup = commit.get("statusCheckRollup") if isinstance(commit, dict) else None
    contexts = rollup.get("contexts") if isinstance(rollup, dict) else None
    node_id = pull.get("id")
    return GatePull(
        node_id=node_id if isinstance(node_id, str) else None,
        snapshot=snapshot,
        reviews=parse_review_page(pull.get("reviews")),
        commit_readable=isinstance(commit, dict) and (rollup is None or isinstance(rollup, dict)),
        has_rollup=rollup is not None,
        rollup=parse_rollup_page(contexts),
        comments=parse_review_page(pull.get("comments")),
        threads=parse_review_page(pull.get("reviewThreads")),
        recent=_parse_recent_pulls(repository.get("recent")),
    )
