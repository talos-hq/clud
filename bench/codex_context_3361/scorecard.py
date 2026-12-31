"""Build per-route scorecards without exporting conversation or request identifiers."""

from __future__ import annotations

import csv
import json
import math
from collections.abc import Iterable, Iterator, Sequence
from dataclasses import dataclass, replace
from pathlib import Path
from statistics import mean
from typing import TypedDict

from bench.codex_context_3361.policy_sim import (
    MODEL_EFFECTIVE_LIMITS,
    HeldOutSession,
    PolicyName,
    PolicySpec,
    aggregate_policy,
    simulate_session,
)
from bench.codex_context_3361.wire import CaseResultWire


class ScoreRow(TypedDict, total=False):
    """One CSV row. Columns appear in the order the rows first use them."""

    harness: str
    route: str
    model: str
    workload: str
    policy: PolicyName
    max_context_tokens: int | None
    auto_compact_window: int | None
    use_high_water_mark: bool
    tool_cap_multiplier: float
    sample_size_sessions: int
    observed_trigger_range: list[int] | int | None
    min_headroom_tokens: int
    sessions_with_over_budget: int
    over_budget_rate_ucb95: float
    total_over_budget_attempts: int
    sessions_with_context_error: int
    context_error_rate_ucb95: float | None
    total_compact_cycles: int
    total_provider_calls: int
    no_progress_compact_cycles: int
    cycles_per_100_useful_turns_ci95: list[float]
    cache_reuse_ci95: list[float] | float | None
    tokens_per_useful_turn_ci95: list[float]
    passes_simulated_budget_only: bool
    growth_quantiles: list[int]
    absolute_error_quantiles: list[int]
    cycles_per_100k: float
    max_idle_streak: int
    next_cycle_turns: float | None
    cached: int
    uncached: int
    output: int
    rewarm_turns: int
    freed: int
    actual_context_errors: int | None
    latency_ms: int
    exit_code: int
    provider_compact_calls: int


def parse_sweep_results(raw: str) -> list[CaseResultWire]:
    results: list[CaseResultWire] = json.loads(raw)["results"]
    return results


@dataclass(frozen=True)
class RecordedRequest:
    model: str
    path: str


@dataclass(frozen=True)
class RecordedRun:
    exit_code: int
    requests: tuple[RecordedRequest, ...]


def parse_lifecycle_runs(raw: str) -> dict[str, RecordedRun]:
    """The recorded scenarios by name, without the report's header fields."""
    return {
        name: RecordedRun(
            exit_code=run["exit_code"],
            requests=tuple(RecordedRequest(r["model"], r["path"]) for r in run["upstream_records"]),
        )
        for name, run in json.loads(raw).items()
        if isinstance(run, dict)
    }


def quantiles(values: list[int]) -> list[int]:
    ordered = sorted(values)
    return [ordered[math.ceil(q * len(values)) - 1] for q in (0.5, 0.95, 0.99, 1)]


def simulation_rows(
    policies: Iterable[PolicySpec], sessions: Sequence[HeldOutSession]
) -> Iterator[ScoreRow]:
    for workload in sorted({s.workload for s in sessions}):
        subset = [s for s in sessions if s.workload == workload]
        switched = subset[0].switched_model()
        for model in MODEL_EFFECTIVE_LIMITS:
            if switched and model != subset[0].initial_model:
                continue
            group = [replace(s, initial_model=model) for s in subset]
            for policy in policies:
                rows = [simulate_session(s, policy) for s in group]
                stats = aggregate_policy(policy, group)
                intervals = [i for r in rows for i in r.intervals]
                growth = [v for r in rows for v in r.growth if v > 0]
                yield {
                    "harness": "2.1.355 formula",
                    "route": "simulation",
                    "model": model + (f" -> {switched}" if switched else ""),
                    "workload": workload,
                    **stats,
                    "growth_quantiles": quantiles(growth),
                    "absolute_error_quantiles": quantiles([v for r in rows for v in r.errors]),
                    "cycles_per_100k": round(
                        stats["total_compact_cycles"] * 100000 / sum(growth), 3
                    ),
                    "max_idle_streak": max(r.max_idle_streak for r in rows),
                    "next_cycle_turns": round(mean(intervals), 2) if intervals else None,
                    "cached": sum(r.cached for r in rows),
                    "uncached": sum(r.uncached for r in rows),
                    "output": sum(r.output for r in rows),
                    "rewarm_turns": sum(r.rewarm_turns for r in rows),
                    "freed": sum(r.freed for r in rows),
                }


def observed_rows(folder: Path) -> Iterator[ScoreRow]:
    for name in ("phase2_sweep", "phase2_c1_bracket"):
        for r in parse_sweep_results((folder / f"{name}.json").read_text()):
            case = r["case"]
            req = r["requests"]
            inputs = [x["returned_input_tokens"] or 0 for x in req]
            cached = sum(x["returned_cached_tokens"] or 0 for x in req)
            errors = r["message_guard_rejections"]
            attempts = r["oracle_over_budget_attempts"]
            yield {
                "harness": "2.1.355",
                "route": "synthetic Messages",
                "model": "gpt-6.2-sol" if case["model"].endswith("sol") else "gpt-6.3-astra",
                "policy": PolicyName(case["case_id"]),
                "workload": case["trace_name"],
                "max_context_tokens": case["max_context_tokens"],
                "auto_compact_window": case["auto_compact_window"],
                "sample_size_sessions": 1,
                "observed_trigger_range": r["triggered_after_input_tokens"],
                "total_over_budget_attempts": attempts,
                "over_budget_rate_ucb95": 1 if attempts else 0.95,
                "actual_context_errors": errors,
                "context_error_rate_ucb95": 1 if errors else 0.95,
                "total_compact_cycles": r["pre_compact_hooks"],
                "total_provider_calls": len(req),
                "cached": cached,
                "uncached": sum(inputs) - cached,
                "latency_ms": r["elapsed_ms"],
                "cache_reuse_ci95": round(cached / sum(inputs), 4) if sum(inputs) else None,
                "exit_code": r["exit_code"],
                "min_headroom_tokens": case["oracle_budget"]
                - max(
                    case["true_inputs"][
                        : r["pre_compact_messages"] // 2 if r["pre_compact_messages"] else None
                    ]
                    or inputs
                ),
            }


def bridge_rows(folder: Path) -> Iterator[ScoreRow]:
    runs = parse_lifecycle_runs((folder / "phase3_lifecycle.json").read_text())
    for workload, run in runs.items():
        real = workload.startswith(("c3_", "c6_"))
        for model in sorted({r.model for r in run.requests}):
            subset = [r for r in run.requests if r.model == model]
            yield {
                "harness": "2.1.355" if real else "protocol",
                "route": "bridge e408e36a",
                "model": model,
                "policy": PolicyName("872000/180000"),
                "workload": workload,
                "sample_size_sessions": 1,
                "exit_code": run.exit_code,
                "total_provider_calls": len(subset),
                "provider_compact_calls": sum(r.path.endswith("/compact") for r in subset),
                "actual_context_errors": 0 if real else None,
                "context_error_rate_ucb95": 0.95 if real else None,
            }


def generate(
    folder: Path, policies: Sequence[PolicySpec], sessions: Sequence[HeldOutSession]
) -> None:
    folder.mkdir(parents=True, exist_ok=True)
    rows = list(simulation_rows(policies, sessions))
    if (folder / "phase2_sweep.json").exists() and (folder / "phase2_c1_bracket.json").exists():
        rows.extend(observed_rows(folder))
    if (folder / "phase3_lifecycle.json").exists():
        rows.extend(bridge_rows(folder))
    fields = list(dict.fromkeys(k for row in rows for k in row))
    fields.extend(
        ["retained_constraints", "task_success", "repeated_effects", "tokens_per_success"]
    )
    with (folder / "scorecard.csv").open("w", newline="", encoding="utf-8") as stream:
        writer = csv.DictWriter(stream, fields, lineterminator="\n")
        writer.writeheader()
        writer.writerows(rows)
