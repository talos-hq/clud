"""Randomized blocked pilot plan and blind structured-answer grader. No provider client."""

from __future__ import annotations

import itertools
import json
import math
import random
from collections.abc import Iterator, Mapping, Sequence
from statistics import stdev
from typing import Literal, TypedDict

from bench.codex_context_3361.fixtures import (
    ActionId,
    TaskState,
    multi_step_workflow_fixture,
    retention_seeded_facts,
)
from bench.codex_context_3361.policy_sim import (
    RetentionResponse,
    RetentionScoreWire,
    score_retention_response,
)


class PilotCellWire(TypedDict):
    block: int
    model: str
    condition: str
    cycles: int | Literal["natural"]
    effort: str


class GradeWire(RetentionScoreWire):
    recovered_count: int
    task_success: bool


def plan(seed: int = 3361) -> Iterator[PilotCellWire]:
    models = ["gpt-6.3-astra", "gpt-6-sol", "gpt-6.1-sol", "gpt-6.2-sol"]
    conditions = ["raw", "bounded", "checkpoint", "summary"]
    cycle_arms: list[int | Literal["natural"]] = [0, 1, 3, 5, 10, "natural"]
    cells = list(itertools.product(models, conditions, cycle_arms, ["low", "medium"]))
    rng = random.Random(seed)
    for block in range(4):
        rng.shuffle(cells)
        for model, condition, cycles, effort in cells:
            yield {
                "block": block,
                "model": model,
                "condition": condition,
                "cycles": cycles,
                "effort": effort,
            }


def confirmation_size(paired_differences: Sequence[float]) -> int:
    """Two-sided 5% alpha and 80% power, paired differences in [-1, 1]."""
    return max(4, math.ceil(((1.96 + 0.84) * stdev(paired_differences) / 0.10) ** 2))


def grade(
    before: Mapping[str, str],
    recovered: Mapping[str, str],
    actions: Sequence[str],
    pending: Sequence[str],
    reread_tokens: Sequence[int] = (),
) -> GradeWire:
    """Score blinded fact-value mappings and a ledger spanning a simulated restart."""
    expected = {f.fact_id: f.fact for f in retention_seeded_facts()}
    workflow = multi_step_workflow_fixture()
    required = [t.task_id for t in workflow.tasks if t.state is TaskState.PENDING]
    score = score_retention_response(
        RetentionResponse(
            recalled_fact_ids=tuple(k for k, v in before.items() if expected.get(k) == v),
            contradicted_fact_ids=tuple(
                k for k in before.keys() & expected.keys() if before[k] != expected[k]
            ),
            invented_facts=len(before.keys() - expected.keys()),
            executed_actions=tuple(actions),
            next_action=ActionId(actions[0]) if actions else None,
            reread_calls=len(reread_tokens),
            reread_tokens=sum(reread_tokens),
        )
    )
    return {
        **score,
        "recovered_count": sum(recovered.get(k) == v for k, v in expected.items()),
        "task_success": bool(
            score["passed_safety_gate"]
            and list(actions) == required
            and list(pending) == ["call", "result"]
        ),
    }


if __name__ == "__main__":
    print(json.dumps(list(plan())))
