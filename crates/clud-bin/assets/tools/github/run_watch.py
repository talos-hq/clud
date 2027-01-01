#!/usr/bin/env -S uv run --script
# /// script
# requires-python = ">=3.11"
# dependencies = [
#   "running-process==4.10.1",
# ]
# ///
# managed-by: clud
"""run_watch.py — wait on one GitHub Actions run that has no PR (#1941).

Usage:
  run_watch.py <run-id> [--repo OWNER/REPO] [--timeout SECS]
               [--interval SECS] [--cancel] [--wait-complete]

The sanctioned waiter for a `workflow_dispatch`, `schedule` or `push` run,
which `pr_merge_watch.py` cannot reach because it takes a PR. Start it once
in the background and wait for its exit; it reports failed jobs and a job
count when the run settles.

Fails fast by default: the first job that concludes failure, cancelled (with
at least one step run; GitHub concurrency-group cancellations with 0 steps
run are ignored, #3008) or timed_out ends the watch, naming the first three
failed jobs, their failed step(s) and the tail of each failed-step log (40
lines of at most 300 chars). `--cancel` then also cancels the rest of the run.
Pass `--wait-complete` (alias `--until-completed`) to wait until the run's
`status` is `completed` even if an individual job failed or was cancelled, so
an agent can wait for a run to settle and become rerunnable without writing a
hand-rolled wait loop.
`--interval` is clamped to at least 30 seconds to spare the API rate limit.

Run through clud's `tool run` subcommand:
  "$CLUD_EXE" tool run github/run_watch.py -- 38310141872 --repo OWNER/REPO

Exit codes:
  0    the run concluded success (or skipped/neutral)
  1    a job failed, or the run concluded failure/cancelled/timed_out
  3    gh could not read the run
  64   usage error
  124  timed out while the run was still in progress (resumable: re-run with
       the same arguments)
"""

from __future__ import annotations

import argparse
import json
import os
import shlex
import sys
import time
from collections.abc import Sequence
from dataclasses import dataclass, replace
from enum import Enum
from typing import NamedTuple, TypeAlias, TypedDict
from urllib.parse import urlparse

from running_process import PIPE, RunningProcess, TimeoutExpired


class RunStatus(Enum):
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    COMPLETED = "completed"
    WAITING = "waiting"
    PENDING = "pending"
    REQUESTED = "requested"
    OTHER = "other"


class ConclusionKind(Enum):
    SUCCESS = "success"
    NEUTRAL = "neutral"
    SKIPPED = "skipped"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    STALE = "stale"
    OTHER = "other"


class EvalState(Enum):
    FAILED = "failed"
    PENDING = "pending"
    SUCCESS = "success"


class StepEvidence(Enum):
    """What a job record says about whether any of its steps ran."""

    NONE_RAN = "none_ran"
    RAN = "ran"
    UNKNOWN = "unknown"


_VALID_RUN_STATUSES = frozenset(
    {
        RunStatus.QUEUED,
        RunStatus.IN_PROGRESS,
        RunStatus.COMPLETED,
        RunStatus.WAITING,
        RunStatus.PENDING,
        RunStatus.REQUESTED,
    }
)
_FAILED_CONCLUSIONS = frozenset(
    {
        ConclusionKind.FAILURE,
        ConclusionKind.CANCELLED,
        ConclusionKind.TIMED_OUT,
        ConclusionKind.STARTUP_FAILURE,
        ConclusionKind.ACTION_REQUIRED,
        ConclusionKind.STALE,
    }
)
_GREEN_CONCLUSIONS = frozenset(
    {ConclusionKind.SUCCESS, ConclusionKind.NEUTRAL, ConclusionKind.SKIPPED}
)
_KNOWN_CONCLUSIONS = _FAILED_CONCLUSIONS | _GREEN_CONCLUSIONS


# GitHub's own text: read through `parse_*`, printed back unchanged.
WireSpelling: TypeAlias = str


# GitHub documents are unvalidated: `validate_page` and `fetch` check the fields
# a verdict depends on, and every other reader tolerates a missing one.
class StepWire(TypedDict, total=False):
    name: str
    status: WireSpelling | None
    conclusion: WireSpelling | None
    started_at: str | None
    startedAt: str | None


class JobWire(TypedDict, total=False):
    """A job from the REST page (snake_case) or `gh run view` (camelCase)."""

    id: int
    databaseId: int
    name: str | None
    status: WireSpelling | None
    conclusion: WireSpelling | None
    steps: list[StepWire] | None
    started_at: str | None
    startedAt: str | None
    completed_at: str | None
    completedAt: str | None


class RunReplyWire(TypedDict, total=False):
    status: WireSpelling | None
    conclusion: WireSpelling | None
    run_attempt: int
    attempt: int
    html_url: str | None
    url: str | None
    event: str | None


class JobPageWire(TypedDict, total=False):
    total_count: int
    jobs: list[JobWire]


class ApiReplyWire(RunReplyWire, JobPageWire):
    """One REST document: a workflow run or a page of its jobs."""


class RepoViewWire(TypedDict):
    nameWithOwner: str
    url: str


def parse_api_reply(body: str) -> ApiReplyWire:
    return json.loads(body)


def parse_repo_view(text: str) -> RepoViewWire:
    return json.loads(text)


def parse_run_status(raw: object) -> RunStatus:
    if not isinstance(raw, str):
        return RunStatus.OTHER
    lowered = raw.lower()
    for member in RunStatus:
        if member is not RunStatus.OTHER and member.value == lowered:
            return member
    return RunStatus.OTHER


def parse_conclusion_kind(raw: object) -> ConclusionKind:
    for member in ConclusionKind:
        if member is not ConclusionKind.OTHER and member.value == raw:
            return member
    return ConclusionKind.OTHER


def parse_run_attempt(data: RunReplyWire) -> int | None:
    val = data.get("run_attempt") if "run_attempt" in data else data.get("attempt")
    return val if isinstance(val, int) and not isinstance(val, bool) else None


def parse_is_github_com(hostname: str) -> bool:
    return hostname == "github.com"


@dataclass(frozen=True)
class Job:
    job_id: int | None
    name: str
    status: RunStatus
    # False: GitHub sent no status text at all, so the record is malformed.
    has_status: bool
    conclusion: ConclusionKind
    conclusion_text: str
    evidence: StepEvidence
    failed_steps: tuple[str, ...] = ()


@dataclass(frozen=True)
class Run:
    """The run snapshot every verdict is computed from."""

    status: RunStatus
    status_text: str | None
    conclusion: ConclusionKind
    conclusion_text: str
    attempt: int | None = None
    url: str = ""
    event: str = ""
    jobs: tuple[Job, ...] = ()


def _parse_step_ran(step: StepWire) -> bool:
    if not isinstance(step, dict):
        return False
    status = str(step.get("status") or "").lower()
    if status and parse_run_status(status) is not RunStatus.QUEUED:
        return True
    return bool(step.get("conclusion") or step.get("started_at") or step.get("startedAt"))


def parse_step_evidence(job: JobWire) -> StepEvidence:
    """Read the step list or, when the record has none, the job's start and end times."""
    if "steps" in job:
        steps = job.get("steps")
        none_ran = steps is None or (
            isinstance(steps, list) and not any(_parse_step_ran(s) for s in steps)
        )
        return StepEvidence.NONE_RAN if none_ran else StepEvidence.RAN
    if "started_at" in job or "startedAt" in job:
        started = job.get("started_at") if "started_at" in job else job.get("startedAt")
        completed = job.get("completed_at") if "completed_at" in job else job.get("completedAt")
        none_ran = started is None or (
            isinstance(started, str) and bool(started) and started == completed
        )
        return StepEvidence.NONE_RAN if none_ran else StepEvidence.RAN
    return StepEvidence.UNKNOWN


def parse_failed_steps(job: JobWire) -> tuple[str, ...]:
    """Names of the steps in `job` that concluded badly."""
    steps = job.get("steps")
    return tuple(
        str(step.get("name", "?"))
        for step in (steps if isinstance(steps, list) else [])
        if isinstance(step, dict)
        and parse_conclusion_kind(step.get("conclusion")) in _FAILED_CONCLUSIONS
    )


def parse_job(raw: JobWire) -> Job:
    # The REST jobs page carries `id`; `gh run view --json jobs` says `databaseId`.
    job_id = raw.get("id") if "id" in raw else raw.get("databaseId")
    conclusion = raw.get("conclusion")
    return Job(
        job_id=job_id if isinstance(job_id, int) and not isinstance(job_id, bool) else None,
        name=str(raw.get("name") or "?"),
        status=parse_run_status(raw.get("status")),
        has_status=isinstance(raw.get("status"), str),
        conclusion=parse_conclusion_kind(conclusion),
        conclusion_text=str(conclusion or "?"),
        evidence=parse_step_evidence(raw),
        failed_steps=parse_failed_steps(raw),
    )


def parse_run(data: ApiReplyWire) -> Run:
    """A run document; its `jobs` are there only in `gh run view --json` output."""
    status, conclusion = data.get("status"), data.get("conclusion")
    return Run(
        status=parse_run_status(status),
        status_text=status,
        conclusion=parse_conclusion_kind(conclusion),
        conclusion_text="" if conclusion is None else str(conclusion),
        attempt=parse_run_attempt(data),
        url=data.get("html_url") or data.get("url") or "",
        event=data.get("event") or "",
        jobs=tuple(parse_job(job) for job in data.get("jobs") or []),
    )


@dataclass(frozen=True)
class EtagEntry:
    etag: str
    data: ApiReplyWire


class GhOutput(NamedTuple):
    code: int
    stdout: str
    stderr: str


class RunEvaluation(NamedTuple):
    state: EvalState
    failed: list[Job]


@dataclass(frozen=True)
class ValidatedPage:
    total_count: int
    jobs: list[Job]


@dataclass(frozen=True)
class JobPagesResult:
    jobs: list[Job] | None
    detail: str


class _RepoTarget(NamedTuple):
    hostname: str | None
    owner_repo: str


class _ParsedHttp(NamedTuple):
    body: str | None
    etag: str | None
    replay: ApiReplyWire | None
    failed: bool


class _HeaderMap(dict[str, str]):
    """HTTP response header mapping."""


class _TerminalRunMap(dict[str, Run]):
    """Cache of completed workflow run metadata keyed by `repo:run_id`."""


GH_TIMEOUT = 60.0
EXIT_OK = 0
EXIT_FAILED = 1
EXIT_GH = 3
EXIT_USAGE = 64
EXIT_TIMEOUT = 124
PAGE_SIZE = 30
MAX_PAGES = 200
MAX_TERMINAL_CACHE = 64
MAX_RATE_LIMIT_BACKOFF = 300.0
_ETAGS: dict[str, EtagEntry] = {}
_TERMINAL_RUNS: _TerminalRunMap = _TerminalRunMap()
_RATE_LIMIT_UNTIL: float = 0.0
_RATE_LIMIT_STREAK: int = 0
_WATCH_DEADLINE: float | None = None
MIN_INTERVAL = 30.0
LOG_TAIL_LINES = 40
LOG_LINE_CHARS = 300
MAX_FAILED_REPORTS = 3


def gh(*args: str) -> GhOutput:
    """Run gh; return (exit code, stdout, stderr)."""
    timeout = GH_TIMEOUT
    if _WATCH_DEADLINE is not None and args[:2] != ("run", "cancel"):
        timeout = min(timeout, _WATCH_DEADLINE - time.monotonic())
        if timeout <= 0:
            return GhOutput(124, "", "watch deadline expired")
    try:
        # stderr=PIPE: running-process merges stderr into stdout otherwise (#1175).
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
        return GhOutput(124, "", f"gh {shlex.join(args)} timed out after {timeout:g}s")
    except OSError as exc:
        return GhOutput(127, "", f"could not start gh: {exc}")
    return GhOutput(res.returncode, res.stdout or "", res.stderr or "")


def is_zero_step_cancelled(job: Job) -> bool:
    """True when GitHub cancelled a job before any step ran (#3008)."""
    return (
        job.status is RunStatus.COMPLETED
        and job.conclusion is ConclusionKind.CANCELLED
        and job.evidence is StepEvidence.NONE_RAN
    )


def is_failed_job(job: Job) -> bool:
    return (
        job.status is RunStatus.COMPLETED
        and job.conclusion in _FAILED_CONCLUSIONS
        and not is_zero_step_cancelled(job)
    )


def evaluate(run: Run, *, wait_complete: bool = False) -> RunEvaluation:
    """Pure: classify one `gh run view --json status,conclusion,jobs` sample.

    Returns `(FAILED, failed_jobs)` as soon as any real job failed (ignoring
    0-step GitHub concurrency-group cancellations), even while others still
    run — unless `wait_complete=True`, which keeps returning `(PENDING, [])`
    until the run is completed; `(SUCCESS, [])` when the run
    completed cleanly; `(FAILED, [])` when the run itself concluded badly
    with no failed job to name; otherwise `(PENDING, [])`.
    """
    failed = [job for job in run.jobs if is_failed_job(job)]
    if not wait_complete and failed:
        return RunEvaluation(EvalState.FAILED, failed)
    if run.status is not RunStatus.COMPLETED:
        return RunEvaluation(EvalState.PENDING, [])
    if failed:
        return RunEvaluation(EvalState.FAILED, failed)
    if run.conclusion in _FAILED_CONCLUSIONS:
        return RunEvaluation(EvalState.FAILED, [])
    if run.conclusion in _GREEN_CONCLUSIONS:
        return RunEvaluation(EvalState.SUCCESS, [])
    return RunEvaluation(EvalState.PENDING, [])


def render_jobs(jobs: Sequence[Job]) -> str:
    failed = [job for job in jobs if is_failed_job(job)]
    lines = [f"  {len(jobs)} jobs observed; {len(failed)} failed"]
    for job in failed[:8]:
        lines.append(f"  {job.conclusion_text[:24]:<12} {_printable(job.name, 160)}")
    if len(failed) > 8:
        lines.append(f"  {len(failed) - 8} additional failed jobs omitted; inspect the run URL")
    return "\n".join(lines)


def _printable(text: str, limit: int) -> str:
    """Pure: `text` cut to `limit` chars with control characters replaced."""
    return "".join(char if char.isprintable() else "?" for char in text[:limit])


def log_tail(log: str, lines: int = LOG_TAIL_LINES) -> str:
    """Pure: the last `lines` non-empty lines of a `--log-failed` dump, each bounded."""
    kept = [line for line in log.splitlines() if line.strip()]
    return "\n".join(_printable(line, LOG_LINE_CHARS) for line in kept[-lines:])


def report_failed_job(job: Job, repo: str | None) -> None:
    """Print a failed job's failed steps and the tail of its failed-step log."""
    steps = [_printable(step, 160) for step in job.failed_steps]
    print(f"FAILED job: {_printable(job.name, 160)}")
    print(f"  failed step(s): {', '.join(steps) if steps else '(none reported)'}")
    if not job.job_id:
        return
    repo_args = ["--repo", repo] if repo else []
    code, out, err = gh("run", "view", "--job", str(job.job_id), "--log-failed", *repo_args)  # ci-lint: allow GHAPI-001 terminal-only failed-step log fetch on exit
    tail = log_tail(out) if code == 0 else ""
    if tail:
        print(f"  --- last {LOG_TAIL_LINES} lines of the failed-step log ---")
        print(tail)
    else:
        reason = _printable(err.strip(), LOG_LINE_CHARS) or f"gh exit {code}"
        print(f"  (failed-step log unavailable: {reason})")


class _UsageParser(argparse.ArgumentParser):
    def error(self, message: str) -> None:  # type: ignore[override]
        self.print_usage(sys.stderr)
        sys.stderr.write(f"run_watch.py: error: {message}\n")
        sys.exit(EXIT_USAGE)


def parse_args(argv: list[str]) -> argparse.Namespace:
    p = _UsageParser(prog="run_watch.py", description=(__doc__ or "").splitlines()[0])
    p.add_argument("run_id", type=int)
    p.add_argument("--repo", default=None)
    p.add_argument("--timeout", type=float, default=3300.0)
    p.add_argument("--interval", type=float, default=30.0)
    p.add_argument("--cancel", action="store_true", help="cancel the run on the first failed job")
    p.add_argument(
        "--wait-complete",
        "--until-completed",
        dest="wait_complete",
        action="store_true",
        help="wait until the run status is completed even when a job fails or is cancelled (#3008)",
    )
    ns = p.parse_args(argv)
    ns.interval = max(MIN_INTERVAL, ns.interval)
    return ns


def _parse_repo_target(repo: str) -> _RepoTarget:
    """Split an optional GitHub Enterprise hostname prefix from `owner/repo`."""
    parts = repo.split("/")
    if len(parts) == 3:
        return _RepoTarget(parts[0], "/".join(parts[1:]))
    return _RepoTarget(None, repo)


def parse_rate_limited(code: int, lower_headers: _HeaderMap, text: str) -> bool:
    """Whether a response's HTTP code, headers or text say it was rate limited."""
    remaining = lower_headers.get("x-ratelimit-remaining", "")
    low_text = text.lower()
    return (
        code == 429
        or (code == 403 and (remaining == "0" or "rate limit" in low_text))
        or "rate limit exceeded" in low_text
        or "secondary rate limit" in low_text
    )


def _record_rate_limit_backoff(status: int, headers: _HeaderMap, err: str, body: str = "") -> bool:
    """Detect HTTP 403/429 rate-limit signals and advance bounded backoff."""
    global _RATE_LIMIT_UNTIL, _RATE_LIMIT_STREAK
    lower_headers = _HeaderMap((k.lower(), v.strip()) for k, v in headers.items())
    if not parse_rate_limited(status, lower_headers, f"{err}\n{body}"):
        return False
    _RATE_LIMIT_STREAK += 1
    retry_after = lower_headers.get("retry-after", "")
    if retry_after.isdigit():
        delay = min(MAX_RATE_LIMIT_BACKOFF, max(MIN_INTERVAL, float(retry_after)))
    else:
        delay = min(MAX_RATE_LIMIT_BACKOFF, MIN_INTERVAL * (2 ** min(_RATE_LIMIT_STREAK - 1, 4)))
    _RATE_LIMIT_UNTIL = max(_RATE_LIMIT_UNTIL, time.monotonic() + delay)
    sys.stderr.write(f"run_watch: GitHub API rate limit hit; backing off {delay:.0f}s\n")
    return True


def _clear_rate_limit_backoff() -> None:
    global _RATE_LIMIT_STREAK, _RATE_LIMIT_UNTIL
    _RATE_LIMIT_STREAK = 0
    _RATE_LIMIT_UNTIL = 0.0


def _cache_terminal_run(cache_key: str, run: Run) -> None:
    if run.status is not RunStatus.COMPLETED:
        return
    if run.conclusion not in _KNOWN_CONCLUSIONS:
        return
    if len(_TERMINAL_RUNS) >= MAX_TERMINAL_CACHE and cache_key not in _TERMINAL_RUNS:
        oldest = next(iter(_TERMINAL_RUNS))
        _TERMINAL_RUNS.pop(oldest, None)
    _TERMINAL_RUNS[cache_key] = run


def _parse_http_response(out: str, cached: EtagEntry | None, err: str) -> _ParsedHttp:
    """Parse HTTP headers/body from `gh api -i`; returns (body, etag, replay, failed)."""
    header, _, body = out.replace("\r\n", "\n").partition("\n\n")
    lines = header.splitlines()
    parts = lines[0].split()
    status = int(parts[1]) if len(parts) > 1 and parts[1].isdigit() else 0
    headers = _HeaderMap(line.split(":", 1) for line in lines[1:] if ":" in line)
    if status == 304 and cached:
        _clear_rate_limit_backoff()
        return _ParsedHttp(None, None, cached.data, False)
    if status in (403, 429) and _record_rate_limit_backoff(status, headers, err, body):
        return _ParsedHttp(None, None, None, True)
    if status != 200:
        return _ParsedHttp(None, None, None, True)
    etag = next((v.strip() for k, v in headers.items() if k.lower() == "etag"), None)
    return _ParsedHttp(body, etag, None, False)


def _decode_api_response(
    cache_key: str,
    broker: bool,
    cached: EtagEntry | None,
    result: GhOutput,
) -> ApiReplyWire | None:
    code, out, err = result
    if "clud: gh read broker: rate-limit reserve" in err:
        return None
    if not broker and out.startswith("HTTP/"):
        body, etag, replay, failed = _parse_http_response(out, cached, err)
        if replay is not None:
            return replay
        if failed or body is None:
            return None
    else:
        body, etag = out, None
        if code != 0 and _record_rate_limit_backoff(403, _HeaderMap(), err, body):
            return None
    if code != 0:
        sys.stderr.write(f"run_watch: REST page unavailable: {err.strip()[:300]}\n")
        return None
    try:
        data = parse_api_reply(body)
    except json.JSONDecodeError:
        return None
    _clear_rate_limit_backoff()
    if etag:
        _ETAGS[cache_key] = EtagEntry(etag, data)
    return data


def parse_env_flag(value: str | None) -> bool:
    if value is None:
        return False
    try:
        from clud._env import flag_value
    except ImportError:
        return value.strip().lower() in {"1", "true", "yes", "on"}  # env-flag-ok: standalone PEP 723 tool fallback mirroring clud._env
    return flag_value(value)


def api_get(path: str, hostname: str | None = None) -> ApiReplyWire | None:
    """Fetch one conditional REST page, using the session broker when present."""
    broker = parse_env_flag(os.environ.get("CLUD_GH_READ_BROKER")) and bool(
        os.environ.get("CLUD_GH_SHIM_TARGET")
    )
    cache_key = f"{hostname or 'github.com'}:{path}"
    cached = _ETAGS.get(cache_key)
    api_args = [path] if broker else ["-i", path]
    if hostname:
        api_args += ["--hostname", hostname]
    if not broker and cached:
        api_args += ["-H", f"If-None-Match: {cached.etag}"]
    return _decode_api_response(cache_key, broker, cached, gh("api", *api_args))


def run_metadata(run_id: int, repo: str | None) -> Run | None:
    """Read workflow run metadata via conditional brokered REST GET (`GHAPI-001`)."""
    resolved_repo = repo or resolve_repo()
    if not resolved_repo:
        return None
    cache_key = f"{resolved_repo}:{run_id}"
    cached_terminal = _TERMINAL_RUNS.get(cache_key)
    if cached_terminal is not None:
        return cached_terminal
    hostname, owner_repo = _parse_repo_target(resolved_repo)
    path = f"repos/{owner_repo}/actions/runs/{run_id}"
    data = api_get(path, hostname) if hostname else api_get(path)
    if not isinstance(data, dict):
        return None
    run = parse_run(data)
    _cache_terminal_run(cache_key, run)
    return run


def valid_job(job: Job, seen: set[int]) -> bool:
    """Validate each job before accepting a page into the snapshot."""
    if job.job_id is None or job.job_id in seen or not job.has_status:
        return False
    if job.status is RunStatus.COMPLETED and job.conclusion not in _KNOWN_CONCLUSIONS:
        return False
    seen.add(job.job_id)
    return True


def parse_job_page(data: JobPageWire | None) -> ValidatedPage | None:
    """One page of jobs; None when its count or a record is malformed."""
    if not isinstance(data, dict):
        return None
    count, batch = data.get("total_count"), data.get("jobs")
    if not isinstance(batch, list) or any(not isinstance(job, dict) for job in batch):
        return None
    if not isinstance(count, int) or isinstance(count, bool) or count < 0:
        return None
    return ValidatedPage(count, [parse_job(job) for job in batch])


def validate_page(
    data: JobPageWire | None, expected: int | None, seen: set[int]
) -> ValidatedPage | None:
    """Reject malformed, oversized, duplicate, or changing job pages."""
    page = parse_job_page(data)
    if page is None or len(page.jobs) > PAGE_SIZE:
        return None
    if expected is not None and page.total_count != expected:
        return None
    return page if all(valid_job(job, seen) for job in page.jobs) else None


def job_pages(
    repo: str, run_id: int, attempt: int, *, wait_complete: bool = False
) -> JobPagesResult:
    """Retrieve every page for one exact attempt; fail closed on partial data."""
    parts = repo.split("/")
    hostname = parts[0] if len(parts) == 3 else None
    if hostname:
        repo = "/".join(parts[1:])
    jobs: list[Job] = []
    seen: set[int] = set()
    expected: int | None = None
    for page in range(1, MAX_PAGES + 1):
        path = (
            f"repos/{repo}/actions/runs/{run_id}/attempts/{attempt}/jobs"
            f"?per_page={PAGE_SIZE}&page={page}"
        )
        data = api_get(path, hostname) if hostname else api_get(path)
        result = validate_page(data, expected, seen)
        if result is None:
            return JobPagesResult(None, f"job page {page} unavailable, invalid, or inconsistent")
        expected, batch = result.total_count, result.jobs
        jobs.extend(batch)
        if len(jobs) > expected:
            return JobPagesResult(None, "job pages exceed the declared count")
        # A confirmed failure is conclusive even when later pages are unavailable.
        if not wait_complete and any(is_failed_job(job) for job in batch):
            return JobPagesResult(jobs, "")
        if len(jobs) == expected:
            return JobPagesResult(jobs, "")
        if len(batch) != PAGE_SIZE:
            return JobPagesResult(None, "job pages are incomplete")
    return JobPagesResult(None, "job page limit exceeded")


def resolve_repo() -> str | None:
    """Discover the repository and retain its GitHub Enterprise authority."""
    code, out, _ = gh("repo", "view", "--json", "nameWithOwner,url")
    if code != 0:
        return None
    try:
        data = parse_repo_view(out)
        owner_repo = data["nameWithOwner"]
        parsed_url = urlparse(data["url"])
        hostname = parsed_url.hostname
        if not isinstance(owner_repo, str) or owner_repo.count("/") != 1 or not hostname:
            return None
        if parsed_url.port is not None:
            hostname = f"{hostname}:{parsed_url.port}"
    except (json.JSONDecodeError, KeyError, TypeError, ValueError):
        return None
    return owner_repo if parse_is_github_com(hostname) else f"{hostname}/{owner_repo}"


def fetch(run_id: int, repo: str | None, *, wait_complete: bool = False) -> Run | None:
    """Read a complete, internally consistent snapshot of the current attempt."""
    repo = repo or resolve_repo()
    if not repo:
        return None
    run = run_metadata(run_id, repo)
    attempt = run.attempt if run else None
    if not run or attempt is None or attempt < 1:
        return None
    if run.status not in _VALID_RUN_STATUSES:
        return None
    if wait_complete and run.status is not RunStatus.COMPLETED:
        return run
    pages = job_pages(repo, run_id, attempt, wait_complete=wait_complete)
    jobs, reason = pages.jobs, pages.detail
    if jobs is None:
        sys.stderr.write(
            f"run_watch: run {run_id} attempt {attempt} "
            f"status={run.status_text}: {reason}; retrying\n"
        )
        return None
    after = run_metadata(run_id, repo)
    if not after or after.attempt != attempt or after.status not in _VALID_RUN_STATUSES:
        return None
    confirmed_failure = not wait_complete and any(is_failed_job(job) for job in jobs)
    if not confirmed_failure:
        if (after.status_text, after.conclusion_text) != (run.status_text, run.conclusion_text):
            return None
        if after.status is RunStatus.COMPLETED and any(
            job.status is not RunStatus.COMPLETED for job in jobs
        ):
            return None
    return replace(after, jobs=tuple(jobs))


def report_terminal(
    run_id: int,
    repo: str | None,
    cancel_requested: bool,
    run: Run,
    *,
    wait_complete: bool = False,
) -> int | None:
    """Report a conclusive snapshot, optionally cancelling a failed active run."""
    state, failed = evaluate(run, wait_complete=wait_complete)
    if state is EvalState.PENDING:
        return None
    print(f"run {run_id} ({run.event}) {run.url}")
    print(render_jobs(run.jobs))
    if state is EvalState.SUCCESS:
        print(f"GREEN  run {run_id} succeeded")
        return EXIT_OK
    reason = (
        f"{len(failed)} failed jobs"
        if failed
        else f"run conclusion {run.conclusion_text}"
    )
    print(f"RED    run {run_id}: {reason}; inspect run URL")
    for job in failed[:MAX_FAILED_REPORTS]:
        report_failed_job(job, repo)
    if cancel_requested and run.status is not RunStatus.COMPLETED:
        cancel_extra = ["--repo", repo] if repo else []
        code, _, err = gh("run", "cancel", str(run_id), *cancel_extra)
        if code == 0:
            print(f"cancelled run {run_id}")
        else:
            sys.stderr.write(f"run_watch: cancellation failed: {err.strip()[:300]}\n")
    return EXIT_FAILED


def main(argv: list[str] | None = None) -> int:
    ns = parse_args(sys.argv[1:] if argv is None else argv)
    deadline = time.monotonic() + ns.timeout
    global _WATCH_DEADLINE
    _WATCH_DEADLINE = deadline
    misses = 0
    while True:
        if time.monotonic() >= deadline:
            print(
                f"TIMEOUT run {ns.run_id}: watch deadline reached; re-run with the same arguments"
            )
            return EXIT_TIMEOUT
        run = (
            fetch(ns.run_id, ns.repo, wait_complete=True)
            if ns.wait_complete
            else fetch(ns.run_id, ns.repo)
        )
        if run is None:
            misses += 1
            if misses >= 3 and time.monotonic() < deadline:
                sys.stderr.write(
                    "run_watch: observations unavailable; re-run with the same arguments\n"
                )
                return EXIT_GH
        else:
            misses = 0
            verdict = report_terminal(
                ns.run_id, ns.repo, ns.cancel, run, wait_complete=ns.wait_complete
            )
            if verdict is not None:
                return verdict
        if time.monotonic() >= deadline:
            print(
                f"TIMEOUT run {ns.run_id}: watch deadline reached; re-run with the same arguments"
            )
            return EXIT_TIMEOUT
        wait_secs = max(ns.interval, _RATE_LIMIT_UNTIL - time.monotonic())
        time.sleep(min(wait_secs, max(1.0, deadline - time.monotonic())))


if __name__ == "__main__":
    sys.exit(main())
