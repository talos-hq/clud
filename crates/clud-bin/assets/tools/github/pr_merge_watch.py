#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""pr_merge_watch.py — fail-fast PR-check waiter for clud.

Polls a GitHub PR's checks; returns the moment a required check fails,
new review activity arrives, the PR closes/merges, or the timeout fires.
By default it only watches and never cancels CI runs (#3008); pass
`--cancel-on-failure` or `--cancel-on <events>` to opt into cancelling
still-running workflow runs on the PR's head SHA.

Invoked via `"$CLUD_EXE" tool run github/pr_merge_watch.py …` so UV_CACHE_DIR
is pinned to ~/.clud/cache/uv per the three-layer enforcement (see
issue #408).

Immediately announces a durable JSONL log under
`~/.clud/logs/pr-merge-watch/<owner>__<repo>/`, never inside the watched
repository (#2042). Older versions wrote `<repo>/.clud/logs/pr-merge-watch/`;
that directory holds only these logs and is safe to delete. The first record is a UTC `START`; later
records use monotonic seconds relative to that start.

Exit codes:
  0  all required checks green AND mergeable=MERGEABLE (after the opt-in
     CodeRabbit wait below, when `--coderabbit-wait` is set)
  1  at least one required check failed (details on stdout)
  2  new review activity (unresolved coderabbit/human review)
  3  PR closed or merged out from under us
  4  timeout (configurable via --timeout, default 60min)
  5  approval required: a workflow run or check is `action_required` (a fork
     PR waiting for a maintainer); reported immediately, never pending
  6  never reported: a required check has no check run while every workflow
     run on the head commit has finished (path/branch filters, a
     `pull_request_target` run on the base commit, ...)
  7  stale: GitHub marked a required check `stale` (14 days incomplete); it
     never resolves on its own, a re-run is needed
  8  NO_CHECKS: no check will ever report (#1418): the base branch has no
     workflows, the head commit carries a skip marker (`[skip ci]`, ...), or
     the rollup stayed empty for the grace period (`--no-checks-grace`,
     default 60 s) with no known required checks and no active workflow run
     on the head commit (#3017). The final event names the reason and
     `mergeStateStatus`; a `CLEAN` PR is mergeable as is
  9  CONFLICT: `mergeable=CONFLICTING` / `mergeStateStatus=DIRTY`, or
     `mergeable` stayed `UNKNOWN` for too many polls while checks were green
 10  GITHUB_UNREACHABLE: gh failed (auth, rate limit, network) for several
     polls in a row (while following a merge, a timeout or network error is
     retried with backoff for 30 minutes, within --timeout, and an auth or
     not-found error exits at once), a required failure could not be judged for lack of
     check-run data for several polls, or no repository could be resolved;
     the final event carries gh's stderr
 11  QUEUED: a run waited longer than `--max-queued` to start (off by default)
     or ghd reported admission to the merge queue
 12  NOT_ENQUEUED: a followed PR's auto-merge was withdrawn before the merge
     queue took it, so nothing will merge it
 13  EJECTED: the merge queue removed the PR (the reason is
     printed), or a required check failed on its merge-group commit (the job
     is named); the watch exits at once instead of waiting for the matrix
 14  UNMERGEABLE: the queue entry stayed UNMERGEABLE for consecutive polls
 64  USAGE: a bad flag or argument (argparse's own error). The caller's mistake,
     never a verdict: fix the command and run it again (#1331)
 124  the tool runner's watchdog stopped a resumable watch before the tool
      completed; re-invoke with the same args (`status: in-progress`)
 130/143  killed by SIGINT/SIGTERM: a final `EXIT` event with reason `killed`,
     and nothing is cancelled

A PR that is in a merge queue or set to auto-merge is followed to the merge
itself (#2035): green on its checks is not the end, and the watch exits 0
only once GitHub reports the PR `MERGED`. The gate snapshot already carries
the queue entry and auto-merge request, so a PR nothing else merges costs no
extra read. While it waits in the queue, the `merge_group` runs on the
queue's own commit are judged, not the PR head. A green PR that nothing will
merge exits 0 as before, so the caller can merge it. `--no-merge-wait` stops
at green on the PR's own checks and only reports that the merge is pending.
`--until merged` follows the PR directly until it merges, reporting queue
position and state changes and a persistent UNMERGEABLE entry distinctly. It
only observes the queue and never cancels workflow runs.

With `CLUD_GH_BACKEND=ghd`, default observation uses the decisive PR wait
from ghd 0.3.0 or newer. Exit 0 reports merged or checks passed. For a
landing decision that needs clud's review and mergeability checks, use
`--legacy`. To follow a queued PR to its actual merge, use `--until merged`.

`--enqueue-when-ready` (opt-in) closes the gap on a repo whose merge queue is
not fed by auto-merge: once the PR is CLEAN, non-draft and every required
check on its head is green, the follower calls `enqueuePullRequest` (pinned
to that head, never `jump`), prints the position, and keeps watching. An
existing entry is never re-submitted; a dropped entry is re-enqueued only if
the PR is still ready, at most `--max-enqueues` times. A merge prints mergedAt.

`--land-when-ready` works on both repo shapes: it reads the base branch's
rulesets (plus GraphQL `mergeQueue(branch:)`) and prints `STRATEGY queue|direct`
with the evidence. Queue repos take the enqueue path above; repos with no queue
are merged directly (squash preferred, `--merge-method` overrides), pinned to
the validated head, printing `MERGE-COMMIT sha= mergedAt=`. Unreadable rulesets
refuse. Only a `checks_timed_out`-style drop is re-enqueued; any other drop,
and an entry UNMERGEABLE in the queue, is reported, not retried.

The tool runner allows requested waits up to 86400 seconds and reserves 60
seconds for the watcher to exit and finish cancellation. It rejects longer
requests. The watcher still clamps to the wrapper cap if necessary.
If the wrapper stops first, exit 124 means watch again; it is never green.

A watch only ever cancels runs on the head SHA it started on (#1418): when the
head moves it logs `head_moved`, keeps judging the new head, and skips any
cancellation. `--timeout` defaults to `$CLUD_PR_MERGE_WATCH_TIMEOUT` (else
3600 s); a caller whose tool call is capped must pass a lower value, or the
watch outlives it.

Supersession rule (#1330). Check runs are judged on the PR's *current* head
commit only, grouped by (workflow file, check name) -- never the display
`name:` -- and ordered by check-run id, not run id:
  - a `cancelled` check is replaced by any newer check in its group, even one
    still queued or in progress;
  - a completed result is replaced only by a newer check that actually ran
    (anything but `skipped`), so a skip never hides an older real failure;
  - a cancelled check with no replacement fails only when no other run of
    its workflow on the head commit replaces it: a newer run in any state
    (queued included), or any run that was not itself cancelled. Runs are
    ordered by `created_at`, then run number, never by run id: concurrency
    cancels whichever of two same-second runs entered its group first (#1710);
  - a failure in a cancelled run, or in a run a cancellation has reached, is
    replaced the same way: a superseded run's jobs are never the PR's result,
    and while a live sibling run exists such a failure is pending even if
    its run already reads `failure` (#2059);
  - `success`, `neutral` and `skipped` pass, but green needs at least one
    required check that actually ran on the head SHA, a protected check that
    skipped reads as pending unless the run that skipped it completed with
    `success` (a CI tier that skips a protected job, as GitHub itself
    accepts), and without branch protection every head run must have
    completed (#1639);
  - a cancellation-derived failure is acted on only after re-reading the
    PR's head: if the head moved, the verdict is dropped and the watch
    continues on the new commit;
  - on a failure in workflow X only the failing run and X's runs created
    strictly before it are cancelled; newer runs, same-second runs and other
    workflows are left alone. The failing run itself is cancelled only when
    none of its jobs is still in progress (GitHub cancels whole runs, so a
    cancel would discard sibling jobs' results); an unreadable job list
    keeps it too (obs-rust/obs-studio#13).
`merge_group` runs and check runs for any other commit are ignored; legacy
commit statuses keep GitHub's newest-per-context result.
The PR's check rollup never decides a failure on its own (#1742): it mixes
every run on the head, superseded ones included, with no run order. When a
poll has no REST check-run data, a required failure in the rollup is a
degraded poll, retried, and never a cancel; three in a row exit 10.

Without `--repo`, the watch targets the repo of `git remote get-url origin`
and passes it to every gh call (#1741): a bare gh call in a fork resolves to
the parent repository. gh's default repo is used only when origin is not a
github.com URL. The PR may be a number, a branch, a PR URL, or omitted for
the current branch; a branch is looked up on that same repo, and a URL names
its own.

Where CodeRabbit is active, green waits for its review of the head commit, so
a merge never lands before CodeRabbit's threads can be read (exit 2). Green
carries a note:
`coderabbit=<suppressed|absent|completed|rate_limited|skipped|pending|timeout>`.
- `suppressed`: the base branch's `.coderabbit.yaml` (or `.coderabbit.yml`)
  sets `reviews.auto_review.enabled: false`. It is read once per watch, only
  when CodeRabbit shows up at all, and no status is read after it.
- `absent`: CodeRabbit is not active here (final at once), or it is active
  but posted no `CodeRabbit` status on the head within a short grace
  (CODERABBIT_ABSENT_GRACE_SEC, 180 s).
- Otherwise the newest `CodeRabbit` status on the head SHA is reported.
`--coderabbit-wait N` (default 900) bounds the wait: once required CI is
green, a `pending` status is waited for at most N seconds (never past
`--timeout` when the status has no age), then green reads
`coderabbit=timeout`. The wait is measured from the pending status's
`created_at`, so short re-watches share it; a `--timeout` reached first exits
4 (watch again, nothing cancelled). When the review finishes
during the wait, one more poll re-reads its threads before green. Pass
`--coderabbit-wait 0` only for a head validated by a local bosn -> act gate
that cannot run CodeRabbit; then `pending` means it was not waited for. The
wait itself never fails and never cancels. `Review rate limited` and `Review skipped`
count as finished. New CodeRabbit threads still exit 2. The `CodeRabbit`
status itself is not a CI check unless branch protection requires it.

The exit code IS the result — do not pipe this through `tail`, `grep` or
`head`. A pipeline reports the *last* stage's status, so every one of the
codes above collapses to whatever the filter exited with, and `tail` buffers
to EOF so the per-poll progress lines vanish too. Redirect to a file and read
it, or run it bare.
"""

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
import socket
import sys
import time
import urllib.request
from collections.abc import Sequence
from dataclasses import dataclass, field, replace
from datetime import UTC, datetime
from enum import Enum, IntEnum
from pathlib import Path
from typing import NamedTuple, NoReturn, TextIO, TypeAlias

from running_process import PIPE, RunningProcess, TimeoutExpired


import importlib.util
from typing import TYPE_CHECKING, Any

if TYPE_CHECKING:
    from pr_merge_watch_models import (
        ApiReply, CheckItemWire, MergeFieldsWire, Mergeability, NoChecksReason,
        WorkflowRunWire, WatchReply, WatchRequestWire,
        parse_broker_flag, parse_daemon_address, parse_mergeability, parse_watch_reply,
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


_SKIP_SIBLING_EXPORTS = frozenset({"bind_host", "_w", "_HOST"})


def _load_sibling(stem: str, models_mod: Any = None) -> Any:
    mod_name = f"{__name__}._{stem}"
    path = Path(__file__).resolve().with_name(f"{stem}.py")
    spec = importlib.util.spec_from_file_location(mod_name, path)
    if spec is None or spec.loader is None:
        raise ImportError(f"cannot load {path}")
    mod = importlib.util.module_from_spec(spec)
    if models_mod is not None:
        for _k in dir(models_mod):
            if not _k.startswith("__") and _k not in _SKIP_SIBLING_EXPORTS:
                mod.__dict__.setdefault(_k, getattr(models_mod, _k))
    sys.modules[mod_name] = mod
    spec.loader.exec_module(mod)
    return mod


_MODELS_MOD = _load_sibling("pr_merge_watch_models")
_CHECKS_MOD = _load_sibling("pr_merge_watch_checks", _MODELS_MOD)
_REVIEWS_MOD = _load_sibling("pr_merge_watch_reviews", _MODELS_MOD)
_PROGRESS_MOD = _load_sibling("pr_merge_watch_progress", _MODELS_MOD)
_LAND_MOD = _load_sibling("pr_merge_watch_land", _MODELS_MOD)
_SIBLING_MODS = (_MODELS_MOD, _CHECKS_MOD, _REVIEWS_MOD, _PROGRESS_MOD, _LAND_MOD)

for _sib in _SIBLING_MODS:
    for _sym in dir(_sib):
        if not _sym.startswith("__") and _sym not in _SKIP_SIBLING_EXPORTS:
            globals().setdefault(_sym, getattr(_sib, _sym))


def _env_get(key: EnvKey, default: str = "") -> str:
    return os.environ.get(key.value, default)

def parse_env_flag(raw: str) -> bool:
    try:
        from clud._env import flag_value
    except ImportError:
        return raw.strip().lower() in {
            "1",
            "true",
            "yes",
            "on",
        }  # env-flag-ok: standalone PEP 723 tool fallback mirroring clud._env
    return flag_value(raw)

def _env_is_one(key: EnvKey) -> bool:
    raw = os.environ.get(key.value)
    return raw is not None and parse_env_flag(raw)

# pyrighter: edge  # stringly: edge
def _gh_backend() -> GhBackend:
    return (
        GhBackend.GHD
        if _env_get(EnvKey.CLUD_GH_BACKEND) == GhBackend.GHD.value
        else GhBackend.DEFAULT
    )

def _is_github_com_host() -> bool:
    return _env_get(EnvKey.GH_HOST).lower() in {"", "github.com"}

LAST_GH_ERROR = ""

BROKER_STALE_MARKER = "clud: gh read broker: rate-limit reserve"

STALE_READS = 0

def gh_error_note(text: str) -> None:
    """Remember the latest gh failure, for the final unreachable report."""
    global LAST_GH_ERROR
    if text.strip():
        LAST_GH_ERROR = text.strip()[-2000:]

RATE_LIMIT_BASE_SEC = 30.0

RATE_LIMIT_MAX_SEC = 300.0

_RATE_LIMIT_RETRY_AFTER = re.compile(
    r"retry[- ]after[:=]?\s*(\d+)|try again in (\d+)\s*second", re.I
)

PENDING_RATE_LIMIT: str | None = None

RATE_LIMIT_STREAK = 0

def is_secondary_rate_limit(text: str) -> bool:
    low = text.lower()
    if "secondary rate limit" in low or "abuse detection" in low:
        return True
    return "rate limit" in low and ("http 403" in low or "http 429" in low)

def note_rate_limit(stderr: str) -> None:
    """Remember that the latest failed gh call was a secondary rate limit."""
    global PENDING_RATE_LIMIT
    if is_secondary_rate_limit(stderr):
        PENDING_RATE_LIMIT = stderr

def rate_limit_delay(text: str, streak: int) -> float:
    """`Retry-After` when gh's output carries it, else capped exponential."""
    match = _RATE_LIMIT_RETRY_AFTER.search(text)
    if match:
        seconds = float(next(g for g in match.groups() if g))
        return min(max(seconds, 1.0), RATE_LIMIT_MAX_SEC)
    return min(RATE_LIMIT_BASE_SEC * 2 ** max(streak - 1, 0), RATE_LIMIT_MAX_SEC)

def rate_limit_backoff(deadline: float, log: WatchLog | None) -> bool:
    """Sleep out a pending secondary rate limit; True when one was handled.

    The sleep never passes `deadline`, so the overall --timeout still rules.
    """
    global PENDING_RATE_LIMIT, RATE_LIMIT_STREAK
    text, PENDING_RATE_LIMIT = PENDING_RATE_LIMIT, None
    if text is None:
        RATE_LIMIT_STREAK = 0
        return False
    RATE_LIMIT_STREAK += 1
    delay = min(rate_limit_delay(text, RATE_LIMIT_STREAK), max(0.0, deadline - time.monotonic()))
    print(
        f"NOTE  GitHub secondary rate limit; retrying after {delay:.0f}s",
        file=sys.stderr,
        flush=True,
    )
    if log:
        log.emit("rate_limited", retry_after_sec=round(delay, 1), consecutive=RATE_LIMIT_STREAK)
    time.sleep(delay)
    return True

def gh(*args: str, check: bool = False, timeout: float | None = None) -> GhResult:
    """Run gh with the supplied args; return the captured outcome.

    `timeout` bounds the call (default `GH_CALL_TIMEOUT_SEC`): a call that
    would otherwise hang the loop is abandoned and reported as a failed call.
    """
    if timeout is None:
        timeout = GH_CALL_TIMEOUT_SEC
    if EXPLICIT_MERGE_WAIT and FOLLOW[1] > 0:
        timeout = min(timeout, max(0.001, FOLLOW[1] - time.monotonic()))
    try:
        # #1175: running-process merges stderr into stdout unless it is asked
        # for separately, and `capture_output=True` alone is not asking.
        # Without `stderr=PIPE` every `GhResult.stderr` was `None`, so the
        # first failed cancel crashed `_report_cancel` on `"HTTP 403" in None`.
        res = RunningProcess.run(
            ["gh", *args],
            capture_output=True,
            stderr=PIPE,
            text=True,
            encoding="utf-8",
            errors="replace",
            timeout=timeout,
        )
    except (TimeoutError, TimeoutExpired):
        # running-process raises its own `TimeoutExpired` (a
        # `subprocess.TimeoutExpired`, not a `TimeoutError`); catching only
        # the builtin let a hung probe escape as a crash (#1175 review).
        message = f"gh {shlex.join(args)} timed out after {timeout}s"
        gh_error_note(message)
        return GhResult(124, "", message)
    stdout = res.stdout or ""
    stderr = res.stderr or ""
    if BROKER_STALE_MARKER in stderr:
        global STALE_READS
        STALE_READS += 1
    if res.returncode != 0:
        gh_error_note(stderr or f"gh {shlex.join(args)} exited {res.returncode}")
        note_rate_limit(stderr)
    else:
        # A later success means the limit has lifted; drop a stale marker.
        global PENDING_RATE_LIMIT
        PENDING_RATE_LIMIT = None
    if check and res.returncode != 0:
        raise RuntimeError(f"gh {shlex.join(args)} failed: {stderr.strip()}")
    return GhResult(res.returncode, stdout, stderr)

def broker_reads() -> bool:
    """Whether this process's `gh api` GETs go through the clud session
    read broker (#1743), which revalidates them by ETag for every reader."""
    return _env_is_one(EnvKey.CLUD_GH_READ_BROKER) and bool(_env_get(EnvKey.CLUD_GH_SHIM_TARGET))

def ghd_reads() -> bool:
    """Whether this session routes `gh` through ghd (`gh.backend: "ghd"`,
    #2352), which shares REST reads across concurrent watchers (#2368). A
    per-process `If-None-Match`/`-i` read would defeat that sharing."""
    return _gh_backend() is GhBackend.GHD and bool(_env_get(EnvKey.CLUD_GH_SHIM_TARGET))

def shared_reads() -> bool:
    """A plain `gh api <path>` is shared upstream: by the read broker or ghd."""
    return broker_reads() or ghd_reads()

@dataclass(frozen=True)
class CachedResponse:
    etag: str
    body: ApiReply

class HttpHeaders(dict[str, str]):
    """Lower-cased HTTP response headers."""

@dataclass(frozen=True)
class HttpResponseParts:
    http_code: int
    headers: HttpHeaders
    body: str

_CONDITIONAL_CACHE: dict[str, CachedResponse] = {}

def _split_include(text: str) -> HttpResponseParts:
    """`gh api -i` output -> status, lower-case headers, body. Output with
    no status line (a fake, an older gh) reads as a plain 200 body."""
    if not text.startswith("HTTP/"):
        return HttpResponseParts(200, HttpHeaders(), text)
    head, _, body = text.replace("\r\n", "\n").partition("\n\n")
    lines = head.split("\n")
    parts = lines[0].split()
    status = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0
    headers = HttpHeaders()
    for line in lines[1:]:
        name, sep, value = line.partition(":")
        if sep:
            headers[name.strip().lower()] = value.strip()
    return HttpResponseParts(status, headers, body)

def api_get(path: str) -> ApiReply | None:
    """One REST GET, parsed; None on any failure. It is always conditional:
    in a clud session the read broker, or ghd when gh routes through it,
    revalidates it with the ETag it holds (and shares the answer with every
    other reader); otherwise this process
    sends its own `If-None-Match`, and an unchanged resource is a `304`,
    which GitHub does not count against the rate limit."""
    if shared_reads():
        r = gh("api", path)
        return parse_gh_reply(r)
    cached = _CONDITIONAL_CACHE.get(path)
    noted = LAST_GH_ERROR
    if cached is None:
        r = gh("api", "-i", path)
    else:
        r = gh("api", "-i", path, "-H", f"If-None-Match: {cached.etag}")
    parsed = _split_include(r.stdout)
    if parsed.http_code == 304 and cached is not None:
        # gh exits 1 on a 304; it is not a failure to report.
        _restore_gh_error(noted)
        return cached.body
    if not r.ok or parsed.http_code != 200:
        return None
    data = parse_gh_reply(GhResult(0, parsed.body, ""))
    etag = parsed.headers.get("etag")
    if etag and data is not None:
        _CONDITIONAL_CACHE[path] = CachedResponse(etag, data)
    return data

def _restore_gh_error(text: str) -> None:
    global LAST_GH_ERROR
    LAST_GH_ERROR = text

def parse_gh_reply(r: GhResult) -> ApiReply | None:
    """The JSON `gh` printed; None when the call failed or printed none."""
    if not r.ok or not r.stdout.strip():
        return None
    try:
        return json.loads(r.stdout)
    except json.JSONDecodeError:
        return None

def gh_json(*args: str) -> ApiReply | None:
    """Run gh and parse stdout as JSON; return None on any failure. A plain
    REST GET (`gh_json("api", path)`) is sent conditionally ([`api_get`])."""
    if (
        len(args) == 2
        and parse_gh_subcmd(args[0]) is GhSubcmd.API
        and not args[1].startswith("-")
        and parse_gh_subcmd(args[1]) is not GhSubcmd.GRAPHQL
    ):
        return api_get(args[1])
    return parse_gh_reply(gh(*args))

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
        data = gh_json(*args)
        if not isinstance(data, dict):
            return None
        return cls(
            number=int(data.get("number", pr)),
            state=PRState.from_wire(data.get("state", "UNKNOWN")),
            mergeable=str(data.get("mergeable", "UNKNOWN")),
            head_sha=str(data.get("headRefOid", "")),
            base_ref=str(data.get("baseRefName", "main")),
            head_ref=str(data.get("headRefName") or ""),
            merge_state=MergeState.from_wire(data.get("mergeStateStatus") or "UNKNOWN"),
        )

def parse_page_items(page: ApiReply | None, key: str) -> list[CheckItemWire | WorkflowRunWire] | None:
    """The list under `key` of one REST page, whole; None if there is none."""
    items = page.get(key) if isinstance(page, dict) else None
    return items if isinstance(items, list) else None

def paginate(path: str, key: str) -> list[CheckItemWire | WorkflowRunWire] | None:
    """Every page of a REST list endpoint; None if any page is unreadable."""
    sep = "&" if "?" in path else "?"
    items: list[CheckItemWire | WorkflowRunWire] = []
    for page in range(1, MAX_PAGES + 1):
        found = parse_page_items(
            gh_json("api", f"{path}{sep}per_page={PER_PAGE}&page={page}"), key
        )
        if found is None:
            return None
        items.extend(item for item in found if isinstance(item, dict))
        if len(found) < PER_PAGE:
            break
    return items

LAST_SNAPSHOT_FAILURE = ""

def _wall_now() -> float:
    return time.time()

QUIET = False

BROKER_FORWARDED_ENV = (
    "GH_HOST",
    "GH_TOKEN",
    "GITHUB_TOKEN",
    "GH_ENTERPRISE_TOKEN",
    "GITHUB_ENTERPRISE_TOKEN",
    "GH_CONFIG_DIR",
    "XDG_CONFIG_HOME",
    "HOME",
    "USERPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
)

BROKER_WATCH_PATH = "/gh/watch"

BROKER_WAIT_SEC = 50

SUBSCRIPTION_HEARTBEAT_POLLS = 6

def broker_watch_keys(repo: str, pr: int, head_sha: str) -> list[str]:
    """The REST reads whose change should wake the watch, kept to the ones
    that carry verdicts, since every key costs a (free) revalidation per
    TTL: the PR (state, head, mergeability, and its `updated_at` moves with
    review and comment activity), the head commit's check runs (at the URL
    `paginate` reads first, so its first baseline is of the very body the
    poll judged) and its commit statuses. Anything else a poll reads only
    through GraphQL (review threads, CodeRabbit's comments) is caught at the
    heartbeat. Later waits keep the digests of the last wake, so a change
    during a poll wakes the next wait at once."""
    return [
        f"repos/{repo}/pulls/{pr}",
        f"repos/{repo}/commits/{head_sha}/check-runs?filter=all&per_page={PER_PAGE}&page=1",
        f"repos/{repo}/commits/{head_sha}/statuses?per_page={PER_PAGE}",
    ]

@dataclass
class BrokerSubscription:
    """A connection to the session daemon's `/gh/watch` route."""

    url: str
    token: str
    gh: str
    env: list[list[str]]
    session_id: str | None
    keys: list[str] | None = None
    seen: list[str | None] | None = None
    deferred_until: int | None = None

    @classmethod
    def from_env(cls, environ: dict[str, str] | None = None) -> BrokerSubscription | None:
        """The session's broker, or None outside a session that uses one."""
        environ = dict(os.environ if environ is None else environ)
        gh_target = environ.get("CLUD_GH_SHIM_TARGET", "")
        if not parse_broker_flag(environ.get("CLUD_GH_READ_BROKER")) or not gh_target:
            return None
        state = environ.get("CLUD_DAEMON_STATE_DIR") or str(Path.home() / ".clud" / "state")
        try:
            address = parse_daemon_address(
                (Path(state) / "daemon.json").read_text(encoding="utf-8")
            )
        except (OSError, ValueError):
            return None
        if address is None:
            return None
        return cls(
            url=f"http://127.0.0.1:{address.port}{BROKER_WATCH_PATH}",
            token=address.token,
            gh=gh_target,
            env=[[key, environ[key]] for key in BROKER_FORWARDED_ENV if key in environ],
            session_id=environ.get("CLUD_SESSION_ID") or None,
        )

    def _call(self, wait_sec: float) -> WatchReply | None:
        body: WatchRequestWire = {
            "gh": self.gh,
            "hostname": None,
            "env": self.env,
            "session_id": self.session_id,
            "endpoints": self.keys,
            "seen": self.seen or [],
            "wait_ms": int(max(0.0, wait_sec) * 1000),
        }
        request = urllib.request.Request(
            self.url,
            data=json.dumps(body).encode(),
            headers={
                "Content-Type": "application/json",
                "Cookie": f"clud_dashboard_token={self.token}",
            },
            method="POST",
        )
        opener = urllib.request.build_opener(urllib.request.ProxyHandler({}))
        try:
            with opener.open(request, timeout=wait_sec + 15) as response:
                return parse_watch_reply(response.read())
        except (OSError, ValueError):
            return None

    def wait(self, keys: list[str], wait_sec: float) -> str:
        """Block until a watched read changes or `wait_sec` runs out.

        Returns `changed`, `quiet` (nothing changed), or `unavailable` (the
        daemon did not answer; the caller sleeps as it would without a
        broker). A new key set (the head moved) first takes a baseline.
        """
        if keys != self.keys:
            self.keys, self.seen = list(keys), None
            baseline = self._call(0)
            if baseline is None:
                return "unavailable"
            self.seen = baseline.digests
        deadline = time.monotonic() + wait_sec
        while (left := deadline - time.monotonic()) > 0:
            reply = self._call(min(left, BROKER_WAIT_SEC))
            if reply is None:
                return "unavailable"
            self.seen = reply.digests
            self.deferred_until = reply.deferred_until
            if reply.changed:
                return "changed"
        return "quiet"

def _await_next_poll(
    subscription: BrokerSubscription | None,
    keys: list[str],
    poll_started: float,
    interval: int,
    deadline: float,
    log: WatchLog | None,
) -> None:
    """Between two steady-state polls: block on the broker until a watched
    read changes (at most a heartbeat, never past the deadline), else sleep
    the rest of the interval as before."""
    if subscription is not None:
        wait = min(interval * SUBSCRIPTION_HEARTBEAT_POLLS, deadline - time.monotonic())
        outcome = subscription.wait(keys, max(0.0, wait))
        if log:
            log.emit(
                "subscription",
                outcome=outcome,
                deferred_until_s=subscription.deferred_until,
            )
        if parse_broker_outcome(outcome) is not BrokerOutcome.UNAVAILABLE:
            return
    _sleep_remaining_interval(poll_started, interval)

def _sleep_remaining_interval(poll_started: float, interval: float) -> None:
    remaining = max(0.0, interval - (time.monotonic() - poll_started))
    if remaining:
        time.sleep(remaining)

@dataclass(frozen=True)
class WatchConfig:
    """Typed options for `watch()` (GEN-045)."""

    pr: int
    repo: str | None
    interval: int
    timeout: int
    require_pattern: str | None
    opts: CancelOptions
    log: WatchLog | None = None
    no_checks_grace: int = DEFAULT_NO_CHECKS_GRACE_SEC
    max_queued: int | None = None
    coderabbit_wait: int = DEFAULT_CODERABBIT_WAIT_SEC
    broker_wait: bool = True

def watch(config: WatchConfig) -> int:  # noqa: C901
    pr = config.pr
    repo = config.repo
    interval = config.interval
    timeout = config.timeout
    require_pattern = config.require_pattern
    opts = config.opts
    log = config.log
    no_checks_grace = config.no_checks_grace
    max_queued = config.max_queued
    coderabbit_wait = config.coderabbit_wait
    broker_wait = config.broker_wait
    deadline = time.monotonic() + timeout
    snapshot: PRSnapshot | None = None
    required_names: set[str] | None = None
    # Resolve the repository once, up front, and pass it to every gh call: a
    # bare call in a fork resolves to the parent repository (#1741). Without
    # a repository every poll would fail, so that is fatal (#1418).
    repo = repo or _resolve_origin_repo()
    if not repo:
        _exit_unreachable("no repository: pass --repo or add an `origin` remote", log)
        return EXIT_GITHUB_UNREACHABLE
    # Initial snapshot — bail fast if the PR isn't open. A failed fetch is
    # GitHub being unreachable, never "closed" (#1418).
    for attempt in range(
        1, MAX_CONSECUTIVE_API_FAILURES + 1
    ):  # ci-lint: allow GHAPI-001 bounded retry: at most MAX_CONSECUTIVE_API_FAILURES (3) tries for the first snapshot
        snapshot = PRSnapshot.fetch(pr, repo)
        if snapshot is not None:
            break
        print(f"ERROR  could not fetch PR #{pr} (attempt {attempt})", file=sys.stderr)
        if log:
            log.emit("api_degraded", source="pr_snapshot", reason="fetch_failed")
        if attempt < MAX_CONSECUTIVE_API_FAILURES:
            time.sleep(interval)
    if snapshot is None:
        _exit_unreachable(f"could not fetch PR #{pr}", log)
        return EXIT_GITHUB_UNREACHABLE
    if snapshot.state in (PRState.MERGED, PRState.CLOSED):
        print(f"PR-STATE  #{pr} state={snapshot.state.to_wire()}")
        if log:
            log.emit("pr_state", state=snapshot.state.to_wire(), head_sha=snapshot.head_sha)
        code = EXIT_GREEN if snapshot.state is PRState.MERGED else EXIT_PR_CLOSED
        label = "merged" if snapshot.state is PRState.MERGED else "closed"
        _exit_after_cancel(code, label, pr, repo, snapshot.head_sha, opts, log)

    # Resolve required check names (best-effort).
    repo_for_protection = repo
    required_names = fetch_required_check_names(repo_for_protection, snapshot.base_ref)
    opts = replace(opts, pinned_sha=snapshot.head_sha)
    seen_head = snapshot.head_sha
    # Empty-rollup bookkeeping (#1418), reset whenever the head moves.
    idle_since: float | None = None
    no_checks_reasons: dict[str, NoChecksReason | None] = {}
    api_failures = 0
    # Consecutive polls whose rollup showed a required failure but no REST
    # check-run data to judge it by (#1742).
    unjudged_polls = 0
    unknown_polls = 0
    queue_announced = False
    ignored_cancelled_ids: set[int] = set()

    review_state = ReviewState()
    coderabbit_probe_complete = False
    poll_no = 0
    # CodeRabbit gate (#1332): when required CI went green on this head, and
    # the green that is only waiting for CodeRabbit to finish the head commit.
    green_since: float | None = None
    waiting_green: WaitingGreen | None = None
    last_wait_state: str | None = None
    confirm_head: str | None = None
    # `.coderabbit.yaml` turns auto review off: read once, only if CodeRabbit
    # shows up at all (None = not read yet).
    coderabbit_suppressed: bool | None = None
    keep_coderabbit_status = bool(
        required_names and any(_is_coderabbit_context(name) for name in required_names)
    )

    require_re = re.compile(require_pattern) if require_pattern else None
    # In a clud session with the read broker, wait on it between polls
    # instead of sleeping (#1743 phase 3).
    subscription = BrokerSubscription.from_env() if broker_wait else None
    if log:
        log.emit("subscription", outcome="available" if subscription else "polling")

    while True:  # ci-lint: allow GHAPI-001 bounded deadline + broker wait + terminal stop
        if time.monotonic() >= deadline:
            if waiting_green is not None:
                # CI is green and CodeRabbit is still reviewing: exit 4 so the
                # caller watches again. Nothing is cancelled.
                print(f"TIMEOUT  after {timeout}s; CI green, CodeRabbit still reviewing")
                if log:
                    log.emit("timeout", timeout_sec=timeout, coderabbit="pending")
                _finish_exit(EXIT_TIMEOUT, "coderabbit_pending", log)
            print(f"TIMEOUT  after {timeout}s")
            if log:
                log.emit("timeout", timeout_sec=timeout)
            _exit_after_cancel(EXIT_TIMEOUT, "timeout", pr, repo, snapshot.head_sha, opts, log)
        poll_started = time.monotonic()
        poll_no += 1
        stale_before = STALE_READS
        # A probe that found no CodeRabbit is not final (#1332): its comments
        # can arrive minutes after the first poll, and a probe that never runs
        # again would ignore them and let a merge through. Every few polls the
        # current PR is looked at again for direct CodeRabbit output.
        recheck_coderabbit = (
            coderabbit_probe_complete
            and not review_state.coderabbit_enabled
            and not review_state.coderabbit_skipped
            and poll_no % CODERABBIT_RECHECK_POLLS == 0
        )

        # One current GraphQL snapshot owns PR state, check rollup, human
        # reviews, and optional CodeRabbit fields. This prevents bot APIs from
        # becoming a serial post-green gate.
        gate = fetch_gate_snapshot(
            repo_for_protection,
            pr,
            include_coderabbit=(
                not coderabbit_probe_complete
                or review_state.coderabbit_enabled
                or recheck_coderabbit
            ),
        )
        if gate is None:
            if rate_limit_backoff(deadline, log):
                continue
            api_failures += 1
            print(
                f"NOTE  gate snapshot unavailable ({LAST_SNAPSHOT_FAILURE}); retrying",
                file=sys.stderr,
                flush=True,
            )
            if log:
                log.emit(
                    "api_degraded",
                    source="gate_snapshot",
                    reason="fetch_failed",
                    detail=LAST_SNAPSHOT_FAILURE,
                    consecutive=api_failures,
                )
            if api_failures >= MAX_CONSECUTIVE_API_FAILURES:
                _exit_unreachable(
                    f"{api_failures} consecutive failed polls ({LAST_SNAPSHOT_FAILURE})", log
                )
            _sleep_remaining_interval(poll_started, interval)
            continue
        api_failures = 0
        snapshot = gate.pr
        if snapshot.merge_pending and not queue_announced:
            # #1973: the first stderr line names queue mode.
            print("PR merge queue detected", file=sys.stderr)
            queue_announced = True
        if snapshot.head_sha != seen_head:
            print(
                f"NOTE  head moved {seen_head[:7]} -> {snapshot.head_sha[:7]}",
                file=sys.stderr,
            )
            if log:
                log.emit("head_moved", old=seen_head, new=snapshot.head_sha)
            seen_head = snapshot.head_sha
            idle_since = None
            unknown_polls = 0
            green_since = None
            last_wait_state = None
            ignored_cancelled_ids.clear()
        merge_fields: MergeFieldsWire = {
            "mergeable": snapshot.mergeable,
            "merge_state_status": snapshot.merge_state.to_wire(),
        }
        mergeability = parse_mergeability(snapshot.mergeable)
        if snapshot.state is not PRState.OPEN:
            print(f"PR-STATE  #{pr} state={snapshot.state.to_wire()}")
            if log:
                log.emit("pr_state", state=snapshot.state.to_wire(), head_sha=snapshot.head_sha)
            code = EXIT_GREEN if snapshot.state is PRState.MERGED else EXIT_PR_CLOSED
            label = "merged" if snapshot.state is PRState.MERGED else "closed"
            _exit_after_cancel(code, label, pr, repo, snapshot.head_sha, opts, log)
        if STALE_READS != stale_before:
            # Below the rate-limit reserve the session broker answered from
            # its cache: never judge (pass or fail) on data that old.
            print(
                "NOTE  check data is a cached copy (rate-limit reserve); waiting for fresh data",
                file=sys.stderr,
                flush=True,
            )
            if log:
                log.emit("api_degraded", source="broker", reason="stale_reads")
            _sleep_remaining_interval(poll_started, interval)
            continue

        # 1. Judge the head commit's checks. The REST check runs (every page)
        # are judged by the supersession rule; the rollup rows are the
        # fallback when that data is unavailable.
        verdict: Verdict | None = None
        waiting_green = None
        # The `CodeRabbit` status is the review gate below, not a CI check,
        # unless branch protection makes it one or it is the only thing that
        # reports on the head (#1332).
        coderabbit_in_rollup = any(_is_coderabbit_context(c.name) for c in gate.checks) or (
            gate.head_checks is not None
            and newest_coderabbit_status(gate.head_checks.statuses) is not None
        )
        checks = gate.checks
        ci_statuses = gate.head_checks.statuses if gate.head_checks is not None else []
        if not keep_coderabbit_status:
            other_checks = [c for c in checks if not _is_coderabbit_context(c.name)]
            other_statuses = [
                s
                for s in ci_statuses
                if not (isinstance(s, dict) and _is_coderabbit_context(s.get("context")))
            ]
            has_ci = (
                bool(other_checks)
                or bool(other_statuses)
                or (
                    gate.head_checks is not None
                    and bool(gate.head_checks.check_runs or gate.head_checks.workflow_runs)
                )
            )
            if has_ci:
                checks, ci_statuses = other_checks, other_statuses
        # Idle: nothing has registered on the head. Idle for the grace period
        # means nothing will.
        # Anything in the rollup (an external CI's status, a check app) means
        # checks do report here, so only a fully empty head is idle.
        idle = not gate.checks
        if gate.head_checks is not None:
            idle = (
                idle
                and not gate.head_checks.statuses
                and not any(
                    _is_head_workflow_run(r, snapshot.head_sha, snapshot.head_ref or None)
                    for r in gate.head_checks.workflow_runs
                )
            )
        if not idle:
            idle_since = None
        elif idle_since is None:
            idle_since = poll_started
        grace_elapsed = idle_since is not None and poll_started - idle_since >= no_checks_grace
        if gate.head_checks is not None:
            if max_queued is not None:
                _exit_if_queued_too_long(
                    gate.head_checks, snapshot, repo_for_protection, max_queued, log
                )
            verdict = judge_check_runs(
                gate.head_checks.check_runs,
                gate.head_checks.workflow_runs,
                snapshot.head_sha,
                required_names,
                statuses=ci_statuses,
                head_branch=snapshot.head_ref or None,
                require_re=require_re,
                runs_grace_elapsed=grace_elapsed,
                ignored_check_run_ids=ignored_cancelled_ids,
            )
            if (
                verdict.state is VerdictState.FAIL
                and verdict.cancellation_derived
                and repo_for_protection
            ):
                newly_ignored = _find_zero_step_cancelled_ids(verdict, repo_for_protection)
                if newly_ignored:
                    ignored_cancelled_ids.update(newly_ignored)
                    verdict = judge_check_runs(
                        gate.head_checks.check_runs,
                        gate.head_checks.workflow_runs,
                        snapshot.head_sha,
                        required_names,
                        statuses=ci_statuses,
                        head_branch=snapshot.head_ref or None,
                        require_re=require_re,
                        runs_grace_elapsed=grace_elapsed,
                        ignored_check_run_ids=ignored_cancelled_ids,
                    )
            checks = [j.as_check_row() for j in verdict.judgments]
        pending = [c for c in checks if _parse_bucket(c.bucket) is CheckBucket.PENDING]
        failing = [c for c in checks if _parse_bucket(c.bucket) in {CheckBucket.FAIL, CheckBucket.CANCEL}]
        counts = check_counts(checks)
        if counts["total"] == 0 and (verdict is None or verdict.state is VerdictState.PENDING):
            # A fresh push registers no checks for the first few seconds; an
            # empty rollup must read as "no data yet", never as green.
            if log:
                log.emit("checks", checks=counts, note="rollup_empty", **merge_fields)
            # ...unless nothing will ever register (#1418).
            if snapshot.head_sha not in no_checks_reasons:
                no_checks_reasons[snapshot.head_sha] = immediate_no_checks_reason(
                    repo_for_protection, snapshot
                )
            if mergeability is Mergeability.CONFLICTING or snapshot.merge_state is MergeState.DIRTY:
                _exit_conflict(pr, snapshot, log, merge_fields)
            immediate = no_checks_reasons[snapshot.head_sha]
            idle_for = poll_started - idle_since if idle_since is not None else 0.0
            if immediate and idle_for < NO_CHECKS_SETTLE_SEC:
                time.sleep(NO_CHECKS_SETTLE_SEC - idle_for)
                continue
            reason, active_run = _empty_rollup_exit_reason(
                immediate,
                grace_elapsed,
                required_names,
                require_re,
                repo_for_protection,
                snapshot,
                gate.head_checks,
            )
            if active_run:
                idle_since = None
            if reason:
                _exit_no_checks(reason, snapshot, required_names, require_re, log)
            _sleep_remaining_interval(poll_started, interval)
            continue
        if log:
            log.emit("checks", checks=counts, **merge_fields)
            elapsed = round(max(0.0, time.monotonic() - log.started_monotonic), 2)
            print(
                f"{elapsed:.2f} {counts['succeeded']} succeeded, "
                f"{counts['failed']} failed, {counts['pending']} pending",
                file=sys.stderr,
                flush=True,
            )

        if verdict is not None:
            if _act_on_verdict(verdict, pr, repo, repo_for_protection, snapshot, opts, log):
                # The head moved under a cancellation-derived verdict: drop
                # it and judge the new head on the next poll.
                _sleep_remaining_interval(poll_started, interval)
                continue
            failing = [j.as_check_row() for j in verdict.advisory_failing]
        else:
            # Rollup fallback: no REST check-run data this poll. The rollup
            # carries every run's checks on the head, including runs that
            # concurrency superseded, and names no run order, so it cannot
            # tell a stale aggregate's `failure` from a live one. A failure
            # verdict (and any cancel) comes only from `judge_check_runs`
            # (#1742): an unjudgeable required failure is a degraded poll.
            unjudged = [c for c in failing if _is_required(c, required_names, require_re)]
            if unjudged:
                unjudged_polls += 1
                why = "check runs unavailable; a rollup failure is never judged without them"
                print(
                    f"NOTE  {unjudged[0].name} reads {unjudged[0].state.to_wire() or 'failed'} in the "
                    f"rollup, but {why}; retrying",
                    file=sys.stderr,
                    flush=True,
                )
                if log:
                    log.emit(
                        "api_degraded",
                        source="head_checks",
                        reason="rollup_failure_unjudged",
                        check=unjudged[0].name,
                        consecutive=unjudged_polls,
                    )
                if unjudged_polls >= MAX_CONSECUTIVE_API_FAILURES:
                    _exit_unreachable(f"{unjudged_polls} consecutive polls: {why}", log)
                _sleep_remaining_interval(poll_started, interval)
                continue
        unjudged_polls = 0

        # A conflict never resolves by waiting (#1418).
        if mergeability is Mergeability.CONFLICTING or snapshot.merge_state is MergeState.DIRTY:
            _exit_conflict(pr, snapshot, log, merge_fields)

        if not coderabbit_probe_complete or recheck_coderabbit:
            probe = gate.coderabbit_probe or CodeRabbitProbe(CodeRabbitProbeState.DEGRADED, 0)
            if (
                probe.state is not CodeRabbitProbeState.DETECTED
                and gate.coderabbit is not None
                and (gate.coderabbit.actionable or gate.coderabbit.state is CodeRabbitState.SKIPPED)
            ):
                # Current-PR bot output is direct presence evidence even if
                # the historical five-PR sample degraded.
                probe = CodeRabbitProbe(CodeRabbitProbeState.DETECTED, probe.sampled_merged_prs)
            if log:
                log.emit(
                    "coderabbit",
                    coderabbit={
                        "state": probe.state.to_wire(),
                        "sampled_merged_prs": probe.sampled_merged_prs,
                    },
                )
            if probe.state is not CodeRabbitProbeState.DEGRADED:
                coderabbit_probe_complete = True
                review_state.coderabbit_enabled = probe.state is CodeRabbitProbeState.DETECTED

        observation = gate.coderabbit if review_state.coderabbit_enabled else None
        if review_state.update_prefetched(gate.human_review_ids, observation, log):
            print("REVIEW  new review activity")
            if log:
                log.emit("review_activity", state="actionable")
            _exit_after_cancel(
                EXIT_REVIEW_ACTIVITY, "review", pr, repo, snapshot.head_sha, opts, log
            )

        # CI and review state came from the same GraphQL response. Only when
        # CodeRabbit is active does green make one more request: the head
        # commit's `CodeRabbit` status (#1332).
        checks_green = (
            verdict.state is VerdictState.PASS
            if verdict is not None
            else _rollup_checks_green(checks, pending, required_names, require_re)
        )
        # #1973: GitHub reports `mergeable: UNKNOWN` for every queued PR, so
        # the bounded-UNKNOWN conflict rule does not apply to one; the queue
        # decides, and `_exit_green` follows it to the merge or ejection.
        queued = snapshot.merge_pending
        unknown_polls = (
            unknown_polls + 1
            if checks_green and mergeability is Mergeability.UNKNOWN and not queued
            else 0
        )
        if unknown_polls >= MERGEABLE_UNKNOWN_MAX_POLLS:
            print(
                f"CONFLICT  #{pr} checks green but mergeable stayed UNKNOWN for "
                f"{unknown_polls} polls (mergeStateStatus={snapshot.merge_state.to_wire()})"
            )
            _finish_exit(EXIT_CONFLICT, "mergeable_unknown", log, **merge_fields)
        if not checks_green:
            green_since = None
            last_wait_state = None
        if checks_green and (mergeability is Mergeability.MERGEABLE or queued):
            coderabbit_note: str | None = "absent"
            if (review_state.coderabbit_enabled or coderabbit_in_rollup) and (
                coderabbit_suppressed is None
            ):
                coderabbit_suppressed = fetch_coderabbit_suppressed(
                    repo_for_protection, snapshot.base_ref
                )
            if coderabbit_suppressed:
                coderabbit_note = "suppressed"
            elif review_state.coderabbit_enabled or coderabbit_in_rollup:
                # CodeRabbit gate (#1332): wait for the head commit's review
                # (`--coderabbit-wait`, default 900; 0 opts out).
                if green_since is None:
                    green_since = poll_started
                waited = poll_started - green_since
                # The cap is the review's own budget, not this watch's
                # --timeout: a watch that ends first exits 4 (watch again), so
                # a short chaperone watch never merges around the review.
                wait_cap = float(max(0, coderabbit_wait))
                read_ok, status = fetch_coderabbit_status(repo_for_protection, snapshot.head_sha)
                age = coderabbit_status_age(status) if read_ok else None
                if age is not None:
                    waited = max(waited, age)
                else:
                    # No age to share across watches (unreadable status or no
                    # `created_at`): bound the wait by this watch so re-watches
                    # cannot loop on exit 4 forever.
                    wait_cap = min(wait_cap, max(0.0, deadline - interval - green_since))
                coderabbit_note = coderabbit_gate_note(read_ok, status, waited, wait_cap)
                if (
                    parse_coderabbit_outcome(coderabbit_note) in (
                        CodeRabbitOutcome.COMPLETED,
                        CodeRabbitOutcome.RATE_LIMITED,
                        CodeRabbitOutcome.SKIPPED,
                    )
                    and last_wait_state is not None
                    and confirm_head != snapshot.head_sha
                ):
                    # The review just finished while we waited; its threads may
                    # have posted after this poll's review read. Poll once more
                    # so they are seen (exit 2) before going green.
                    confirm_head = snapshot.head_sha
                    waiting_green = WaitingGreen(failing, counts)
                elif coderabbit_note is None:
                    wait_state = (
                        "pending" if status is not None else ("absent" if read_ok else "unreadable")
                    )
                    if wait_state != last_wait_state:
                        print(
                            f"WAIT  CI green; CodeRabbit {wait_state} on "
                            f"{snapshot.head_sha[:7]} (up to {int(wait_cap)}s)",
                            file=sys.stderr,
                            flush=True,
                        )
                        if log:
                            log.emit(
                                "coderabbit_wait",
                                state=wait_state,
                                head_sha=snapshot.head_sha,
                                waited_sec=round(waited, 2),
                                wait_cap_sec=round(wait_cap, 2),
                            )
                        last_wait_state = wait_state
                    waiting_green = WaitingGreen(failing, counts)
            if STALE_READS != stale_before:
                # The CodeRabbit reads above came from the broker's cache:
                # green waits for a poll that read fresh data.
                if log:
                    log.emit("api_degraded", source="broker", reason="stale_reads")
                _sleep_remaining_interval(poll_started, interval)
                continue
            if waiting_green is None:
                _exit_green(
                    pr,
                    repo,
                    snapshot.head_sha,
                    opts,
                    log,
                    failing,
                    counts,
                    coderabbit=coderabbit_note,
                    merge_pending=snapshot.merge_pending,
                )

        try:
            emit_progress_report(pr, repo, snapshot, checks)
        except Exception as exc:
            print(f"NOTE  progress report failed: {exc}", file=sys.stderr)

        # A grace period, a mergeability count, a CodeRabbit wait or a queue
        # limit is counted in polls or judged at poll time: keep polling at
        # the interval. Otherwise block on the broker until something
        # changes.
        armed = (
            idle_since is not None
            or unknown_polls > 0
            or waiting_green is not None
            or max_queued is not None
        )
        _await_next_poll(
            None if armed else subscription,
            broker_watch_keys(repo_for_protection, pr, snapshot.head_sha),
            poll_started,
            interval,
            deadline,
            log,
        )

ENQUEUE_WHEN_READY = False

MAX_ENQUEUES = 3

LAND_WHEN_READY = False

MERGE_METHOD: str | None = None  # explicit --merge-method; None = choose

_STRATEGY_CACHE: dict[StrategyKey, Strategy | None] = {}

FOLLOW: FollowBudget = FollowBudget(20, 0.0)

MERGE_WAIT = True

EXPLICIT_MERGE_WAIT = False

KEEP_BRANCH = False

KEEP_BRANCH_LABEL = "keep-branch"

RETIRE_LOCAL_COMMAND = '"$CLUD_EXE" gc branches --retire'

ENABLE_DELETE_ON_MERGE = "gh api -X PATCH repos/{repo} -F delete_branch_on_merge=true"

def _env_int(name: str, default: int) -> int:
    raw = os.environ.get(name, "").strip()
    try:
        return int(raw) if raw else default
    except ValueError:
        return default

def main(argv: list[str] | None = None) -> int:
    global FOLLOW, MERGE_WAIT, EXPLICIT_MERGE_WAIT, QUIET, ENQUEUE_WHEN_READY, MAX_ENQUEUES
    global LAND_WHEN_READY, MERGE_METHOD, KEEP_BRANCH
    ns = parse_args(argv if argv is not None else sys.argv[1:])
    QUIET = ns.quiet
    if ns.triggers_for_base is not None:
        return _print_triggers(ns.repo, ns.triggers_for_base)
    opts = _resolve_cancel_options(ns)
    first, second = resolve_pr_selector(ns.pr, ns.repo)
    if not isinstance(first, str) or not isinstance(second, int):
        print(f"UNRESOLVED  {second}", file=sys.stderr)
        return first if isinstance(first, int) else EXIT_GITHUB_UNREACHABLE
    repo, pr_number = first, second
    log = WatchLog.create(pr_number, repo)
    # Honor an env override for testing.
    if _env_is_one(EnvKey.CLUD_PR_MERGE_WATCH_DRY_RUN):
        print(
            f"DRY-RUN pr={pr_number} repo={repo} "
            f"timeout={ns.timeout} "
            f"require={ns.require or 'branch-protection'} cancel_on={sorted(opts.on)}"
        )
        log.emit("dry_run", timeout=ns.timeout, cancel_on=sorted(opts.on))
        log.emit("EXIT", code=EXIT_GREEN, reason="dry_run")
        log.close()
        return EXIT_GREEN
    install_kill_handlers()
    try:
        deadline = time.monotonic() + ns.timeout
        if _ghd_eligible(ns, opts):
            delegated = _ghd_watch(repo, pr_number, deadline, log)
            if delegated is not None:
                return delegated
            if time.monotonic() >= deadline:
                _finish_exit(EXIT_TIMEOUT, "timeout", log)
        FOLLOW = FollowBudget(ns.interval, deadline)
        MERGE_WAIT = ns.merge_wait
        LAND_WHEN_READY = ns.land_when_ready
        MERGE_METHOD = ns.merge_method
        EXPLICIT_MERGE_WAIT = ns.until == "merged" or LAND_WHEN_READY
        ENQUEUE_WHEN_READY = ns.enqueue_when_ready
        MAX_ENQUEUES = ns.max_enqueues
        KEEP_BRANCH = ns.keep_branch
        if EXPLICIT_MERGE_WAIT:
            return follow_merge(pr_number, repo, log)
        code = watch(
            WatchConfig(
                pr=pr_number,
                repo=repo,
                interval=ns.interval,
                timeout=max(0, math.ceil(deadline - time.monotonic())),
                require_pattern=ns.require,
                opts=opts,
                log=log,
                no_checks_grace=ns.no_checks_grace,
                max_queued=ns.max_queued,
                coderabbit_wait=ns.coderabbit_wait,
                broker_wait=ns.broker_wait,
            )
        )
    except WatchKilled as killed:
        print(f"KILLED  {killed}", file=sys.stderr)
        _finish_exit(killed.code, "killed", log, signal=killed.signum)
        return killed.code
    return _close_log(code, log)

def _close_log(code: int, log: WatchLog) -> int:
    if not log.closed:
        log.emit("EXIT", code=code, reason="return")
        log.close()
    return code


for _sib in _SIBLING_MODS:
    _sib.bind_host(sys.modules[__name__])


if __name__ == "__main__":
    sys.exit(main())
