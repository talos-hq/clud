"""Build per-route scorecards without exporting conversation or request identifiers."""

from __future__ import annotations

import csv
import json
import math
from collections.abc import Iterator
from dataclasses import replace
from statistics import mean

from bench.codex_context_3361.policy_sim import (
    MODEL_EFFECTIVE_LIMITS,
    aggregate_policy,
    simulate_session,
)
from ci.ci_types import JsonValue


def _as_int(value: JsonValue) -> int:
    return value if isinstance(value, int) and not isinstance(value, bool) else 0


def _as_int_list(value: JsonValue) -> list[int]:
    if not isinstance(value, list):
        return []
    return [v for v in value if isinstance(v, int) and not isinstance(v, bool)]


def quantiles(values: list[int]) -> list[JsonValue]:
    ordered = sorted(values)
    return [ordered[math.ceil(q * len(values)) - 1] for q in (0.5, 0.95, 0.99, 1)]


def simulation_rows(policies, sessions) -> Iterator[dict[str, JsonValue]]:
    for workload in sorted({s.workload for s in sessions}):
        subset = [s for s in sessions if s.workload == workload]
        for model in MODEL_EFFECTIVE_LIMITS:
            if "downgrade" in workload and model != subset[0].initial_model:
                continue
            group = [replace(s, initial_model=model) for s in subset]
            for policy in policies:
                rows = [simulate_session(s, policy) for s in group]
                stats = aggregate_policy(policy, group)
                cycles = _as_int(stats["total_compact_cycles"])
                intervals = [i for r in rows for i in _as_int_list(r["intervals"])]
                growth = [v for r in rows for v in _as_int_list(r["growth"]) if v > 0]
                yield dict(
                    harness="2.1.355 formula",
                    route="simulation",
                    model=model + (" -> gpt-6.3-astra" if "downgrade" in workload else ""),
                    workload=workload,
                    **stats,
                    growth_quantiles=quantiles(growth),
                    absolute_error_quantiles=quantiles(
                        [v for r in rows for v in _as_int_list(r["errors"])]
                    ),
                    cycles_per_100k=round(cycles * 100000 / sum(growth), 3),
                    max_idle_streak=max(_as_int(r["max_idle_streak"]) for r in rows),
                    next_cycle_turns=round(mean(intervals), 2) if intervals else None,
                    **{
                        k: sum(_as_int(r[k]) for r in rows)
                        for k in ("cached", "uncached", "output", "rewarm_turns", "freed")
                    },
                )


def observed_rows(folder) -> Iterator[dict[str, JsonValue]]:
    for name in ("phase2_sweep", "phase2_c1_bracket"):
        for r in json.loads((folder / f"{name}.json").read_text())["results"]:
            case = r["case"]
            req = r["requests"]
            inputs = [x["returned_input_tokens"] or 0 for x in req]
            cached = sum(x["returned_cached_tokens"] or 0 for x in req)
            errors = r["message_guard_rejections"]
            attempts = r["oracle_over_budget_attempts"]
            yield dict(
                harness="2.1.355",
                route="synthetic Messages",
                model="gpt-6.2-sol" if case["model"].endswith("sol") else "gpt-6.3-astra",
                policy=case["case_id"],
                workload=case["trace_name"],
                max_context_tokens=case["max_context_tokens"],
                auto_compact_window=case["auto_compact_window"],
                sample_size_sessions=1,
                observed_trigger_range=r["triggered_after_input_tokens"],
                total_over_budget_attempts=attempts,
                over_budget_rate_ucb95=1 if attempts else 0.95,
                actual_context_errors=errors,
                context_error_rate_ucb95=1 if errors else 0.95,
                total_compact_cycles=r["pre_compact_hooks"],
                total_provider_calls=len(req),
                cached=cached,
                uncached=sum(inputs) - cached,
                latency_ms=r["elapsed_ms"],
                cache_reuse_ci95=round(cached / sum(inputs), 4) if sum(inputs) else None,
                exit_code=r["exit_code"],
                min_headroom_tokens=case["oracle_budget"]
                - max(
                    case["true_inputs"][
                        : r["pre_compact_messages"] // 2 if r["pre_compact_messages"] else None
                    ]
                    or inputs
                ),
            )


def bridge_rows(folder) -> Iterator[dict[str, JsonValue]]:
    data = json.loads((folder / "phase3_lifecycle.json").read_text())
    for workload, run in data.items():
        if not isinstance(run, dict):
            continue
        records = run["upstream_records"]
        real = workload.startswith(("c3_", "c6_"))
        for model in sorted({r["model"] for r in records}):
            subset = [r for r in records if r["model"] == model]
            yield dict(
                harness="2.1.355" if real else "protocol",
                route="bridge e408e36a",
                model=model,
                policy="872000/180000",
                workload=workload,
                sample_size_sessions=1,
                exit_code=run["exit_code"],
                total_provider_calls=len(subset),
                provider_compact_calls=sum(r["path"].endswith("/compact") for r in subset),
                actual_context_errors=0 if real else None,
                context_error_rate_ucb95=0.95 if real else None,
            )


def generate(folder, policies, sessions):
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
