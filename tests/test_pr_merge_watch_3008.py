"""Issue #3008: plain `gh pr checks --watch` and `pr_merge_watch.py` must never
cancel CI runs by default, and fail-fast must ignore GitHub-cancelled 0-step
jobs (concurrency-group cancellations that never ran any steps).
"""

from __future__ import annotations

import importlib.util
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "crates" / "clud-bin" / "assets" / "tools" / "github" / "pr_merge_watch.py"

REPO = "forge-ci/soldr"
PR = 4369
SHA = "deadbeef" * 5
JANITOR_WORKFLOW = ".github/workflows/ci-pre.yml"
BUDGET_WORKFLOW = ".github/workflows/cache-budget.yml"
JANITOR_RUN = 46259790000
BUDGET_RUN = 46259795490
JANITOR_JOB = 91001
BUDGET_JOB = 91002


@pytest.fixture
def watcher():
    name = "clud_test_pr_merge_watch_3008"
    spec = importlib.util.spec_from_file_location(name, SCRIPT)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    try:
        yield module
    finally:
        sys.modules.pop(name, None)


def _link(run_id: int, job_id: int) -> str:
    return f"https://github.com/{REPO}/actions/runs/{run_id}/job/{job_id}"


def _run(run_id: int, workflow: str, status: str, conclusion: str | None) -> dict:
    return {
        "id": run_id,
        "run_number": 10,
        "run_attempt": 1,
        "path": workflow,
        "head_sha": SHA,
        "head_branch": "feat/cache",
        "event": "pull_request",
        "status": status,
        "conclusion": conclusion,
        "created_at": "2026-11-29T10:00:00Z",
    }


def _check(
    check_id: int,
    name: str,
    run_id: int,
    status: str,
    conclusion: str | None,
    **extra: object,
) -> dict:
    return {
        "id": check_id,
        "name": name,
        "head_sha": SHA,
        "status": status,
        "conclusion": conclusion,
        "details_url": _link(run_id, check_id),
        **extra,
    }


def _lookup_jobs(path: str, jobs_by_run: dict[int, list[dict]] | None) -> list[dict]:
    for run_id, run_jobs in (jobs_by_run or {}).items():
        if f"/actions/runs/{run_id}/" in path:
            return run_jobs
    return [{"status": "completed"}]


@dataclass(frozen=True)
class _PollSnapshot:
    check_runs: list[dict]
    workflow_runs: list[dict]


@dataclass(frozen=True)
class _DriveMainResult:
    code: int
    cancel_calls: list[tuple[str, ...]]
    output: str = ""


def _install_offline_api(
    watcher,
    monkeypatch: pytest.MonkeyPatch,
    polls: list[_PollSnapshot],
    poll_idx: dict[str, int],
    jobs_by_run: dict[int, list[dict]] | None,
) -> list[tuple[str, ...]]:
    def latest_runs() -> list[dict]:
        return polls[min(max(poll_idx["n"] - 1, 0), len(polls) - 1)].workflow_runs

    def fake_gh_json(*args):
        path = args[-1]
        if "/actions/runs?" in path:
            return {"workflow_runs": latest_runs()}
        if "/actions/runs/" in path and "/jobs" not in path:
            run_id = int(path.rsplit("/", 1)[-1])
            return next((r for r in latest_runs() if r["id"] == run_id), None)
        return None

    def fake_paginate(path: str, key: str):
        if key == "workflow_runs":
            return latest_runs()
        return _lookup_jobs(path, jobs_by_run) if key == "jobs" else []

    cancel_calls: list[tuple[str, ...]] = []

    def fake_gh(*args, **_kwargs):
        if "POST" in args and any("/cancel" in a for a in args):
            cancel_calls.append(tuple(args))
        return watcher.GhResult(0, "", "")

    monkeypatch.setattr(watcher, "gh_json", fake_gh_json)
    monkeypatch.setattr(watcher, "paginate", fake_paginate)
    monkeypatch.setattr(watcher, "gh", fake_gh)
    return cancel_calls


def _drive_main(
    watcher,
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    argv: list[str],
    polls: list[_PollSnapshot],
    *,
    jobs_by_run: dict[int, list[dict]] | None = None,
    required: set[str] | None = None,
) -> _DriveMainResult:
    """Run `watcher.main(argv)` offline and record every `gh` cancel POST."""
    monkeypatch.setattr(watcher, "_watch_root", lambda: tmp_path)
    snapshot = watcher.PRSnapshot(PR, watcher.PRState.OPEN, "MERGEABLE", SHA, "main", "feat/cache")
    monkeypatch.setattr(watcher.PRSnapshot, "fetch", lambda *_a: snapshot)
    monkeypatch.setattr(watcher, "fetch_required_check_names", lambda *_a: required)
    monkeypatch.setattr(watcher, "_sleep_remaining_interval", lambda *_a: None)
    monkeypatch.setattr(watcher, "emit_progress_report", lambda *_a, **_k: None)
    monkeypatch.setattr(
        watcher,
        "_build_failure_report",
        lambda check, _repo: watcher.FailureReport(check, None, "boom", "test failure"),
    )
    monkeypatch.setattr(watcher, "install_kill_handlers", lambda: None)

    poll_idx = {"n": 0}

    def fake_gate(*_a, **_k):
        idx = min(poll_idx["n"], len(polls) - 1)
        poll_idx["n"] += 1
        poll = polls[idx]
        return watcher.GateSnapshot(
            pr=snapshot,
            checks=[watcher.CheckRow("rollup", "pending", watcher.CheckRowState.IN_PROGRESS)],
            human_review_ids=frozenset(),
            coderabbit_probe=watcher.CodeRabbitProbe(watcher.CodeRabbitProbeState.NOT_DETECTED, 0),
            coderabbit=watcher.CodeRabbitObservation(watcher.CodeRabbitState.QUIET),
            head_checks=watcher.HeadChecks(
                watcher.parse_checks(poll.check_runs),
                watcher.parse_workflow_runs(poll.workflow_runs),
                [],
            ),
        )

    monkeypatch.setattr(watcher, "fetch_gate_snapshot", fake_gate)
    cancel_calls = _install_offline_api(watcher, monkeypatch, polls, poll_idx, jobs_by_run)

    with pytest.raises(SystemExit) as exc:
        watcher.main(argv)
    assert isinstance(exc.value.code, int)
    return _DriveMainResult(exc.value.code, cancel_calls)


def test_repro_3008_plain_watch_with_zero_step_cancelled_job_never_cancels(
    watcher, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """Repro from #3008: a PR has `CI Pre / Cache janitor` cancelled with 0 steps
    and a healthy `Cache Budget` run. Plain watch makes ZERO cancel API calls
    and waits for `Cache Budget` to go green.
    """
    poll1 = _PollSnapshot(
        [
            _check(
                JANITOR_JOB,
                "CI Pre / Cache janitor",
                JANITOR_RUN,
                "completed",
                "cancelled",
                started_at="2026-11-29T10:00:00Z",
                completed_at="2026-11-29T10:00:01Z",
            ),
            _check(BUDGET_JOB, "Cache Budget", BUDGET_RUN, "in_progress", None),
        ],
        [
            _run(JANITOR_RUN, JANITOR_WORKFLOW, "completed", "cancelled"),
            _run(BUDGET_RUN, BUDGET_WORKFLOW, "in_progress", None),
        ],
    )
    poll2 = _PollSnapshot(
        [
            _check(
                JANITOR_JOB,
                "CI Pre / Cache janitor",
                JANITOR_RUN,
                "completed",
                "cancelled",
                started_at="2026-11-29T10:00:00Z",
                completed_at="2026-11-29T10:00:01Z",
            ),
            _check(BUDGET_JOB, "Cache Budget", BUDGET_RUN, "completed", "success"),
        ],
        [
            _run(JANITOR_RUN, JANITOR_WORKFLOW, "completed", "cancelled"),
            _run(BUDGET_RUN, BUDGET_WORKFLOW, "completed", "success"),
        ],
    )
    jobs_by_run = {
        JANITOR_RUN: [
            {
                "id": JANITOR_JOB,
                "name": "CI Pre / Cache janitor",
                "status": "completed",
                "conclusion": "cancelled",
                "steps": [],
            }
        ],
        BUDGET_RUN: [
            {
                "id": BUDGET_JOB,
                "name": "Cache Budget",
                "status": "completed",
                "conclusion": "success",
                "steps": [{"name": "Check budget", "status": "completed", "conclusion": "success"}],
            }
        ],
    }

    result = _drive_main(
        watcher,
        monkeypatch,
        tmp_path,
        [str(PR), "--repo", REPO],
        [poll1, poll2],
        jobs_by_run=jobs_by_run,
    )
    assert result.cancel_calls == []
    assert result.code == watcher.EXIT_GREEN


def test_opt_in_cancel_still_ignores_zero_step_cancelled_job(
    watcher, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """Even with `--cancel-on-failure` or `--cancel-on fail`, a 0-step
    GitHub-cancelled job is not a real failure and must not trigger cancels.
    """
    poll1 = _PollSnapshot(
        [
            _check(JANITOR_JOB, "CI Pre / Cache janitor", JANITOR_RUN, "completed", "cancelled"),
            _check(BUDGET_JOB, "Cache Budget", BUDGET_RUN, "completed", "success"),
        ],
        [
            _run(JANITOR_RUN, JANITOR_WORKFLOW, "completed", "cancelled"),
            _run(BUDGET_RUN, BUDGET_WORKFLOW, "completed", "success"),
        ],
    )
    jobs_by_run = {
        JANITOR_RUN: [
            {
                "id": JANITOR_JOB,
                "name": "CI Pre / Cache janitor",
                "status": "completed",
                "conclusion": "cancelled",
                "steps": [],
            }
        ]
    }
    for extra in (["--cancel-on-failure"], ["--cancel-on", "fail"]):
        result = _drive_main(
            watcher,
            monkeypatch,
            tmp_path,
            [str(PR), "--repo", REPO, *extra],
            [poll1],
            jobs_by_run=jobs_by_run,
        )
        assert result.cancel_calls == [], extra
        assert result.code == watcher.EXIT_GREEN, extra


def test_cancel_on_failure_is_opt_in_only_on_real_failure(
    watcher, monkeypatch: pytest.MonkeyPatch, tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """Plain watch exits 1 on a real failure without cancelling any run;
    passing `--cancel-on-failure` or `--cancel-on fail` opts into cancelling.
    """
    assert watcher.CANCEL_ON_DEFAULTS == set()
    default_opts = watcher._resolve_cancel_options(watcher.parse_args([str(PR)]))
    assert default_opts.on == set()
    assert default_opts.mode is watcher.CancelMode.NONE

    older_run = 46259795000
    poll = _PollSnapshot(
        [_check(BUDGET_JOB, "Cache Budget", BUDGET_RUN, "completed", "failure")],
        [
            {
                **_run(older_run, BUDGET_WORKFLOW, "in_progress", None),
                "created_at": "2026-11-29T09:55:00Z",
            },
            _run(BUDGET_RUN, BUDGET_WORKFLOW, "completed", "failure"),
        ],
    )
    jobs_by_run = {
        BUDGET_RUN: [
            {
                "id": BUDGET_JOB,
                "name": "Cache Budget",
                "status": "completed",
                "conclusion": "failure",
                "steps": [{"name": "Run check", "status": "completed", "conclusion": "failure"}],
            }
        ]
    }

    # Default: no cancel API calls.
    result = _drive_main(
        watcher,
        monkeypatch,
        tmp_path,
        [str(PR), "--repo", REPO],
        [poll],
        jobs_by_run=jobs_by_run,
    )
    out = capsys.readouterr().out
    assert result.code == watcher.EXIT_REQUIRED_FAIL
    assert result.cancel_calls == []
    assert "cancelling the failing run" not in out

    # Explicit opt-in via --cancel-on-failure and --cancel-on fail: cancels older run.
    for extra in (["--cancel-on-failure"], ["--cancel-on", "fail"]):
        result = _drive_main(
            watcher,
            monkeypatch,
            tmp_path,
            [str(PR), "--repo", REPO, *extra],
            [poll],
            jobs_by_run=jobs_by_run,
        )
        capsys.readouterr()
        assert result.code == watcher.EXIT_REQUIRED_FAIL, extra
        assert len(result.cancel_calls) == 1, extra
        assert f"repos/{REPO}/actions/runs/{older_run}/cancel" in result.cancel_calls[0]


@pytest.mark.parametrize(
    ("extra", "expected"),
    [
        ({"steps": []}, True),
        (
            {
                "steps": [
                    {
                        "name": "Checkout",
                        "status": "queued",
                        "conclusion": None,
                        "started_at": None,
                    }
                ]
            },
            True,
        ),
        ({"started_at": None, "completed_at": "2026-11-29T10:00:00Z"}, True),
        (
            {
                "started_at": "2026-11-29T10:00:00Z",
                "completed_at": "2026-11-29T10:00:00Z",
            },
            True,
        ),
        (
            {
                "steps": [
                    {
                        "name": "Run tests",
                        "status": "completed",
                        "conclusion": "cancelled",
                        "started_at": "2026-11-29T10:00:01Z",
                    }
                ]
            },
            False,
        ),
        (
            {
                "started_at": "2026-11-29T10:00:00Z",
                "completed_at": "2026-11-29T10:01:00Z",
            },
            False,
        ),
        ({}, False),
    ],
)
def test_judge_check_runs_ignores_zero_step_cancelled_shapes(
    watcher, extra: dict, expected: bool
) -> None:
    check = _check(
        JANITOR_JOB, "CI Pre / Cache janitor", JANITOR_RUN, "completed", "cancelled", **extra
    )
    assert watcher.is_zero_step_cancelled_job(watcher.parse_check(check)) is expected
    verdict = watcher.judge_check_runs(
        watcher.parse_checks(
            [check, _check(BUDGET_JOB, "Cache Budget", BUDGET_RUN, "in_progress", None)]
        ),
        watcher.parse_workflow_runs(
            [
                _run(JANITOR_RUN, JANITOR_WORKFLOW, "completed", "cancelled"),
                _run(BUDGET_RUN, BUDGET_WORKFLOW, "in_progress", None),
            ]
        ),
        SHA,
        None,
    )
    if expected:
        assert verdict.state is watcher.VerdictState.PENDING
        assert verdict.failing == []
        assert verdict.failing_run_ids == {}
    else:
        assert verdict.state is watcher.VerdictState.FAIL
        assert [j.name for j in verdict.failing] == ["CI Pre / Cache janitor"]


def test_real_cancelled_job_with_steps_fails_and_cancels_only_when_opted_in(
    watcher, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """A cancelled job that actually ran steps still fails when unreplaced,
    but only invokes run cancellation when explicitly opted in.
    """
    poll = _PollSnapshot(
        [_check(JANITOR_JOB, "Static checks", JANITOR_RUN, "completed", "cancelled")],
        [_run(JANITOR_RUN, JANITOR_WORKFLOW, "completed", "cancelled")],
    )
    jobs_by_run = {
        JANITOR_RUN: [
            {
                "id": JANITOR_JOB,
                "name": "Static checks",
                "status": "completed",
                "conclusion": "cancelled",
                "steps": [
                    {
                        "name": "Run tests",
                        "status": "completed",
                        "conclusion": "cancelled",
                        "started_at": "2026-11-29T10:00:05Z",
                    }
                ],
            }
        ]
    }
    cancel_scopes: list[dict | None] = []
    real_cancel = watcher.cancel_pr_runs

    def spy_cancel(*args, **kwargs):
        cancel_scopes.append(kwargs.get("scope"))
        return real_cancel(*args, **kwargs)

    monkeypatch.setattr(watcher, "cancel_pr_runs", spy_cancel)

    result = _drive_main(
        watcher,
        monkeypatch,
        tmp_path,
        [str(PR), "--repo", REPO],
        [poll],
        jobs_by_run=jobs_by_run,
    )
    assert result.code == watcher.EXIT_REQUIRED_FAIL
    assert result.cancel_calls == []
    assert cancel_scopes == []

    result = _drive_main(
        watcher,
        monkeypatch,
        tmp_path,
        [str(PR), "--repo", REPO, "--cancel-on-failure"],
        [poll],
        jobs_by_run=jobs_by_run,
    )
    assert result.code == watcher.EXIT_REQUIRED_FAIL
    assert cancel_scopes == [{JANITOR_WORKFLOW: JANITOR_RUN}]


def test_zero_step_cancelled_job_never_cancels_sibling_runs_even_with_opt_in(
    watcher, monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    """Even with `--cancel-on-failure` and another run still in progress on
    the head, a 0-step cancelled job must not trigger any cancel API call.
    """
    poll1 = _PollSnapshot(
        [
            _check(
                JANITOR_JOB,
                "CI Pre / Cache janitor",
                JANITOR_RUN,
                "completed",
                "cancelled",
                started_at="2026-11-29T10:00:00Z",
                completed_at="2026-11-29T10:00:01Z",
            ),
            _check(BUDGET_JOB, "Cache Budget", BUDGET_RUN, "in_progress", None),
        ],
        [
            _run(JANITOR_RUN, JANITOR_WORKFLOW, "completed", "cancelled"),
            _run(BUDGET_RUN, BUDGET_WORKFLOW, "in_progress", None),
        ],
    )
    poll2 = _PollSnapshot(
        [
            _check(
                JANITOR_JOB,
                "CI Pre / Cache janitor",
                JANITOR_RUN,
                "completed",
                "cancelled",
                started_at="2026-11-29T10:00:00Z",
                completed_at="2026-11-29T10:00:01Z",
            ),
            _check(BUDGET_JOB, "Cache Budget", BUDGET_RUN, "completed", "success"),
        ],
        [
            _run(JANITOR_RUN, JANITOR_WORKFLOW, "completed", "cancelled"),
            _run(BUDGET_RUN, BUDGET_WORKFLOW, "completed", "success"),
        ],
    )
    jobs_by_run = {
        JANITOR_RUN: [
            {
                "id": JANITOR_JOB,
                "name": "CI Pre / Cache janitor",
                "status": "completed",
                "conclusion": "cancelled",
                "steps": [],
            }
        ]
    }
    result = _drive_main(
        watcher,
        monkeypatch,
        tmp_path,
        [str(PR), "--repo", REPO, "--cancel-on-failure"],
        [poll1, poll2],
        jobs_by_run=jobs_by_run,
    )
    assert result.cancel_calls == []
    assert result.code == watcher.EXIT_GREEN
