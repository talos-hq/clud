"""Unit tests for the bundled ghd-backed CI flake scanner (#3500)."""

from __future__ import annotations

import importlib.util
import json
import sys
from collections.abc import Mapping
from pathlib import Path
from types import ModuleType, SimpleNamespace

import pytest

from tests.json_types import JsonValue

TOOL = Path(__file__).resolve().parents[1] / "crates/clud-bin/assets/tools/github/ci_flake_scan.py"


@pytest.fixture
def scanner() -> ModuleType:
    assert TOOL.is_file(), f"missing bundled tool: {TOOL}"
    spec = importlib.util.spec_from_file_location("ci_flake_scan", TOOL)
    assert spec is not None
    assert spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["ci_flake_scan"] = module
    spec.loader.exec_module(module)
    return module


def _run_payload(
    run_id: int,
    *,
    conclusion: str = "failure",
    status: str = "completed",
    workflow: str = "CI",
    created_at: str = "2026-12-25T10:00:00Z",
    branch: str = "main",
    event: str = "push",
) -> dict[str, JsonValue]:
    return {
        "databaseId": run_id,
        "workflowName": workflow,
        "displayTitle": f"Run {run_id}",
        "status": status,
        "conclusion": conclusion,
        "createdAt": created_at,
        "headBranch": branch,
        "event": event,
    }


def _job_payload(
    job_id: int,
    name: str,
    *,
    conclusion: str = "failure",
    status: str = "completed",
    steps: list[dict[str, JsonValue]] | None = None,
) -> dict[str, JsonValue]:
    resolved_steps: list[JsonValue] = (
        [{"name": "Run tests", "status": "completed", "conclusion": conclusion, "number": 1}]
        if steps is None
        else list(steps)
    )
    return {
        "databaseId": job_id,
        "name": name,
        "status": status,
        "conclusion": conclusion,
        "steps": resolved_steps,
    }


class RunViews(dict[int, dict[str, JsonValue]]):
    """Mapping from workflow run ID to fake `gh run view` JSON payload."""


def _install_fake_runner(
    scanner: ModuleType,
    monkeypatch: pytest.MonkeyPatch,
    *,
    runs: list[dict[str, JsonValue]],
    views: RunViews | Mapping[int, JsonValue],
    ghd_path: str | None = "/usr/local/bin/ghd",
) -> list[list[str]]:
    calls: list[list[str]] = []
    monkeypatch.setattr(scanner.shutil, "which", lambda name: ghd_path if name == "ghd" else None)
    monkeypatch.delenv("CLUD_EXE", raising=False)

    def fake_run(cmd: list[str], **_kwargs: object) -> SimpleNamespace:
        calls.append(list(cmd))
        offset = 2 if cmd[:2] == ["ghd", "gh"] else 1
        sub = cmd[offset : offset + 2]
        if sub == ["run", "list"]:
            return SimpleNamespace(returncode=0, stdout=json.dumps(runs), stderr="")
        if sub == ["run", "view"]:
            run_id = int(cmd[offset + 2])
            payload = views.get(run_id, {"databaseId": run_id, "jobs": []})
            return SimpleNamespace(returncode=0, stdout=json.dumps(payload), stderr="")
        raise AssertionError(f"unexpected command: {cmd}")

    monkeypatch.setattr(scanner.RunningProcess, "run", fake_run)
    return calls


def test_clusters_recurring_job_failures_across_multiple_runs(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    runs = [
        _run_payload(1003, conclusion="failure", created_at="2026-12-25T12:00:00Z"),
        _run_payload(1002, conclusion="success", created_at="2026-12-25T11:00:00Z"),
        _run_payload(1001, conclusion="failure", created_at="2026-12-25T10:00:00Z"),
    ]
    views = {
        1003: {
            "databaseId": 1003,
            "workflowName": "CI",
            "conclusion": "failure",
            "jobs": [
                _job_payload(9003, "Lint", conclusion="failure"),
                _job_payload(9004, "Build docs", conclusion="failure"),
                _job_payload(9005, "Test linux-x64", conclusion="success"),
            ],
        },
        1001: {
            "databaseId": 1001,
            "workflowName": "CI",
            "conclusion": "failure",
            "jobs": [
                _job_payload(9001, "Lint", conclusion="failure"),
            ],
        },
    }
    calls = _install_fake_runner(scanner, monkeypatch, runs=runs, views=views)

    code = scanner.main(["--repo", "talos-hq/clud", "--json"])
    assert code == 0

    # Green run 1002 must not trigger a `run view` request.
    viewed_ids = [int(cmd[cmd.index("view") + 1]) for cmd in calls if "view" in cmd]
    assert viewed_ids == [1003, 1001]

    data = json.loads(capsys.readouterr().out)
    assert data["repo"] == "talos-hq/clud"
    assert data["backend"] == "ghd"
    assert data["runs_scanned"] == 3
    assert data["non_green_runs"] == 2
    assert data["flagged_clusters"] == 1

    clusters = data["clusters"]
    assert clusters[0]["job"] == "Lint"
    assert clusters[0]["conclusion"] == "failure"
    assert clusters[0]["runs"] == 2
    assert clusters[0]["hits"] == 2
    assert clusters[0]["flagged"] is True
    assert "recurring" in clusters[0]["flags"]
    assert clusters[0]["latest_run_id"] == 1003
    assert clusters[0]["latest_job_id"] == 9003
    assert (
        clusters[0]["follow_up"]
        == "clud tool run github/ci_failure_report.py -- --repo talos-hq/clud --run 1003 --job 9003"
    )

    isolated = clusters[1]
    assert isolated["job"] == "Build docs"
    assert isolated["runs"] == 1
    assert isolated["flagged"] is False


def test_clusters_parallel_shard_failures_in_same_run(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    runs = [
        _run_payload(2001, conclusion="timed_out", created_at="2026-12-25T12:30:00Z"),
    ]
    views = {
        2001: {
            "databaseId": 2001,
            "workflowName": "CI",
            "conclusion": "timed_out",
            "jobs": [
                _job_payload(8001, "Test linux-x64 (integration) (py2of3)", conclusion="timed_out"),
                _job_payload(8002, "Test linux-x64 (integration) (py3of3)", conclusion="timed_out"),
                _job_payload(8003, "Test linux-x64 (unit) (py1of3)", conclusion="timed_out"),
            ],
        }
    }
    _install_fake_runner(scanner, monkeypatch, runs=runs, views=views)

    code = scanner.main(["--repo", "talos-hq/clud", "--json"])
    assert code == 0

    data = json.loads(capsys.readouterr().out)
    assert data["flagged_clusters"] == 1
    by_job = {row["job"]: row for row in data["clusters"]}

    integration = by_job["Test linux-x64 (integration)"]
    assert integration["runs"] == 1
    assert integration["hits"] == 2
    assert integration["max_shards_in_run"] == 2
    assert integration["flagged"] is True
    assert "parallel-shards" in integration["flags"]
    assert integration["latest_job_id"] == 8002
    assert (
        integration["follow_up"]
        == "clud tool run github/ci_failure_report.py -- --repo talos-hq/clud --run 2001 --job 8002"
    )

    unit = by_job["Test linux-x64 (unit)"]
    assert unit["hits"] == 1
    assert unit["flagged"] is False


def test_detects_zero_step_cancellations_and_startup_failures(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    runs = [
        _run_payload(
            3003,
            conclusion="startup_failure",
            workflow="Auto Release",
            created_at="2026-12-25T14:00:00Z",
        ),
        _run_payload(
            3002,
            conclusion="cancelled",
            workflow="CI",
            created_at="2026-12-25T13:30:00Z",
        ),
        _run_payload(
            3001,
            conclusion="cancelled",
            workflow="CI",
            created_at="2026-12-25T13:00:00Z",
        ),
    ]
    views = {
        3003: {
            "databaseId": 3003,
            "workflowName": "Auto Release",
            "conclusion": "startup_failure",
            "total_count": 0,
            "jobs": [],
        },
        3002: {
            "databaseId": 3002,
            "workflowName": "CI",
            "conclusion": "cancelled",
            "total_count": 0,
            "jobs": [],
        },
        3001: {
            "databaseId": 3001,
            "workflowName": "CI",
            "conclusion": "cancelled",
            "jobs": [
                _job_payload(7001, "Test macos-arm64 (unit)", conclusion="cancelled", steps=[]),
            ],
        },
    }
    _install_fake_runner(scanner, monkeypatch, runs=runs, views=views)

    code = scanner.main(["--repo", "talos-hq/clud", "--json"])
    assert code == 0

    data = json.loads(capsys.readouterr().out)
    assert data["flagged_clusters"] == 3
    clusters = data["clusters"]

    startup = next(c for c in clusters if c["conclusion"] == "startup_failure")
    assert startup["flagged"] is True
    assert "startup-failure" in startup["flags"]
    assert startup["zero_step_count"] == 1
    assert startup["latest_run_id"] == 3003
    assert startup["latest_job_id"] is None

    zero_job_cancel = next(
        c for c in clusters if c["conclusion"] == "cancelled" and c["latest_run_id"] == 3002
    )
    assert zero_job_cancel["flagged"] is True
    assert "zero-step" in zero_job_cancel["flags"]
    assert zero_job_cancel["zero_step_count"] == 1

    zero_step_job = next(c for c in clusters if c["job"] == "Test macos-arm64 (unit)")
    assert zero_step_job["flagged"] is True
    assert "zero-step" in zero_step_job["flags"]
    assert zero_step_job["zero_step_count"] == 1
    assert zero_step_job["latest_job_id"] == 7001
    assert (
        zero_step_job["follow_up"]
        == "clud tool run github/ci_failure_report.py -- --repo talos-hq/clud --run 3001 --job 7001"
    )


def test_prefers_ghd_when_available_and_falls_back_to_gh_when_absent(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    runs = [_run_payload(4001, conclusion="failure")]
    views = {
        4001: {
            "databaseId": 4001,
            "workflowName": "CI",
            "conclusion": "failure",
            "jobs": [_job_payload(6001, "Lint", conclusion="failure")],
        }
    }

    ghd_calls = _install_fake_runner(
        scanner, monkeypatch, runs=runs, views=views, ghd_path="/opt/bin/ghd"
    )
    assert (
        scanner.main(["--repo", "talos-hq/clud", "--workflow", "ci.yml", "--limit", "10", "--json"])
        == 0
    )
    assert ghd_calls[0][:4] == ["ghd", "gh", "run", "list"]
    assert "--workflow" in ghd_calls[0]
    assert "ci.yml" in ghd_calls[0]
    assert "--limit" in ghd_calls[0]
    assert "10" in ghd_calls[0]
    assert ghd_calls[1][:4] == ["ghd", "gh", "run", "view"]
    assert json.loads(capsys.readouterr().out)["backend"] == "ghd"

    gh_calls = _install_fake_runner(scanner, monkeypatch, runs=runs, views=views, ghd_path=None)
    assert scanner.main(["--repo", "talos-hq/clud", "--json"]) == 0
    assert gh_calls[0][:3] == ["gh", "run", "list"]
    assert gh_calls[1][:3] == ["gh", "run", "view"]
    assert json.loads(capsys.readouterr().out)["backend"] == "gh"


def test_table_output_emits_followup_and_respects_byte_budget(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    runs = [
        _run_payload(5002, conclusion="failure", created_at="2026-12-25T15:00:00Z"),
        _run_payload(5001, conclusion="failure", created_at="2026-12-25T14:00:00Z"),
    ]
    views = {
        5002: {
            "databaseId": 5002,
            "workflowName": "CI",
            "conclusion": "failure",
            "jobs": [
                _job_payload(5100 + i, f"Very Long Diagnostic Job Name {i:03d} " + "x" * 60)
                for i in range(40)
            ],
        },
        5001: {
            "databaseId": 5001,
            "workflowName": "CI",
            "conclusion": "failure",
            "jobs": [
                _job_payload(5200 + i, f"Very Long Diagnostic Job Name {i:03d} " + "x" * 60)
                for i in range(40)
            ],
        },
    }
    _install_fake_runner(scanner, monkeypatch, runs=runs, views=views)

    assert scanner.main(["--repo", "talos-hq/clud", "--max-clusters", "40"]) == 0
    table_out = capsys.readouterr().out
    assert len(table_out.encode("utf-8")) <= scanner.MAX_OUTPUT_BYTES
    assert (
        "clud tool run github/ci_failure_report.py -- --repo talos-hq/clud --run 5002 --job 5100"
        in table_out
    )
    assert "truncated" in table_out.lower()

    assert scanner.main(["--repo", "talos-hq/clud", "--max-clusters", "40", "--json"]) == 0
    json_out = capsys.readouterr().out
    assert len(json_out.encode("utf-8")) <= scanner.MAX_JSON_BYTES
    parsed = json.loads(json_out)
    assert isinstance(parsed["clusters"], list)
    assert len(parsed["clusters"]) > 0


def test_followup_uses_clud_exe_when_set_in_session(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    runs = [
        _run_payload(6002, conclusion="failure", created_at="2026-12-25T15:00:00Z"),
        _run_payload(6001, conclusion="failure", created_at="2026-12-25T14:00:00Z"),
    ]
    views = {
        6002: {"databaseId": 6002, "jobs": [_job_payload(6202, "Lint")]},
        6001: {"databaseId": 6001, "jobs": [_job_payload(6201, "Lint")]},
    }
    _install_fake_runner(scanner, monkeypatch, runs=runs, views=views)
    monkeypatch.setenv("CLUD_EXE", "/usr/local/bin/clud")

    assert scanner.main(["--repo", "talos-hq/clud", "--json"]) == 0
    data = json.loads(capsys.readouterr().out)
    expected = (
        '"$CLUD_EXE" tool run github/ci_failure_report.py -- '
        "--repo talos-hq/clud --run 6002 --job 6202"
    )
    assert data["clusters"][0]["follow_up"] == expected


def test_all_green_runs_report_cleanly_without_job_queries(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    runs = [
        _run_payload(7002, conclusion="success"),
        _run_payload(7001, conclusion="success"),
    ]
    calls = _install_fake_runner(scanner, monkeypatch, runs=runs, views={})

    assert scanner.main(["--repo", "talos-hq/clud"]) == 0
    assert len(calls) == 1
    out = capsys.readouterr().out
    assert "No failing" in out


def test_invalid_repo_and_gh_error_return_nonzero(
    scanner: ModuleType, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    assert scanner.main(["--repo", "not a repo!!"]) == 1
    assert "ci_flake_scan:" in capsys.readouterr().err

    monkeypatch.setattr(scanner.shutil, "which", lambda _name: None)
    monkeypatch.setattr(
        scanner.RunningProcess,
        "run",
        lambda *args, **kwargs: SimpleNamespace(
            returncode=1, stdout="", stderr="HTTP 502 Bad Gateway"
        ),
    )
    assert scanner.main(["--repo", "talos-hq/clud"]) == 1
    assert "502" in capsys.readouterr().err


def test_an_unknown_conclusion_is_reprinted_as_github_spelled_it(scanner: ModuleType) -> None:
    (run,) = scanner.parse_runs('[{"databaseId": 1, "conclusion": "FAILURE"}]')
    assert run.conclusion.kind is scanner.ConclusionKind.FAILURE
    (failure,) = scanner.extract_failures(run, {"conclusion": "Brand_New", "jobs": []})
    assert failure.conclusion.kind is scanner.ConclusionKind.OTHER
    assert failure.conclusion.text == "brand_new"
