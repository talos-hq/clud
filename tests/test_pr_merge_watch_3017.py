"""#3017: ruleset-required status checks and empty-rollup grace guards."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / "crates" / "clud-bin" / "assets" / "tools" / "github" / "pr_merge_watch.py"


@pytest.fixture
def watcher():
    name = "clud_test_pr_merge_watch_3017"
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


class Clock:
    """Fake monotonic clock advanced by sleep."""

    def __init__(self) -> None:
        self.now = 1000.0

    def monotonic(self) -> float:
        return self.now

    def sleep(self, seconds: float) -> None:
        self.now += seconds


def opts(watcher):
    return watcher.CancelOptions(
        {"fail", "review", "closed"}, watcher.CancelMode.RUNS, 30, False, False, True, False
    )


def snap(watcher, head="aaa111", base="main", mergeable="MERGEABLE", merge_state=None):
    return watcher.PRSnapshot(
        4409,
        watcher.PRState.OPEN,
        mergeable,
        head,
        base,
        "feat",
        watcher.MergeState.CLEAN if merge_state is None else merge_state,
    )


def gate(watcher, checks=(), *, head="aaa111", runs=None, check_runs=None):
    head_checks = None
    if runs is not None or check_runs is not None:
        head_checks = watcher.HeadChecks(
            watcher.parse_checks(list(check_runs or [])),
            watcher.parse_workflow_runs(list(runs or [])),
            [],
        )
    return watcher.GateSnapshot(
        pr=snap(watcher, head=head),
        checks=list(checks),
        human_review_ids=frozenset(),
        coderabbit_probe=watcher.CodeRabbitProbe(watcher.CodeRabbitProbeState.NOT_DETECTED, 0),
        coderabbit=watcher.CodeRabbitObservation(watcher.CodeRabbitState.QUIET),
        head_checks=head_checks,
    )


@pytest.fixture
def env(watcher, tmp_path, monkeypatch):
    clock = Clock()
    monkeypatch.setattr(watcher.time, "monotonic", clock.monotonic)
    monkeypatch.setattr(watcher.time, "sleep", clock.sleep)
    monkeypatch.setattr(watcher, "emit_progress_report", lambda *a, **k: None)
    monkeypatch.setattr(watcher, "_resolve_origin_repo", lambda: "forge-ci/soldr")
    monkeypatch.setattr(watcher.PRSnapshot, "fetch", lambda *a: snap(watcher))
    monkeypatch.setattr(watcher, "fetch_workflow_presence", lambda *a: True)
    monkeypatch.setattr(watcher, "fetch_workflow_texts", lambda *a: None)
    monkeypatch.setattr(watcher, "fetch_head_commit_message", lambda *a: "feat: runner fallback")
    monkeypatch.setattr(watcher, "cancel_pr_runs", lambda *a, **k: 0)
    log = watcher.WatchLog.create(4409, "forge-ci/soldr", root=tmp_path)
    state = {"clock": clock, "log": log, "polls": 0}

    def set_gates(fn):
        def gates(*_a, **_k):
            state["polls"] += 1
            return fn(state["polls"])

        monkeypatch.setattr(watcher, "fetch_gate_snapshot", gates)

    state["set_gates"] = set_gates
    return state


def run(watcher, env, *, timeout=600, no_checks_grace=60, require=None):
    with pytest.raises(SystemExit) as exc:
        watcher.watch(
            watcher.WatchConfig(
                4409,
                "forge-ci/soldr",
                20,
                timeout,
                require,
                opts(watcher),
                env["log"],
                no_checks_grace=no_checks_grace,
            )
        )
    return exc.value.code


def events(env) -> list[dict]:
    return [json.loads(line) for line in env["log"].path.read_text().splitlines()]


# ---- Requirement 1: ruleset-required status checks ----


def test_fetch_required_checks_reads_rulesets_when_classic_protection_is_404(
    watcher, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[str] = []

    def fake_gh_json(*args):
        path = args[-1]
        calls.append(path)
        if path == "repos/forge-ci/soldr/branches/main/protection/required_status_checks":
            return None  # HTTP 404: Branch not protected
        if path == "repos/forge-ci/soldr/rules/branches/main":
            return [
                {"type": "merge_queue", "parameters": {"merge_method": "SQUASH"}},
                {
                    "type": "required_status_checks",
                    "parameters": {
                        "strict_required_status_checks_policy": False,
                        "required_status_checks": [
                            {"context": "CI summary", "integration_id": 15368}
                        ],
                    },
                    "ruleset_id": 25877035,
                },
            ]
        raise AssertionError(f"unexpected gh_json call: {args}")

    monkeypatch.setattr(watcher, "gh_json", fake_gh_json)
    assert watcher.fetch_required_check_names("forge-ci/soldr", "main") == {"CI summary"}
    assert calls == [
        "repos/forge-ci/soldr/branches/main/protection/required_status_checks",
        "repos/forge-ci/soldr/rules/branches/main",
    ]


def test_fetch_required_checks_unions_classic_and_ruleset_checks(
    watcher, monkeypatch: pytest.MonkeyPatch
) -> None:
    calls: list[str] = []

    def fake_gh_json(*args):
        path = args[-1]
        calls.append(path)
        if path == "repos/o/r/branches/main/protection/required_status_checks":
            return {
                "contexts": ["legacy"],
                "checks": [{"context": "linux", "app_id": 15368}],
            }
        if path == "repos/o/r/rules/branches/main":
            return [
                {"type": "deletion"},
                {
                    "type": "required_status_checks",
                    "parameters": {
                        "required_status_checks": [
                            {"context": "CI summary", "integration_id": 15368},
                            {"context": "linux"},
                        ]
                    },
                },
                {
                    "type": "required_status_checks",
                    "parameters": {"required_status_checks": [{"context": "lint"}]},
                },
            ]
        raise AssertionError(f"unexpected gh_json call: {args}")

    monkeypatch.setattr(watcher, "gh_json", fake_gh_json)
    assert watcher.fetch_required_check_names("o/r", "main") == {
        "legacy",
        "linux",
        "CI summary",
        "lint",
    }
    assert len(calls) == 2


def test_fetch_required_checks_handles_missing_endpoints_gracefully(
    watcher, monkeypatch: pytest.MonkeyPatch
) -> None:
    # Classic present, ruleset 403/404 -> classic checks still returned.
    monkeypatch.setattr(
        watcher,
        "gh_json",
        lambda *args: {"contexts": ["linux"]} if "protection/" in args[-1] else None,
    )
    assert watcher.fetch_required_check_names("o/r", "main") == {"linux"}

    # Classic 404, ruleset readable with no required_status_checks rules -> empty set.
    monkeypatch.setattr(
        watcher,
        "gh_json",
        lambda *args: [{"type": "deletion"}] if "rules/branches/" in args[-1] else None,
    )
    assert watcher.fetch_required_check_names("o/r", "main") == set()

    # Both unavailable -> None.
    monkeypatch.setattr(watcher, "gh_json", lambda *args: None)
    assert watcher.fetch_required_check_names("o/r", "main") is None


# ---- Requirement 2: never exit NO_CHECKS while required checks are known ----


@pytest.mark.parametrize("with_rest", [False, True])
def test_ruleset_required_check_empty_rollup_past_grace_waits_until_green(
    watcher, env, monkeypatch: pytest.MonkeyPatch, with_rest: bool
) -> None:
    """Classic protection 404 + ruleset requires `CI summary`: empty rollup past
    60 s grace stays pending and goes green once `CI summary` registers."""

    def fake_gh_json(*args):
        path = args[-1]
        if path.endswith("/protection/required_status_checks"):
            return None
        if path.endswith("/rules/branches/main"):
            return [
                {
                    "type": "required_status_checks",
                    "parameters": {"required_status_checks": [{"context": "CI summary"}]},
                }
            ]
        return None

    monkeypatch.setattr(watcher, "gh_json", fake_gh_json)

    def gates(_n):
        elapsed = env["clock"].now - 1000.0
        if elapsed < 120:
            return gate(watcher, runs=[], check_runs=[]) if with_rest else gate(watcher)
        row = watcher.CheckRow("CI summary", "pass", watcher.CheckRowState.SUCCESS)
        if with_rest:
            run_obj = {
                "id": 900,
                "head_sha": "aaa111",
                "event": "pull_request",
                "status": "completed",
                "conclusion": "success",
                "path": ".github/workflows/ci.yml",
                "created_at": "2026-12-01T00:00:00Z",
            }
            check_obj = {
                "id": 10,
                "name": "CI summary",
                "head_sha": "aaa111",
                "status": "completed",
                "conclusion": "success",
                "details_url": "https://github.com/forge-ci/soldr/actions/runs/900/job/10",
            }
            return gate(watcher, [row], runs=[run_obj], check_runs=[check_obj])
        return gate(watcher, [row])

    env["set_gates"](gates)
    assert run(watcher, env, no_checks_grace=60, timeout=300) == watcher.EXIT_GREEN
    assert env["clock"].now - 1000.0 >= 120


@pytest.mark.parametrize("with_rest", [False, True])
def test_ruleset_required_check_empty_rollup_never_exits_no_checks_on_grace(
    watcher, env, monkeypatch: pytest.MonkeyPatch, with_rest: bool
) -> None:
    monkeypatch.setattr(watcher, "fetch_required_check_names", lambda *a: {"CI summary"})
    env["set_gates"](
        lambda _n: gate(watcher, runs=[], check_runs=[]) if with_rest else gate(watcher)
    )
    code = run(watcher, env, no_checks_grace=60, timeout=180)
    assert code == watcher.EXIT_TIMEOUT
    assert not [e for e in events(env) if e.get("event") == "no_checks"]


def test_rollup_fallback_with_missing_required_check_stays_pending(
    watcher, env, monkeypatch: pytest.MonkeyPatch
) -> None:
    """When REST head_checks is unavailable, an advisory pass must not go green
    while a ruleset-required check has no check run yet."""
    monkeypatch.setattr(watcher, "fetch_required_check_names", lambda *a: {"CI summary"})

    def gates(_n):
        elapsed = env["clock"].now - 1000.0
        rows = [watcher.CheckRow("lint", "pass", watcher.CheckRowState.SUCCESS)]
        if elapsed >= 100:
            rows.append(watcher.CheckRow("CI summary", "pass", watcher.CheckRowState.SUCCESS))
        return gate(watcher, rows)

    env["set_gates"](gates)
    assert run(watcher, env, no_checks_grace=60, timeout=300) == watcher.EXIT_GREEN
    assert env["clock"].now - 1000.0 >= 100


def test_skip_ci_with_known_required_checks_exits_never_reported_not_no_checks(
    watcher, env, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(watcher, "fetch_required_check_names", lambda *a: {"CI summary"})
    monkeypatch.setattr(watcher, "fetch_head_commit_message", lambda *a: "docs: typo [skip ci]")
    env["set_gates"](lambda _n: gate(watcher))
    assert run(watcher, env, no_checks_grace=60, timeout=180) == watcher.EXIT_NEVER_REPORTED


# ---- Requirement 3: active workflow run guard on empty_after_grace ----


@pytest.mark.parametrize("status", ["queued", "in_progress", "waiting", "pending", "requested"])
@pytest.mark.parametrize("via_rest_fallback", [False, True])
def test_active_workflow_run_blocks_empty_after_grace_until_checks_register(
    watcher, env, monkeypatch: pytest.MonkeyPatch, status: str, via_rest_fallback: bool
) -> None:
    """With no known required checks and an empty rollup, an active Actions run
    on head_sha must prevent the 60 s empty_after_grace NO_CHECKS exit."""
    monkeypatch.setattr(watcher, "fetch_required_check_names", lambda *a: None)
    active_run = {
        "id": 701,
        "head_sha": "aaa111",
        "head_branch": "feat",
        "event": "pull_request",
        "status": status,
        "conclusion": None,
        "path": ".github/workflows/ci.yml",
        "created_at": "2026-12-01T00:00:00Z",
    }
    if via_rest_fallback:
        monkeypatch.setattr(
            watcher,
            "fetch_head_workflow_runs",
            lambda _repo, _sha: (
                watcher.parse_workflow_runs([active_run]) if env["clock"].now - 1000.0 < 120 else []
            ),
        )

    def gates(_n):
        elapsed = env["clock"].now - 1000.0
        if elapsed < 120:
            if via_rest_fallback:
                return gate(watcher)
            return gate(watcher, runs=[active_run], check_runs=[])
        row = watcher.CheckRow("linux", "pass", watcher.CheckRowState.SUCCESS)
        done_run = {**active_run, "status": "completed", "conclusion": "success"}
        check_obj = {
            "id": 22,
            "name": "linux",
            "head_sha": "aaa111",
            "status": "completed",
            "conclusion": "success",
            "details_url": "https://github.com/forge-ci/soldr/actions/runs/701/job/22",
        }
        return gate(watcher, [row], runs=[done_run], check_runs=[check_obj])

    env["set_gates"](gates)
    assert run(watcher, env, no_checks_grace=60, timeout=300) == watcher.EXIT_GREEN
    assert env["clock"].now - 1000.0 >= 120


def test_active_workflow_run_finishing_with_no_checks_eventually_exits_no_checks(
    watcher, env, monkeypatch: pytest.MonkeyPatch
) -> None:
    """Once the active run completes without registering checks (and no required
    checks are known), the watcher can conclude NO_CHECKS after grace."""
    monkeypatch.setattr(watcher, "fetch_required_check_names", lambda *a: None)

    def fake_runs(_repo, _sha):
        elapsed = env["clock"].now - 1000.0
        status = "in_progress" if elapsed < 100 else "completed"
        run = {"id": 702, "head_sha": "aaa111", "event": "pull_request", "status": status}
        return watcher.parse_workflow_runs([run])

    monkeypatch.setattr(watcher, "fetch_head_workflow_runs", fake_runs)
    env["set_gates"](lambda _n: gate(watcher))
    assert run(watcher, env, no_checks_grace=60, timeout=400) == watcher.EXIT_NO_CHECKS
    assert env["clock"].now - 1000.0 >= 100


# ---- Deterministic NO_CHECKS cases continue to work ----


def test_no_checks_deterministic_cases_continue_to_work(
    watcher, env, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setattr(watcher, "fetch_required_check_names", lambda *a: None)
    monkeypatch.setattr(watcher, "fetch_head_workflow_runs", lambda *a: [])
    env["set_gates"](lambda _n: gate(watcher))
    assert run(watcher, env, no_checks_grace=60, timeout=300) == watcher.EXIT_NO_CHECKS
    no_checks_ev = [e for e in events(env) if e.get("event") == "no_checks"][-1]
    assert no_checks_ev["reason"] == "empty_after_grace"
