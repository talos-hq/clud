"""The per-poll progress report keeps its JSON keys, their order and its rows."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

import pytest

TOOL = (
    Path(__file__).resolve().parents[1]
    / "crates"
    / "clud-bin"
    / "assets"
    / "tools"
    / "github"
    / "pr_merge_watch.py"
)

RUN = {"id": 9, "name": "CI", "status": "in_progress", "conclusion": None}
JOBS = [
    {"name": "done", "status": "completed", "conclusion": "failure", "steps": None},
    {"name": "waiting", "status": "queued", "started_at": "2026-01-01T00:00:00Z"},
    {
        "name": "build",
        "status": "in_progress",
        "started_at": "2026-01-01T00:00:00Z",
        "steps": [
            {"name": "setup", "number": 1, "status": "completed"},
            {"name": "compile", "number": 2, "status": "in_progress", "started_at": None},
        ],
    },
]


@pytest.fixture(scope="module")
def watcher():
    name = "pr_merge_watch_progress_report"
    spec = importlib.util.spec_from_file_location(name, TOOL)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


def test_progress_report_wire_shape(
    watcher, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.setattr(watcher, "gh_json", lambda *args: RUN)
    monkeypatch.setattr(watcher, "paginate", lambda *args: JOBS)
    snapshot = watcher.PRSnapshot(5, watcher.PRState.OPEN, "MERGEABLE", "abcdef123", "main")
    row = watcher.CheckRow(
        "build",
        "pending",
        watcher.CheckRowState.IN_PROGRESS,
        "https://github.com/o/r/actions/runs/9/job/1",
    )

    watcher.emit_progress_report(5, "o/r", snapshot, [row, row])

    out, err = capsys.readouterr()
    report = json.loads(out)
    assert list(report) == [
        "v",
        "ts_ms",
        "pr",
        "run_id",
        "sha",
        "workflow",
        "status",
        "conclusion",
        "jobs",
        "percent_complete",
        "current_jobs",
        "warnings",
    ]
    assert report["sha"] == "abcdef1"
    assert report["conclusion"] is None
    assert report["jobs"] == {
        "total": 3,
        "queued": 1,
        "in_progress": 1,
        "completed": 1,
        "failed": 1,
    }
    (current,) = report["current_jobs"]
    assert list(current) == ["name", "started_at", "elapsed_sec", "current_step"]
    assert current["current_step"] == {
        "name": "compile",
        "number": 2,
        "started_at": None,
        "elapsed_sec": None,
    }
    assert "waiting has been queued for" in report["warnings"][0]
    assert "CI run 9 sha=abcdef1 status=in_progress 1/3 jobs done (33%)" in err
