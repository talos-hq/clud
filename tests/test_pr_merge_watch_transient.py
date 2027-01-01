"""A transient GitHub outage must not end a `--until merged` watch.

On 2026-12-31 every merge-queue read timed out for about ten minutes. Each of
four 2-hour watches gave up after three 30 s timeouts (90 s) with exit 10,
while the PR was healthy in the queue. Timeouts and network errors are now
retried with backoff; a permanent error still ends the watch at once.
"""

from __future__ import annotations

import importlib.util
import json
import sys
from collections.abc import Callable
from dataclasses import dataclass, field
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "crates" / "clud-bin" / "assets" / "tools" / "github" / "pr_merge_watch.py"
READ_TIMEOUT = 30.0


@dataclass
class Clock:
    now: float = 0.0
    sleeps: list[float] = field(default_factory=list)

    def sleep(self, seconds: float) -> None:
        self.sleeps.append(seconds)
        self.now += seconds


@dataclass(frozen=True)
class Completed:
    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class Followed:
    code: int
    reads: int


@pytest.fixture
def watcher(monkeypatch):
    name = "clud_test_pr_merge_watch_transient"
    spec = importlib.util.spec_from_file_location(name, SCRIPT)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    monkeypatch.setattr(module, "EXPLICIT_MERGE_WAIT", True)
    monkeypatch.setattr(module, "after_merge_branch", lambda *_: None)
    monkeypatch.setattr(module, "fetch_merged_at", lambda *_: "2027-01-01T00:38:55Z")
    try:
        yield module
    finally:
        sys.modules.pop(name, None)


@pytest.fixture
def clock(watcher, monkeypatch) -> Clock:
    fake = Clock()
    monkeypatch.setattr(watcher.time, "monotonic", lambda: fake.now)
    monkeypatch.setattr(watcher.time, "sleep", fake.sleep)
    return fake


def _answer(state: str, *, queued: bool) -> Completed:
    entry = {"state": "QUEUED", "position": 1, "headCommit": None} if queued else None
    pr = {
        "state": state,
        "baseRefName": "main",
        "autoMergeRequest": None,
        "mergeQueueEntry": entry,
        "timelineItems": {"nodes": []},
    }
    return Completed(0, json.dumps({"data": {"repository": {"pullRequest": pr}}}), "")


def _follow(
    watcher, clock: Clock, monkeypatch, read: Callable[[int], Completed | None], timeout: float
) -> Followed:
    """Follow PR 7 with `read(n)` as the n-th gh call; None times out."""
    calls: list[int] = []

    def run(*_args: object, **kwargs: object) -> Completed:
        calls.append(1)
        answer = read(len(calls))
        if answer is None:
            limit = kwargs["timeout"]
            assert isinstance(limit, float)
            clock.now += limit
            raise TimeoutError
        clock.now += 1
        return answer

    monkeypatch.setattr(watcher.RunningProcess, "run", run)
    monkeypatch.setattr(watcher, "FOLLOW", watcher.FollowBudget(30, timeout))
    with pytest.raises(SystemExit) as exit_info:
        watcher.follow_merge(7, "o/r", None)
    assert isinstance(exit_info.value.code, int)
    return Followed(exit_info.value.code, len(calls))


def test_a_ten_minute_outage_does_not_end_the_watch(watcher, clock, monkeypatch, capsys) -> None:
    def read(_n: int) -> Completed | None:
        if clock.now < 625:
            return None
        return _answer("MERGED", queued=False)

    code = _follow(watcher, clock, monkeypatch, read, 7200).code
    assert code == watcher.EXIT_GREEN
    captured = capsys.readouterr()
    assert "MERGED  #7" in captured.out
    assert "retrying" in captured.err


@pytest.mark.parametrize(
    "stderr",
    [
        "error connecting to api.github.com\ncheck your internet connection",
        'Post "https://api.github.com/graphql": dial tcp: lookup api.github.com: no such host',
        'Post "https://api.github.com/graphql": read tcp: connection reset by peer',
        'Post "https://api.github.com/graphql": net/http: TLS handshake timeout',
        "gh: HTTP 502: Bad Gateway (https://api.github.com/graphql)",
        "gh: You have exceeded a secondary rate limit (HTTP 403)",
        "ghd: provider budget reserve until epoch 1798768079; retry later",
        "ghd: GitHub changed while reading; retry the read",
        "ghd: cached reads are fenced",
    ],
)
def test_network_errors_are_retried_past_three_polls(
    watcher, clock, monkeypatch, stderr: str
) -> None:
    def read(n: int) -> Completed | None:
        return Completed(1, "", stderr) if n <= 4 else _answer("MERGED", queued=False)

    assert _follow(watcher, clock, monkeypatch, read, 7200) == Followed(watcher.EXIT_GREEN, 5)


def test_a_sustained_outage_still_reports_unreachable(watcher, clock, monkeypatch, capsys) -> None:
    code = _follow(watcher, clock, monkeypatch, lambda _n: None, 7200).code
    assert code == watcher.EXIT_GITHUB_UNREACHABLE
    limit = watcher.TRANSIENT_OUTAGE_LIMIT_SEC
    assert limit <= clock.now <= limit + watcher.TRANSIENT_BACKOFF_MAX_SEC + READ_TIMEOUT
    assert clock.sleeps == sorted(clock.sleeps)
    assert max(clock.sleeps) <= watcher.TRANSIENT_BACKOFF_MAX_SEC
    assert "timed out after 30.0s" in capsys.readouterr().err


def test_the_outage_window_restarts_after_a_good_read(watcher, clock, monkeypatch) -> None:
    def read(n: int) -> Completed | None:
        if clock.now > 3000:
            return _answer("MERGED", queued=False)
        return _answer("OPEN", queued=True) if n % 6 == 0 else None

    code = _follow(watcher, clock, monkeypatch, read, 7200).code
    assert code == watcher.EXIT_GREEN


def test_retries_never_pass_the_overall_timeout(watcher, clock, monkeypatch, capsys) -> None:
    code = _follow(watcher, clock, monkeypatch, lambda _n: None, 200).code
    assert code == watcher.EXIT_TIMEOUT
    assert clock.now == pytest.approx(200, abs=0.01)
    assert "timed out after" in capsys.readouterr().out


@pytest.mark.parametrize(
    "stderr",
    [
        "gh: Bad credentials (HTTP 401)",
        "To get started with GitHub CLI, please run:  gh auth login",
        "gh: Could not resolve to a Repository with the name 'o/r'.",
        "gh: Could not resolve to a PullRequest with the number of 7.",
        "gh: Not Found (HTTP 404)",
        "gh: Resource not accessible by personal access token (HTTP 403)",
    ],
)
def test_a_permanent_error_fails_on_the_first_read(
    watcher, clock, monkeypatch, capsys, stderr: str
) -> None:
    result = _follow(watcher, clock, monkeypatch, lambda _n: Completed(1, "", stderr), 7200)
    assert result == Followed(watcher.EXIT_GITHUB_UNREACHABLE, 1)
    assert clock.sleeps == []
    assert stderr in capsys.readouterr().err


def test_an_unrecognized_failure_keeps_the_three_poll_limit(watcher, clock, monkeypatch) -> None:
    result = _follow(watcher, clock, monkeypatch, lambda _n: Completed(0, "{}", ""), 7200)
    assert result == Followed(watcher.EXIT_GITHUB_UNREACHABLE, 3)
