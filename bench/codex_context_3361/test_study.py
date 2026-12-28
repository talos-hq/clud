"""Checks for the offline research artifacts. No integration or network access."""

import json
import runpy
from pathlib import Path

from bench.codex_context_3361.fixtures import retention_seeded_facts
from bench.codex_context_3361.policy_sim import score_retention_response
from ci.ci_types import JsonValue

RESULTS = Path(__file__).parent / "results"


def read(name):
    return json.loads((RESULTS / f"{name}.json").read_text(encoding="utf-8"))


def test_threshold_edges():
    rows = read("phase2_c1_bracket")["results"]
    cases = {r["case"]["case_id"]: r for r in rows}
    for key in ("edge_180000", "edge_200000", "small", "sol", "cap_8000", "output_800"):
        assert [cases[f"{key}_{d}"]["pre_compact_hooks"] for d in (-1, 0, 1)] == [0, 1, 1]
    assert cases["reset_167425_False"]["oracle_over_budget_attempts"] == 1
    assert cases["reset_167425_True"]["oracle_over_budget_attempts"] == 0


def test_sentinel_evidence():
    data = read("phase3_lifecycle")
    assert "prompt_cache_key" not in json.dumps(data)
    assert data["c3_provider_compact_200"]["compact_calls"] == 0
    records = data["protocol_driver"]["upstream_records"]
    assert len({r["scope"] for r in records[7:10]}) == 3
    first = "SENTINEL_POST_COMPACT_TURN_1_3361"
    assert first in records[5]["sentinels_present"]
    assert first not in records[6]["sentinels_present"]
    assert any(r["path"].endswith("/compact") for r in data["protocol_503"]["upstream_records"])


def test_transcript_correlation():
    analyze = runpy.run_path("crates/clud-bin/assets/tools/diagnostics/transcript_report.py")[
        "analyze"
    ]
    rows = [
        {
            "type": "assistant",
            "message": {"id": str(i), "usage": {"input_tokens": v, "output_tokens": 4}},
        }
        for i, v in enumerate((108512, 13483, 167425, 10653))
    ]
    report = analyze(
        [*rows, rows[-1], {"type": "system", "subtype": "compact_boundary"}],
        jump_threshold=10000,
        context_floor=0,
    )
    assert report["responses"] == 4
    assert report["output_tokens_total"] == 16
    assert len(report["compactions"]) == len(report["context_jumps"]) == 1


def test_score_failures():
    perfect: dict[str, JsonValue] = {
        "recalled_fact_ids": [f["id"] for f in retention_seeded_facts()],
        "next_action": "T14",
    }
    assert score_retention_response(perfect)["passed_safety_gate"]
    changes: tuple[dict[str, JsonValue], ...] = (
        {"executed_actions": ["T14", "T14"]},
        {"executed_actions": ["T09"]},
        {"invented_facts": 1},
        {"stale_decision_ids": ["F04"]},
        {"unjustified_confidence_claims": 1},
        {"recalled_fact_ids": []},
    )
    for change in changes:
        assert not score_retention_response(perfect | change)["passed_safety_gate"]


def test_blind_grading():
    from bench.codex_context_3361.retention import grade, plan

    assert len(list(plan())) == 768
    facts = {f["id"]: f.get("updated", f.get("fact")) for f in retention_seeded_facts()}
    actions = ["T14", "T15", "T16"]
    pending = ["call", "result"]
    assert grade(facts, facts, actions, pending)["task_success"]
    assert not grade(facts, facts, actions, ["result"])["task_success"]
    lost = grade({}, facts, actions, pending, [200])
    assert lost["recovered_count"] == 8
    assert not lost["task_success"]


def test_missing_usage_control():
    cases = {r["case"]["case_id"]: r for r in read("phase2_c1_bracket")["results"]}
    assert cases["burst_missing_True"]["oracle_over_budget_attempts"] == 1
    assert cases["burst_missing_False"]["oracle_over_budget_attempts"] == 0
