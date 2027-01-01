"""ci/cancel_superseded.py: cancel superseded and evicted merge-queue runs (#2048)."""

from __future__ import annotations

from email.message import Message
from http.client import IncompleteRead
from pathlib import Path
from urllib.error import HTTPError, URLError

import pytest

from ci import cancel_superseded
from ci.cancel_superseded import (
    evicted,
    parse_run,
    queue_branch,
    queue_pr,
    ref_missing,
    superseded,
)
from ci.ci_types import JsonObject, parse_object

ROOT = Path(__file__).resolve().parent.parent


@pytest.mark.parametrize(
    ("ref", "expected"),
    [
        ("gh-readonly-queue/main/pr-2048-0123abcd", 2048),
        ("refs/heads/gh-readonly-queue/main/pr-7-ff", 7),
        ("main", None),
        ("feat/pr-12-abc", None),
        ("gh-readonly-queue/main/pr-x-abc", None),
    ],
)
def test_queue_pr(ref: str, expected: int | None) -> None:
    assert queue_pr(ref) == expected


@pytest.mark.parametrize(
    ("ref", "expected"),
    [
        ("gh-readonly-queue/main/pr-3085-dfd042d6", "gh-readonly-queue/main/pr-3085-dfd042d6"),
        (
            "refs/heads/gh-readonly-queue/main/pr-3085-dfd042d6",
            "gh-readonly-queue/main/pr-3085-dfd042d6",
        ),
        ("main", None),
        ("feat/pr-12-abc", None),
        ("foo/gh-readonly-queue/main/pr-1-abc", None),
        ("gh-readonly-queue/", None),
        ("", None),
    ],
)
def test_queue_branch(ref: str, expected: str | None) -> None:
    assert queue_branch(ref) == expected


def run(run_id: int, pr: int, created: str, status: str = "in_progress") -> dict:
    return {
        "id": run_id,
        "head_branch": f"gh-readonly-queue/main/pr-{pr}-{run_id:08x}",
        "created_at": created,
        "status": status,
    }


def _parsed_run(row: dict) -> cancel_superseded.QueueRun:
    return parse_run(parse_object(row))


def _parsed(rows: list[dict]) -> list[cancel_superseded.QueueRun]:
    return [_parsed_run(row) for row in rows]


def _http_error(code: int, path: str = "repos/o/r/git/ref/heads/x") -> HTTPError:
    return HTTPError(
        f"https://api.github.com/{path}", code, f"HTTP {code}", hdrs=Message(), fp=None
    )


def test_only_older_live_runs_of_the_same_pr_are_superseded() -> None:
    current = run(10, 5, "2026-10-24T12:00:00Z")
    runs = [
        current,
        run(1, 5, "2026-10-24T11:00:00Z"),
        run(2, 5, "2026-10-24T11:30:00Z", status="queued"),
        run(3, 5, "2026-10-24T11:40:00Z", status="completed"),
        run(4, 6, "2026-10-24T11:00:00Z"),
        run(11, 5, "2026-10-24T12:05:00Z"),
        run(1, 5, "2026-10-24T11:00:00Z"),
    ]
    assert superseded(_parsed(runs), _parsed_run(current)) == [1, 2]


def test_a_non_queue_run_supersedes_nothing() -> None:
    current = {"id": 1, "head_branch": "main", "created_at": "2026-10-24T12:00:00Z"}
    assert superseded(_parsed([run(2, 5, "2026-10-24T11:00:00Z")]), _parsed_run(current)) == []


def test_evicted_different_pr_run_with_deleted_ref_is_cancelled(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    current = run(100, 3079, "2026-12-03T02:15:00Z")
    evicted_run = run(47009377518, 3085, "2026-12-03T01:10:00Z")
    probed: list[str] = []

    def fake_api(path: str, method: str = "GET") -> JsonObject:
        probed.append(path)
        if path.endswith(evicted_run["head_branch"]):
            raise _http_error(404, path)
        return parse_object({"ref": f"refs/heads/{path}"})

    monkeypatch.setattr(cancel_superseded, "api", fake_api)

    result = evicted(
        _parsed([current, evicted_run]),
        _parsed_run(current),
        lambda b: ref_missing("talos-hq/clud", b),
    )
    assert result == [47009377518]
    assert probed == [f"repos/talos-hq/clud/git/ref/heads/{evicted_run['head_branch']}"]


def test_live_different_pr_run_with_existing_ref_is_not_cancelled(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    current = run(100, 3079, "2026-12-03T02:15:00Z")
    other_live = run(101, 3068, "2026-12-03T02:12:00Z")

    def fake_api(path: str, method: str = "GET") -> JsonObject:
        return parse_object({"ref": f"refs/heads/{other_live['head_branch']}"})

    monkeypatch.setattr(cancel_superseded, "api", fake_api)

    result = evicted(
        _parsed([current, other_live]),
        _parsed_run(current),
        lambda b: ref_missing("talos-hq/clud", b),
    )
    assert result == []


@pytest.mark.parametrize(
    "error",
    [
        _http_error(500),
        _http_error(403),
        _http_error(502),
        URLError("dns failure"),
        TimeoutError("timed out"),
        IncompleteRead(b"partial"),
    ],
)
def test_transient_api_errors_fail_closed_and_do_not_cancel(
    monkeypatch: pytest.MonkeyPatch,
    error: Exception,
) -> None:
    current = run(100, 3079, "2026-12-03T02:15:00Z")
    other_live = run(101, 3085, "2026-12-03T01:10:00Z")

    def fake_api(path: str, method: str = "GET") -> JsonObject:
        raise error

    monkeypatch.setattr(cancel_superseded, "api", fake_api)

    result = evicted(
        _parsed([current, other_live]),
        _parsed_run(current),
        lambda b: ref_missing("talos-hq/clud", b),
    )
    assert result == []


def test_non_queue_branches_non_live_and_current_are_untouched() -> None:
    current = run(100, 3079, "2026-12-03T02:15:00Z")
    runs = [
        current,
        {
            "id": 201,
            "head_branch": "main",
            "created_at": "2026-12-03T01:00:00Z",
            "status": "in_progress",
        },
        {
            "id": 202,
            "head_branch": "feat/pr-3085-deadbeef",
            "created_at": "2026-12-03T01:00:00Z",
            "status": "queued",
        },
        {
            "id": 203,
            "head_branch": "",
            "created_at": "2026-12-03T01:00:00Z",
            "status": "in_progress",
        },
        {
            "id": 204,
            "head_branch": "foo/gh-readonly-queue/main/pr-1-abcd",
            "created_at": "2026-12-03T01:00:00Z",
            "status": "in_progress",
        },
        run(205, 3085, "2026-12-03T01:00:00Z", status="completed"),
        {
            **run(206, 3085, "2026-12-03T01:00:00Z"),
            "event": "pull_request",
        },
    ]
    probed: list[str] = []

    def always_missing(branch: str) -> bool:
        probed.append(branch)
        return True

    assert evicted(_parsed(runs), _parsed_run(current), always_missing) == []
    assert probed == []


def test_main_cancels_both_superseded_and_evicted_runs(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    current = {**run(200, 3079, "2026-12-03T02:20:00Z"), "workflow_id": 42}
    same_pr_old = run(150, 3079, "2026-12-03T02:00:00Z")
    other_evicted = run(47009377518, 3085, "2026-12-03T01:10:00Z")
    other_live = run(201, 3068, "2026-12-03T02:18:00Z")
    other_flaky = run(202, 3087, "2026-12-03T02:19:00Z")
    non_queue = {
        "id": 203,
        "head_branch": "main",
        "created_at": "2026-12-03T01:00:00Z",
        "status": "in_progress",
    }

    ref_queries: list[str] = []
    cancelled: list[int] = []

    def fake_api(path: str, method: str = "GET") -> JsonObject:
        if path == "repos/talos-hq/clud/actions/runs/200":
            return parse_object(current)
        if path.startswith("repos/talos-hq/clud/actions/workflows/42/runs?"):
            if "status=in_progress" in path:
                return parse_object(
                    {
                        "workflow_runs": [
                            current,
                            same_pr_old,
                            other_evicted,
                            other_evicted,  # duplicate across polls / statuses
                            other_live,
                            other_flaky,
                            non_queue,
                        ]
                    }
                )
            return parse_object({"workflow_runs": []})
        if path.startswith("repos/talos-hq/clud/git/ref/heads/"):
            ref_queries.append(path)
            if path.endswith(other_evicted["head_branch"]):
                raise _http_error(404, path)
            if path.endswith(other_flaky["head_branch"]):
                raise _http_error(500, path)
            return parse_object({"ref": "refs/heads/ok"})
        if method == "POST" and path.endswith("/cancel"):
            run_id = int(path.split("/")[-2])
            cancelled.append(run_id)
            return JsonObject()
        raise AssertionError(f"unexpected api call: {method} {path}")

    monkeypatch.setenv("GITHUB_REPOSITORY", "talos-hq/clud")
    monkeypatch.setenv("GITHUB_RUN_ID", "200")
    monkeypatch.setenv("GH_TOKEN", "test-token")
    monkeypatch.setattr(cancel_superseded, "api", fake_api)

    assert cancel_superseded.main([]) == 0
    assert cancelled == [150, 47009377518]
    # Already-superseded same_pr_old, current, and non_queue are never ref-probed;
    # duplicate other_evicted is only probed once.
    assert ref_queries == [
        f"repos/talos-hq/clud/git/ref/heads/{other_evicted['head_branch']}",
        f"repos/talos-hq/clud/git/ref/heads/{other_live['head_branch']}",
        f"repos/talos-hq/clud/git/ref/heads/{other_flaky['head_branch']}",
    ]


def test_ci_runs_the_canceller_only_for_merge_groups() -> None:
    workflow = (ROOT / ".github/workflows/ci.yml").read_text(encoding="utf-8")
    job = workflow.split("\n  cancel-superseded:\n", 1)[1].split("\n  # ---", 1)[0]
    assert "github.event_name == 'merge_group'" in job
    # python-name-lint: allow-next-line -- soldrix-quick ships system Python
    assert "python3 -m ci.cancel_superseded" in job
    assert "contents: read" in job
    assert "actions: write" in job
    assert "vars.FORGE_QUICK_LABELS" in job
    assert "timeout-minutes: 2" in job
    assert "actions/setup-python" not in job
