"""#3163: unified grind-coord.js PR stacking simulation and invariant tests."""

from __future__ import annotations

import importlib.util
import json
import shutil
import sys
from pathlib import Path
from typing import Any

import pytest

from tests.json_types import JsonValue

ROOT = Path(__file__).resolve().parents[1]
TEMPLATE = ROOT / "crates/clud-bin/assets/workflows/grind-coord.js"
LINTER = ROOT / "crates/clud-bin/assets/tools/grind/lint_workflow.py"

pytestmark = pytest.mark.skipif(
    shutil.which("node") is None, reason="the simulated run needs Node.js"
)


def _linter():
    spec = importlib.util.spec_from_file_location("grind_lint_workflow_stack", LINTER)
    assert spec is not None
    assert spec.loader is not None
    mod = importlib.util.module_from_spec(spec)
    sys.modules[spec.name] = mod
    spec.loader.exec_module(mod)
    return mod


LW = _linter()


def _parsed(args: dict[str, JsonValue]) -> Any:
    return LW.parse_args(json.dumps(args))


def _simulate_raw(tmp_path: Path, args: dict[str, JsonValue], sc: Any) -> dict:
    return json.loads(LW.run_harness(shutil.which("node"), TEMPLATE, _parsed(args), sc, tmp_path))


def _check(args: dict[str, JsonValue], sc: Any, run: dict) -> list[Any]:
    return LW.check_trace(_parsed(args), sc, LW.parse_run(json.dumps(run)))


def _stack_args(
    n_tasks: int = 10,
    *,
    stack_size: int = 5,
    holding_mode: str = "draft_pr",
    attestation_mode: str = "enforcing",
    extra_tasks: list[dict[str, JsonValue]] | None = None,
    policy_extra: dict[str, JsonValue] | None = None,
) -> dict[str, JsonValue]:
    tasks: list[JsonValue] = [
        {"id": str(i + 1), "issue": i + 1, "affinity": "core"} for i in range(n_tasks)
    ]
    if extra_tasks:
        tasks.extend(extra_tasks)
    policy: dict[str, JsonValue] = {
        "maxInFlight": 2,
        "maxFixups": 3,
        "maxWatches": 6,
        "stackSize": stack_size,
        "holdingMode": holding_mode,
        "ejectAfterFixups": 2,
        "maxEjections": 3,
    }
    if policy_extra:
        policy.update(policy_extra)
    return {
        "repo": "/work/obs",
        "github_repo": "obs-rust/obs-studio",
        "main": "master",
        "gate": {
            "push": "./push",
            "commands": ["./test"],
            "attestation_mode": attestation_mode,
        },
        "policy": policy,
        "tasks": tasks,
    }


def _run(tmp_path: Path, args: dict[str, JsonValue], sc: Any) -> dict:
    run = _simulate_raw(tmp_path, args, sc)
    assert "error" not in run, run.get("error")
    return run


def _labels(run: dict) -> list[str]:
    return [e["label"] for e in run["trace"] if e["ev"] == "start"]


def test_ten_compatible_goals_produce_two_stacks_of_five_and_close_drafts_after_merge(
    tmp_path: Path,
) -> None:
    args = _stack_args(10, stack_size=5, holding_mode="draft_pr")
    sc = LW.Scenario("happy_10", "10 goals -> 2 stacks of 5")
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert len([x for x in labels if x.startswith("draft:")]) == 10
    assert len([x for x in labels if x.startswith("assemble:")]) == 2
    assert len([x for x in labels if x.startswith("close-drafts:")]) == 2
    # Every close-drafts:<stack> starts strictly AFTER its chaperone reports merged.
    for stack_id in ("stack-1", "stack-2"):
        merged_idx = next(
            i
            for i, e in enumerate(run["trace"])
            if e["ev"] == "end"
            and e["label"].startswith(f"chaperone:{stack_id}#")
            and (e.get("reply") or {}).get("verdict") == "merged"
        )
        close_idx = next(
            i
            for i, e in enumerate(run["trace"])
            if e["ev"] == "start" and e["label"] == f"close-drafts:{stack_id}"
        )
        assert close_idx > merged_idx
    assert _check(args, sc, run) == []
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert all(by_task[str(i)] == "merged" for i in range(1, 11))


def test_six_goals_produce_one_stack_of_five_and_one_direct_tail_promotion(
    tmp_path: Path,
) -> None:
    args = _stack_args(6, stack_size=5, holding_mode="draft_pr")
    sc = LW.Scenario("tail_1", "6 goals -> 5 + 1 promote")
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert len([x for x in labels if x.startswith("assemble:")]) == 1
    assert [x for x in labels if x.startswith("promote:")] == ["promote:6"]
    assert _check(args, sc, run) == []


def test_standalone_trust_surface_goal_never_enters_a_multi_pr_stack(tmp_path: Path) -> None:
    args = _stack_args(
        4,
        stack_size=5,
        extra_tasks=[{"id": "99", "issue": 99, "affinity": "core", "standalone": True}],
    )
    sc = LW.Scenario("standalone", "trust surface isolated")
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert "work:99" in labels
    assert "draft:99" not in labels
    assert len([x for x in labels if x.startswith("assemble:")]) == 1
    assert _check(args, sc, run) == []


def test_unattested_rollup_is_refused_from_chaperoning(tmp_path: Path) -> None:
    args = _stack_args(3, stack_size=5, attestation_mode="enforcing")
    sc = LW.Scenario(
        "unattested",
        "rollup missing attestation",
        answers={"stack-1": LW.MockAnswers(assemble="unattested")},
    )
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert "assemble:stack-1" in labels
    assert not any(x.startswith("chaperone:stack-1#") for x in labels)
    assert _check(args, sc, run) == []
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert by_task == {"1": "stuck", "2": "stuck", "3": "stuck"}


def test_unverified_rollup_is_refused_on_non_attested_repo(tmp_path: Path) -> None:
    args = _stack_args(3, stack_size=5, attestation_mode="none", holding_mode="branch_only")
    sc = LW.Scenario(
        "unverified",
        "rollup failed local gate",
        answers={"stack-1": LW.MockAnswers(assemble="unverified")},
    )
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert not any(x.startswith("chaperone:stack-1#") for x in labels)
    assert _check(args, sc, run) == []


def test_failing_rollup_fixes_then_ejects_culprit_and_lands_remaining_four(
    tmp_path: Path,
) -> None:
    args = _stack_args(5, stack_size=5, policy_extra={"ejectAfterFixups": 1, "maxFixups": 3})
    sc = LW.Scenario(
        "eject_one",
        "red -> fixup -> still red -> eject culprit -> remaining 4 merge",
        answers={"stack-1": LW.MockAnswers(chaperone=("red_check", "red_check", "merged"))},
    )
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert "fixup:stack-1#1" in labels
    assert "eject:stack-1#1" in labels
    assert "close-drafts:stack-1" in labels
    assert _check(args, sc, run) == []
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert list(by_task.values()).count("merged") == 4
    assert list(by_task.values()).count("ejected") == 1


def test_stack_of_ten_enforces_soft_diff_cap_early_flush_and_over_ten_closer_reconcile(
    tmp_path: Path,
) -> None:
    # Soft diff cap: 4 tasks x 600 LOC = 2400 >= 2000 triggers early flush before 10.
    args = _stack_args(
        6, stack_size=10, policy_extra={"maxStackLines": 2000, "maxPendingDrafts": 10}
    )
    sc = LW.Scenario(
        "soft_diff_flush",
        "flush at soft LOC cap before reaching 10",
        answers={str(i): LW.MockAnswers(diff_lines=600) for i in range(1, 7)},
    )
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert len([x for x in labels if x.startswith("assemble:")]) == 2
    assert _check(args, sc, run) == []

    # Custom > 10 (12 goals, stackSize=12): close-drafts prompt names issues #11+ reconciliation.
    args12 = _stack_args(12, stack_size=12, policy_extra={"maxStackLines": 20000})
    sc12 = LW.Scenario("custom_12", "12-goal custom stack closes #11+ post-merge")
    run12 = _run(tmp_path, args12, sc12)
    close_evt = next(
        e for e in run12["trace"] if e["ev"] == "start" and e["label"] == "close-drafts:stack-1"
    )
    assert "#11" in close_evt["prompt"]
    assert "#12" in close_evt["prompt"]
    assert _check(args12, sc12, run12) == []


def test_full_linter_passes_stacked_template() -> None:
    findings, ran = LW.lint(TEMPLATE, _parsed(_stack_args(7, stack_size=5)))
    assert ran
    assert findings == [], [f.text() for f in findings]


STACK_MUTANTS = {
    "batch_exceeds_stack_size": (
        "items.length >= POLICY.stackSize",
        "items.length >= POLICY.stackSize + 2",
        "SS103",
    ),
    "standalone_batched": (
        "const isStackable = (t) => POLICY.stackSize > 1 && !t.standalone",
        "const isStackable = (t) => POLICY.stackSize > 1",
        "SS103",
    ),
    "unattested_chaperoned": (
        "if (!receiptOk(r)) {",
        "if (false) {",
        "SS104",
    ),
    "closes_drafts_before_merge": (
        "if (r.verdict === 'merged') return settleStack(stackId, 'merged', r.merge_sha)",
        "if (r.verdict === 'waiting') closeStackDrafts(stackId); "
        "if (r.verdict === 'merged') return settleStack(stackId, 'merged', r.merge_sha)",
        "SS107",
    ),
    "no_tail_of_one_promote": (
        "if (items.length === 1) { await promoteSingle(bucket, items[0]); continue }",
        "if (false) { await promoteSingle(bucket, items[0]); continue }",
        "SS108",
    ),
    "admin_merge_forbidden": (
        "never --admin",
        "gh pr merge 1 --admin",
        "SS110",
    ),
}


@pytest.mark.parametrize("name", sorted(STACK_MUTANTS))
def test_stack_linter_catches_each_broken_stack_invariant(tmp_path: Path, name: str) -> None:
    old, new, rule = STACK_MUTANTS[name]
    src = TEMPLATE.read_text(encoding="utf-8")
    assert old in src, f"stack mutant {name} no longer applies"
    mutated = src.replace(old, new)
    if name == "batch_exceeds_stack_size":
        mutated = mutated.replace(
            "const batch = items.slice(0, POLICY.stackSize)",
            "const batch = items.slice(0, POLICY.stackSize + 2)",
        )
    script = tmp_path / f"{name}.js"
    script.write_text(mutated, encoding="utf-8")
    args = _stack_args(
        6,
        stack_size=5,
        extra_tasks=[{"id": "99", "issue": 99, "affinity": "core", "standalone": True}],
        policy_extra={"maxPendingDrafts": 8},
    )
    findings, ran = LW.lint(script, _parsed(args))
    assert ran
    rules = {f.rule for f in findings}
    assert rule in rules, f"{name}: expected {rule}, got {sorted(rules)}"


def test_multi_bucket_holding_bay_never_stalls_and_feature_stack_uses_distinct_branch_and_refs(
    tmp_path: Path,
) -> None:
    # Two buckets fill maxPendingDrafts=4 while each still has a task blocked on standalone 99.
    args = _stack_args(
        0,
        stack_size=5,
        policy_extra={"maxPendingDrafts": 4, "maxInFlight": 2},
        extra_tasks=[
            {"id": "1", "issue": 1, "affinity": "a"},
            {"id": "2", "issue": 2, "affinity": "a"},
            {"id": "3", "issue": 3, "affinity": "b"},
            {"id": "4", "issue": 4, "affinity": "b"},
            {"id": "5", "issue": 5, "affinity": "a", "after": ["99"]},
            {"id": "6", "issue": 6, "affinity": "b", "after": ["99"]},
            {"id": "99", "issue": 99, "affinity": "ops", "standalone": True},
        ],
    )
    args["feature"] = {"branch": "grind/meta-500-r1"}
    sc = LW.Scenario("multi_bucket_feature", "multi-bucket flush + feature Refs")
    run = _run(tmp_path, args, sc)
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert all(by_task[tid] == "merged" for tid in ("1", "2", "3", "4", "5", "6", "99"))
    assemble_evt = next(
        e for e in run["trace"] if e["ev"] == "start" and e["label"].startswith("assemble:")
    )
    assert "grind/stack-" in assemble_evt["prompt"]
    assert "Refs #1" in assemble_evt["prompt"]
    assert "Closes #1" not in assemble_evt["prompt"]
    assert _check(args, sc, run) == []


def test_eject_candidate_verdict_ejects_immediately_without_gs104(tmp_path: Path) -> None:
    args = _stack_args(4, stack_size=5)
    sc = LW.Scenario(
        "eject_cand",
        "chaperone reports eject_candidate directly",
        answers={"stack-1": LW.MockAnswers(chaperone=("eject_candidate", "merged"))},
    )
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    assert "eject:stack-1#1" in labels
    assert _check(args, sc, run) == []
