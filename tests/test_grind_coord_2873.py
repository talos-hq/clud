"""#2873: the /grind coordinator template and its workflow linter.

`grind-coord.js` is the template the /grind router tailors per run: one
worker at a time in the central checkout, a Sonnet chaperone per PR that only
watches and reports, fixups scheduled back through the central checkout ahead
of new tasks, and an in-flight cap for backpressure. `grind/lint_workflow.py`
must pass a tailored copy before launch. These tests run the real template
and the linter's simulated runs (mock agents, scripted chaperone events) and
prove the linter catches each failure mode of the FastLED run on
2026-11-20: a watcher storm, builds racing in one checkout, and a producer
that kept starting work while problems piled up.
"""

from __future__ import annotations

import importlib.util
import json
import shutil
import sys
from dataclasses import dataclass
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
    spec = importlib.util.spec_from_file_location("grind_lint_workflow", LINTER)
    assert spec
    assert spec.loader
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


def _args(**extra: JsonValue) -> dict[str, JsonValue]:
    args: dict[str, JsonValue] = {
        "repo": "/work/fastled",
        "github_repo": "FastLED/FastLED",
        "main": "master",
        "gate": {"commands": ["./lint", "./test --cpp"]},
        "policy": {"maxInFlight": 3, "maxFixups": 2, "maxWatches": 6},
        "tasks": [
            {"id": "5327", "issue": 5327},
            {"id": "5325", "issue": 5325, "after": ["5327"]},
            {"id": "5326", "issue": 5326, "after": ["5325"]},
            {"id": "5324", "issue": 5324},
            {"id": "5330", "issue": 5330},
            {"id": "5332", "issue": 5332},
            {"id": "5321", "issue": 5321, "gate": "human", "gate_reason": "needs hardware"},
            {"id": "5333", "issue": 5333, "after": ["5321"]},
        ],
    }
    args.update(extra)
    return args


def _lint(script: Path, args: dict[str, JsonValue], only: list[str] | None = None) -> list[Any]:
    findings, ran = LW.lint(script, _parsed(args), only)
    assert ran
    return findings


def _sim(tmp_path: Path, args: dict[str, JsonValue], scenario: str = "happy") -> dict:
    sc = next(s for s in LW.scenarios(_parsed(args)) if s.name == scenario)
    return _simulate_raw(tmp_path, args, sc)


def _labels(run: dict) -> list[str]:
    return [e["label"] for e in run["trace"] if e["ev"] == "start"]


def test_template_passes_every_simulated_scenario() -> None:
    findings = _lint(TEMPLATE, _args())
    assert findings == [], [f.text() for f in findings]


def test_template_passes_with_a_single_slot_and_no_fixups() -> None:
    findings = _lint(TEMPLATE, _args(policy={"maxInFlight": 1, "maxFixups": 0, "maxWatches": 1}))
    assert findings == [], [f.text() for f in findings]


@dataclass(frozen=True)
class _Mutant:
    old: str
    new: str
    rule: str
    only: tuple[str, ...] | None = None


MUTANTS: dict[str, _Mutant] = {
    # The 2026-11-20 storm: every interim watcher return started a fixer.
    "watch_storm": _Mutant(
        "  if (pr.get(task).watches >= POLICY.maxWatches) "
        "return settle(task, verdict === 'queued' ? 'left_in_queue' : 'stuck')\n",
        "",
        "GS106",
        ("wait_storm",),
    ),
    # Two builds in one checkout crashed zccache and timed out the lock.
    # Launch two ready tasks simultaneously via Promise.all so GS102 triggers
    # deterministically on the first tick instead of relying on a 2 ms timer race.
    "parallel_workers": _Mutant(
        "if (next && inFlight < POLICY.maxInFlight) { await runTask(next); continue }",
        "if (next && inFlight < POLICY.maxInFlight) { "
        "const second = ready()[1]; "
        "await Promise.all(second ? [runTask(next), runTask(second)] : [runTask(next)]); "
        "continue }",
        "GS102",
        ("happy",),
    ),
    "no_in_flight_cap": _Mutant(
        "next && inFlight < POLICY.maxInFlight",
        "next",
        "GS103",
        ("slow_queue",),
    ),
    "fixups_last": _Mutant(
        "  if (fixQueue.length) { await runFixup(fixQueue.shift()); continue }",
        "  if (fixQueue.length && !ready().length) { await runFixup(fixQueue.shift()); continue }",
        "GS104",
        ("fix_while_producing",),
    ),
    "fixups_dropped": _Mutant(
        "  if (fixQueue.length) { await runFixup(fixQueue.shift()); continue }",
        "",
        "GS104",
        ("red_check",),
    ),
    "stale_refixed": _Mutant(
        "if ((r.head_sha && r.head_sha !== p.head) || p.fixed.has(key)) {",
        "if (false) {",
        "GS113",
        ("stale_report", "fix_no_change"),
    ),
    "no_cleanup": _Mutant(
        "  if (dirty && !halted) { await cleanup(); continue }",
        "",
        "GS105",
        ("dirty_checkout",),
    ),
    "chaperone_on_session_model": _Mutant(
        "model: POLICY.chaperoneModel, schema: WATCH",
        "schema: WATCH",
        "GS107",
        ("happy",),
    ),
    "background_wait": _Mutant(
        "never run_in_background: you get no completion notification",
        "run it with run_in_background",
        "GS107",
        ("happy",),
    ),
    "worktree_worker": _Mutant(
        "{ label, phase: 'Produce', agentType: 'grind-worker'",
        "{ label, phase: 'Produce', isolation: 'worktree', agentType: 'grind-worker'",
        "GW003",
        None,
    ),
    "ignores_dependencies": _Mutant(
        "t.after.every(d => status.get(d) === 'merged')",
        "true",
        "GS108",
        ("happy",),
    ),
    "nondeterministic": _Mutant(
        "const A = args || {}",
        "const A = args || {}; const T0 = Date.now()",
        "GW002",
        None,
    ),
    # The regression DD-237 records: a PR left in the queue re-marked unstarted.
    "requeue_left_in_queue": _Mutant(
        "verdict === 'queued' ? 'left_in_queue' : 'stuck'",
        "verdict === 'queued' ? 'queued' : 'stuck'",
        "GS112",
        ("queue_storm",),
    ),
    "same_head_refixed": _Mutant("|| p.fixed.has(key)) {", ") {", "GS113", ("fix_no_change",)),
    "covered_open_counts_as_merged": _Mutant(
        "if (r.status === 'covered' && r.covered_state !== 'merged')",
        "if (false)",
        "GS108",
        ("covered_open",),
    ),
    "fix_settles_without_fixing": _Mutant(
        "    } else if (p.fixups >= POLICY.maxFixups) {",
        "    } else if (true) {",
        "GS104",
        ("red_check",),
    ),
    "unwatched_fix": _Mutant(
        "p.head = r.head_sha; rewatch(f.task) }",
        "p.head = r.head_sha; settle(f.task, 'stuck') }",
        "GS109",
        ("red_check",),
    ),
    "drops_report": _Mutant(
        "  report.push({ task: taskId, status: final, "
        "pr: pr.get(taskId) && pr.get(taskId).url })\n",
        "",
        "GS110",
        ("happy",),
    ),
    "lost_wakeup": _Mutant(
        "returned nothing' } }); notify() })",
        "returned nothing' } }) })",
        "GS111",
        ("happy",),
    ),
    "no_meta": _Mutant("export const meta = {", "const meta = {", "GW001", None),
    "unknown_role": _Mutant(
        "agentType: 'grind-chaperone'",
        "agentType: 'general-purpose'",
        "GW004",
        None,
    ),
    "nested_workflow": _Mutant(
        "phase('Finish')\n",
        "phase('Finish')\nawait workflow('grind-run')\n",
        "GW005",
        None,
    ),
}


@pytest.mark.parametrize("name", sorted(MUTANTS))
def test_linter_catches_each_broken_coordinator(tmp_path: Path, name: str) -> None:
    mutant = MUTANTS[name]
    old, new, rule, only = mutant.old, mutant.new, mutant.rule, mutant.only
    src = TEMPLATE.read_text(encoding="utf-8")
    assert old in src, f"mutant {name} no longer applies; update it with the template"
    mutated = src.replace(old, new)
    if only is None:
        findings = LW.static_findings(mutated)
    else:
        script = tmp_path / f"{name}.js"
        script.write_text(mutated, encoding="utf-8")
        findings = _lint(script, _args(), only=list(only))
    rules = {f.rule for f in findings}
    assert rule in rules, f"{name}: expected {rule}, got {sorted(rules)}"


def test_fixups_run_in_the_central_checkout_before_new_tasks(tmp_path: Path) -> None:
    args = _args()
    run = _sim(tmp_path, args, "fix_while_producing")
    assert "error" not in run, run["error"]
    labels = _labels(run)
    # Every runnable task went red once, and each got exactly one fixup, all
    # through the central checkout (one worker-type agent at a time).
    runnable = [t.id for t in LW.runnable(_parsed(args))]
    assert sorted(lab for lab in labels if lab.startswith("fixup:")) == sorted(
        f"fixup:{t}#1" for t in runnable
    )
    # The trace check owns the ordering rule (GS104) and exclusivity (GS102).
    sc = next(s for s in LW.scenarios(_parsed(args)) if s.name == "fix_while_producing")
    assert _check(args, sc, run) == []


def test_human_gate_and_its_dependents_wait(tmp_path: Path) -> None:
    run = _sim(tmp_path, _args())
    labels = _labels(run)
    assert "work:5321" not in labels
    assert "work:5333" not in labels
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert by_task["5321"] == "waiting_on_person"
    assert by_task["5333"] == "waiting_on_person"
    assert by_task["5326"] == "merged"


def test_critical_path_head_starts_first(tmp_path: Path) -> None:
    run = _sim(tmp_path, _args())
    assert _labels(run)[0] == "work:5327"


def test_failed_worker_blocks_only_its_dependents(tmp_path: Path) -> None:
    args = _args()
    args["tasks"] = [{"id": "a"}, {"id": "b", "after": ["a"]}, {"id": "c"}]
    sc = LW.Scenario("a_fails", "", {"a": LW.MockAnswers(worker="failed")})
    run = _simulate_raw(tmp_path, args, sc)
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert by_task == {"a": "failed", "b": "blocked", "c": "merged"}
    assert _check(args, sc, run) == []


def test_feature_branch_mode_targets_the_feature_and_opens_the_final_pr(tmp_path: Path) -> None:
    args = _args(feature={"branch": "grind/meta-5335-scratch"})
    run = _sim(tmp_path, args)
    starts = [e for e in run["trace"] if e["ev"] == "start"]
    work = next(e for e in starts if e["label"] == "work:5327")
    assert "Branch from origin/grind/meta-5335-scratch" in work["prompt"]
    assert "switch --discard-changes grind/meta-5335-scratch" in work["prompt"]
    assert starts[-1]["label"] == "feature-pr"
    assert "into master" in starts[-1]["prompt"]
    assert _lint(TEMPLATE, args, ["happy", "red_check"]) == []


def test_repo_without_merge_queue_merges_pinned(tmp_path: Path) -> None:
    run = _sim(tmp_path, _args(land="merge"))
    chap = next(
        e for e in run["trace"] if e["ev"] == "start" and e["label"].startswith("chaperone:")
    )
    assert "no merge queue" in chap["prompt"]
    assert "--match-head-commit h-5327-0" in chap["prompt"]


def test_push_script_gate_is_named_in_worker_prompts(tmp_path: Path) -> None:
    run = _sim(
        tmp_path,
        _args(gate={"push": "./push", "commands": ["soldr lint --host-only"]}),
        "red_check",
    )
    prompts = [
        e["prompt"]
        for e in run["trace"]
        if e["ev"] == "start" and e["label"].startswith(("work:", "fixup:"))
    ]
    assert prompts
    assert all("push only with `./push`" in p for p in prompts)
    assert all("`soldr lint --host-only`" in p for p in prompts)


def test_cli_reports_ok_and_json(tmp_path: Path) -> None:
    args_file = tmp_path / "args.json"
    args_file.write_text(json.dumps(_args()), encoding="utf-8")
    assert LW.main([str(TEMPLATE), "--args", str(args_file), "--scenario", "happy"]) == 0


def _run(tmp_path: Path, args: dict[str, JsonValue], sc: Any) -> dict:
    run = _simulate_raw(tmp_path, args, sc)
    assert "error" not in run, run["error"]
    return run


def _chain_args() -> dict[str, JsonValue]:
    return _args(tasks=[{"id": "a"}, {"id": "b", "after": ["a"]}, {"id": "c"}])


def test_open_covering_pr_blocks_dependents_until_it_merges(tmp_path: Path) -> None:
    run = _run(
        tmp_path, _chain_args(), LW.Scenario("open", "", {"a": LW.MockAnswers(worker="covered")})
    )
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert by_task == {"a": "covered_open", "b": "blocked", "c": "merged"}
    assert "work:b" not in _labels(run)


def test_merged_covering_pr_releases_dependents(tmp_path: Path) -> None:
    run = _run(
        tmp_path,
        _chain_args(),
        LW.Scenario("merged", "", {"a": LW.MockAnswers(worker="covered_merged")}),
    )
    assert "work:b" in _labels(run)


def test_a_fixup_with_nothing_to_change_is_not_repeated(tmp_path: Path) -> None:
    args = _chain_args()
    sc = LW.Scenario(
        "nc",
        "",
        {"a": LW.MockAnswers(chaperone=("red_check", "red_check", "merged"), fixup="no_change")},
    )
    run = _run(tmp_path, args, sc)
    assert [lab for lab in _labels(run) if lab.startswith("fixup:")] == ["fixup:a#1"]
    by_task = {t["task"]: t["status"] for t in run["result"]["tasks"]}
    assert by_task["a"] == "merged"
    assert _check(args, sc, run) == []


def test_a_checkout_that_stays_dirty_halts_central_work_and_still_reports(tmp_path: Path) -> None:
    args = _chain_args()
    sc = LW.Scenario("dirty", "", {}, ["a"], stuck_dirty=True)
    run = _run(tmp_path, args, sc)
    labels = _labels(run)
    cleanups = [lab for lab in labels if lab.startswith("cleanup:")]
    assert len(cleanups) == _parsed(args).policy.max_cleanups + 1
    # Nothing central runs after the last cleanup, but a's chaperone drains.
    after = labels[labels.index(cleanups[-1]) + 1 :]
    assert not [lab for lab in after if lab.startswith(("work:", "fixup:"))]
    result = run["result"]
    assert {t["task"]: t["status"] for t in result["tasks"]}["a"] == "merged"
    assert result["problems"][0]["kind"] == "checkout"


def test_null_policy_values_use_the_defaults() -> None:
    pol = _parsed({"policy": {"maxInFlight": None, "maxFixups": None}}).policy
    assert (pol.max_in_flight, pol.max_fixups) == (6, 3)
