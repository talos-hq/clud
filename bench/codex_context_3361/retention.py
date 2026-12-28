"""Randomized blocked pilot plan and blind structured-answer grader. No provider client."""

from __future__ import annotations

import itertools
import json
import math
import random
from statistics import stdev

from bench.codex_context_3361.fixtures import multi_step_workflow_fixture, retention_seeded_facts
from bench.codex_context_3361.policy_sim import score_retention_response


def plan(seed=3361):
    models = ["gpt-6.3-astra", "gpt-6-sol", "gpt-6.1-sol", "gpt-6.2-sol"]
    conditions = ["raw", "bounded", "checkpoint", "summary"]
    cells = list(
        itertools.product(models, conditions, [0, 1, 3, 5, 10, "natural"], ["low", "medium"])
    )
    rng = random.Random(seed)
    for block in range(4):
        rng.shuffle(cells)
        for model, condition, cycles, effort in cells:
            yield dict(block=block, model=model, condition=condition, cycles=cycles, effort=effort)


def confirmation_size(paired_differences):
    """Two-sided 5% alpha and 80% power, paired differences in [-1, 1]."""
    return max(4, math.ceil(((1.96 + 0.84) * stdev(paired_differences) / 0.10) ** 2))


def grade(before, recovered, actions, pending, reread_tokens=()):
    """Score blinded fact-value mappings and a ledger spanning a simulated restart."""
    expected = {f["id"]: f.get("updated", f.get("fact")) for f in retention_seeded_facts()}
    workflow = multi_step_workflow_fixture()
    raw_tasks = workflow["tasks"]
    required = [
        t["id"]
        for t in (raw_tasks if isinstance(raw_tasks, list) else [])
        if isinstance(t, dict) and t.get("status") == "pending"
    ]
    report = score_retention_response(
        dict(
            recalled_fact_ids=[k for k, v in before.items() if expected.get(k) == v],
            contradicted_fact_ids=[
                k for k in before.keys() & expected.keys() if before[k] != expected[k]
            ],
            invented_facts=len(before.keys() - expected.keys()),
            executed_actions=actions,
            next_action=actions[0] if actions else None,
            reread_calls=len(reread_tokens),
            reread_tokens=sum(reread_tokens),
        )
    )
    report["recovered_count"] = sum(recovered.get(k) == v for k, v in expected.items())
    report["task_success"] = bool(
        report["passed_safety_gate"] and actions == required and pending == ["call", "result"]
    )
    return report


if __name__ == "__main__":
    print(json.dumps(list(plan())))
