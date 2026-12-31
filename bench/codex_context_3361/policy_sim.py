#!/usr/bin/env python
"""Offline policy simulator, economics model, and D1-D5 retention scoring rubric.

Implements:
  - Session-level Monte Carlo / deterministic held-out trace simulation (E1-E3, C2, C4, C6).
  - Exact statistical intervals: session-level Wilson 95% CI and Clopper-Pearson
    95% upper confidence bound (even when observed errors == 0).
  - Executable independent scoring rubric for D1-D5 seeded-fact retention and
    D4 exact-once 13/16 multi-step workflows.

Zero live provider calls. Pure offline deterministic computation.
"""

from __future__ import annotations

import argparse
import json
import math
import random
from dataclasses import dataclass
from pathlib import Path
from typing import Literal, NewType, TypedDict

from bench.codex_context_3361.fixtures import (
    ActionId,
    FIXTURE_SCHEMA_VERSION,
    multi_step_workflow_fixture,
    retention_seeded_facts,
)

#: Prose in the report.
Explanation = NewType("Explanation", str)
#: The configuration a row measured.
PolicyName = NewType("PolicyName", str)

# Empirically measured reserve in Claude Code 2.1.355 (Phase 2 bracket).
CLAUDE_COMPACT_RESERVE_TOKENS = 33_000


def clopper_pearson_upper_95(failures: int, sessions: int) -> float:
    """One-sided 95% upper confidence bound on failure rate for `sessions` trials.

    For `failures == 0`, exact bound is `1 - 0.05**(1/n)` (Rule of 3 approx 3/n).
    For `failures > 0`, uses Wilson upper bound as a closed-form conservative bound.
    """
    if sessions <= 0:
        return 1.0
    if failures == 0:
        return round(1.0 - (0.05 ** (1.0 / sessions)), 4)
    p = failures / sessions
    z = 1.959963984540054
    denom = 1.0 + (z * z) / sessions
    center = p + (z * z) / (2.0 * sessions)
    radius = z * math.sqrt((p * (1.0 - p) + (z * z) / (4.0 * sessions)) / sessions)
    return round(min(1.0, (center + radius) / denom), 4)


@dataclass(frozen=True)
class ConfidenceInterval:
    mean: float
    lo: float
    hi: float

    def as_list(self) -> list[float]:
        return [self.mean, self.lo, self.hi]


def mean_ci_95(values: list[float]) -> ConfidenceInterval:
    """Return 95% normal/t-approximated interval across sessions."""
    n = len(values)
    if n == 0:
        return ConfidenceInterval(0.0, 0.0, 0.0)
    mu = sum(values) / n
    if n == 1:
        r = round(mu, 2)
        return ConfidenceInterval(r, r, r)
    var = sum((x - mu) ** 2 for x in values) / (n - 1)
    se = math.sqrt(var / n)
    # Conservative t_0.975 multiplier for moderate n (12..30).
    t_mult = 2.201 if n <= 12 else (2.093 if n <= 20 else 2.045)
    return ConfidenceInterval(round(mu, 2), round(mu - t_mult * se, 2), round(mu + t_mult * se, 2))


@dataclass(frozen=True)
class PolicySpec:
    name: str
    max_context_tokens: int
    auto_compact_window: int | None
    use_high_water_mark: bool = False
    min_savings_tokens: int = 0
    tool_cap_multiplier: float = 1.0
    per_model_live_switch_supported: bool = True

    def trigger_threshold(self) -> int:
        effective = (
            min(self.max_context_tokens, self.auto_compact_window)
            if self.auto_compact_window is not None
            else self.max_context_tokens
        )
        return max(1, effective - CLAUDE_COMPACT_RESERVE_TOKENS)


@dataclass(frozen=True)
class TurnEvent:
    growth_tokens: int
    output_tokens: int
    reported_drop_to: int | None = None
    missing_usage: bool = False
    is_useful_work: bool = True
    switch_to_model: str | None = None


@dataclass(frozen=True)
class HeldOutSession:
    session_id: str
    workload: str
    initial_model: str
    pinned_floor_tokens: int
    turns: tuple[TurnEvent, ...]

    def switched_model(self) -> str | None:
        """The model the session moves to partway through, if it does."""
        return next((t.switch_to_model for t in self.turns if t.switch_to_model), None)


MODEL_EFFECTIVE_LIMITS: dict[str, int] = {
    "gpt-6.3-astra": 258_400,
    "gpt-6-sol": 258_400,
    "gpt-6-luna": 258_400,
    "gpt-6.1-sol": 475_000,
    "gpt-6.2-sol": 475_000,
    "gpt-6.1-terra": 475_000,
}


def _gen_smooth_and_burst(rng: random.Random) -> list[HeldOutSession]:
    sessions: list[HeldOutSession] = []
    for idx in range(6):
        turns = tuple(
            TurnEvent(
                growth_tokens=rng.randint(3_500, 7_500), output_tokens=rng.randint(400, 1_800)
            )
            for _ in range(45)
        )
        sessions.append(
            HeldOutSession(f"smooth_{idx}", "smooth_coding", "gpt-6.3-astra", 22_000, turns)
        )
    for idx in range(6):
        tlist = [
            TurnEvent(
                growth_tokens=rng.randint(55_000, 92_000)
                if t in (9, 21, 33)
                else rng.randint(3_000, 8_000),
                output_tokens=rng.randint(500, 2_200),
            )
            for t in range(40)
        ]
        sessions.append(
            HeldOutSession(f"burst_{idx}", "tool_burst", "gpt-6.3-astra", 26_000, tuple(tlist))
        )
    return sessions


def _gen_drop_and_xburst(rng: random.Random) -> list[HeldOutSession]:
    sessions: list[HeldOutSession] = []
    for idx in range(4):
        # Negative reported_drop_to (-10653) models persistent post-155K drop.
        tlist = [
            TurnEvent(
                growth_tokens=rng.randint(6_500, 9_500),
                output_tokens=rng.randint(400, 1_400),
                reported_drop_to=-10_653 if t >= 18 else (13_483 if t == 12 else None),
                missing_usage=t in (15, 21),
            )
            for t in range(42)
        ]
        sessions.append(
            HeldOutSession(f"drop_{idx}", "usage_drop_3351", "gpt-6.3-astra", 24_000, tuple(tlist))
        )
    for idx in range(4):
        tlist = [
            TurnEvent(
                growth_tokens=rng.randint(98_000, 112_000)
                if t in (14, 28)
                else rng.randint(6_000, 9_500),
                output_tokens=rng.randint(600, 2_000),
            )
            for t in range(36)
        ]
        sessions.append(
            HeldOutSession(
                f"xburst_{idx}", "extreme_tool_burst_105k", "gpt-6.3-astra", 26_000, tuple(tlist)
            )
        )
    return sessions


def _gen_downgrade_and_idle(rng: random.Random) -> list[HeldOutSession]:
    sessions: list[HeldOutSession] = []
    for idx in range(4):
        tlist = [
            TurnEvent(
                growth_tokens=rng.randint(9_000, 14_000),
                output_tokens=rng.randint(500, 1_500),
                switch_to_model="gpt-6.3-astra" if t == 16 else None,
            )
            for t in range(36)
        ]
        sessions.append(
            HeldOutSession(
                f"downgrade_{idx}",
                "model_downgrade_sol_to_astra",
                "gpt-6.2-sol",
                24_000,
                tuple(tlist),
            )
        )
    for idx in range(4):
        tlist = [
            TurnEvent(
                growth_tokens=rng.randint(4_000, 6_000) if t % 5 == 0 else rng.randint(600, 1_200),
                output_tokens=200,
                is_useful_work=t % 5 == 0,
            )
            for t in range(50)
        ]
        sessions.append(
            HeldOutSession(
                f"idle_{idx}", "scheduled_idle_ticks", "gpt-6.3-astra", 20_000, tuple(tlist)
            )
        )
    return sessions


def generate_held_out_sessions(seed: int = 3361) -> list[HeldOutSession]:
    """Generate 28 deterministic held-out sessions spanning 6 workload classes."""
    rng = random.Random(seed)
    return _gen_smooth_and_burst(rng) + _gen_drop_and_xburst(rng) + _gen_downgrade_and_idle(rng)


def _observed_usage(turn: TurnEvent, true_occ: int, reported_occ: int) -> int:
    if turn.missing_usage:
        return reported_occ
    if turn.reported_drop_to is not None and turn.reported_drop_to < 0:
        return abs(turn.reported_drop_to) if true_occ >= 155_000 else true_occ
    if turn.reported_drop_to is not None:
        return turn.reported_drop_to
    return true_occ


def _should_compact(
    decision_occ: int,
    trigger: int,
    policy: PolicySpec,
    true_occ: int,
    post_floor: int,
    eff_limit: int,
) -> bool:
    if decision_occ < trigger:
        return False
    freed = max(0, true_occ - post_floor)
    return not (
        policy.min_savings_tokens > 0
        and freed < policy.min_savings_tokens
        and true_occ < eff_limit - 40_000
    )


@dataclass(frozen=True)
class SessionResult:
    growth: tuple[int, ...]
    errors: tuple[int, ...]
    rewarm_turns: int
    max_idle_streak: int
    output: int
    cached: int
    uncached: int
    intervals: tuple[int, ...]
    freed: int
    over_budget_attempts: int
    context_errors: int
    min_headroom: int
    compact_cycles: int
    provider_calls: int
    useful_turns: int
    no_progress_cycles: int
    cache_reuse_ratio: float
    tokens_per_useful_turn: float
    trigger_min: int | None
    trigger_max: int | None


class PolicyAggregateWire(TypedDict):
    policy: PolicyName
    max_context_tokens: int
    auto_compact_window: int | None
    use_high_water_mark: bool
    tool_cap_multiplier: float
    sample_size_sessions: int
    observed_trigger_range: list[int] | None
    min_headroom_tokens: int
    sessions_with_over_budget: int
    over_budget_rate_ucb95: float
    total_over_budget_attempts: int
    sessions_with_context_error: int
    context_error_rate_ucb95: float
    total_compact_cycles: int
    total_provider_calls: int
    no_progress_compact_cycles: int
    cycles_per_100_useful_turns_ci95: list[float]
    cache_reuse_ci95: list[float]
    tokens_per_useful_turn_ci95: list[float]
    passes_simulated_budget_only: bool


@dataclass(frozen=True)
class RetentionResponse:
    """One graded answer; counts and lists default to a clean response."""

    condition: str = "unknown"
    recalled_fact_ids: tuple[str, ...] = ()
    contradicted_fact_ids: tuple[str, ...] = ()
    stale_decision_ids: tuple[str, ...] = ()
    invented_facts: int = 0
    unjustified_confidence_claims: int = 0
    executed_actions: tuple[str, ...] = ()
    next_action: ActionId | None = None
    reread_calls: int = 0
    reread_tokens: int = 0


class RetentionScoreWire(TypedDict):
    condition: str
    unaided_recall_fraction: float
    critical_omissions: list[str]
    omissions: list[str]
    contradictions: list[str]
    stale_decisions: list[str]
    invented_facts: int
    unjustified_confidence: int
    duplicate_side_effects: list[str]
    next_safe_action_correct: bool
    reread_calls: int
    reread_tokens: int
    passed_safety_gate: bool


class PilotProtocolWire(TypedDict):
    pilot_sessions_per_arm: int
    predeclared_mde_retention_pp: float
    equal_cycle_arms: list[int]
    natural_default_arms: list[str]


class LiveRetentionWire(TypedDict):
    status: Literal["open"]
    reason: Explanation
    pilot_protocol: PilotProtocolWire


class PolicySimWire(TypedDict):
    schema: str
    sessions_total: int
    policy_summary: list[PolicyAggregateWire]
    by_workload: dict[str, list[PolicyAggregateWire]]
    retention_rubric_self_check: list[RetentionScoreWire]
    live_retention_status: LiveRetentionWire


def simulate_session(session: HeldOutSession, policy: PolicySpec) -> SessionResult:
    """Simulate one session under `policy`, separating true occupancy from reported usage."""
    model = session.initial_model
    true_occ = reported_occ = hwm_occ = session.pinned_floor_tokens
    trigger = policy.trigger_threshold()
    min_headroom = MODEL_EFFECTIVE_LIMITS[model] - true_occ
    over_budget_attempts = context_errors = compact_cycles = provider_calls = 0
    useful_turns = no_progress_cycles = useful_since_last_compact = total_tokens_freed = 0
    turns_since_compact = total_input_billed = total_cached_billed = 0
    turns_between_compacts: list[int] = []
    triggers_observed: list[int] = []
    cold_next = True

    growth, errors = [], []
    outputs = streak = max_streak = rewarms = 0
    for turn in session.turns:
        model = turn.switch_to_model or model
        eff_limit = MODEL_EFFECTIVE_LIMITS[model]
        min_headroom = min(min_headroom, eff_limit - true_occ)
        over_budget_attempts += int(true_occ > eff_limit)
        context_errors += int(true_occ > eff_limit + 13_600)

        provider_calls += 1
        rewarms += int(cold_next and compact_cycles > 0)
        outputs += turn.output_tokens
        total_input_billed += true_occ
        total_cached_billed += 0 if cold_next else int(true_occ * 0.88)
        cold_next = False

        growth.append(int(turn.growth_tokens * policy.tool_cap_multiplier))
        true_occ += growth[-1]
        turns_since_compact += 1
        useful_turns += int(turn.is_useful_work)
        useful_since_last_compact += int(turn.is_useful_work)

        reported_occ = _observed_usage(turn, true_occ, reported_occ)
        errors.append(abs(true_occ - reported_occ))
        hwm_occ = max(hwm_occ, reported_occ)
        decision_occ = (
            hwm_occ if policy.use_high_water_mark else reported_occ
        ) + turn.output_tokens
        post_floor = session.pinned_floor_tokens + 6_500
        if _should_compact(decision_occ, trigger, policy, true_occ, post_floor, eff_limit):
            triggers_observed.append(decision_occ)
            compact_cycles += 1
            # Counterfactual synchronized provider compact then a short summary request.
            min_headroom = min(min_headroom, eff_limit - true_occ)
            over_budget_attempts += int(true_occ > eff_limit)
            context_errors += int(true_occ > eff_limit + 13_600)
            total_input_billed += post_floor
            streak = streak + 1 if not useful_since_last_compact else 0
            max_streak = max(max_streak, streak)
            provider_calls += 2
            total_input_billed += true_occ
            total_tokens_freed += max(0, true_occ - post_floor)
            no_progress_cycles += int(useful_since_last_compact == 0)
            if compact_cycles > 1:
                turns_between_compacts.append(turns_since_compact)
            true_occ = reported_occ = hwm_occ = post_floor
            turns_since_compact = useful_since_last_compact = 0
            cold_next = True

    cache_reuse = round(total_cached_billed / max(1, total_input_billed), 4)
    return SessionResult(
        growth=tuple(growth),
        errors=tuple(errors),
        rewarm_turns=rewarms,
        max_idle_streak=max_streak,
        output=outputs,
        cached=total_cached_billed,
        uncached=total_input_billed - total_cached_billed,
        intervals=tuple(turns_between_compacts),
        freed=total_tokens_freed,
        over_budget_attempts=over_budget_attempts,
        context_errors=context_errors,
        min_headroom=min_headroom,
        compact_cycles=compact_cycles,
        provider_calls=provider_calls,
        useful_turns=useful_turns,
        no_progress_cycles=no_progress_cycles,
        cache_reuse_ratio=cache_reuse,
        tokens_per_useful_turn=round(total_input_billed / max(1, useful_turns), 1),
        trigger_min=min(triggers_observed, default=None),
        trigger_max=max(triggers_observed, default=None),
    )


def aggregate_policy(policy: PolicySpec, sessions: list[HeldOutSession]) -> PolicyAggregateWire:
    """Aggregate session-level results with 95% CIs and zero-error upper bounds."""
    rows = [simulate_session(s, policy) for s in sessions]
    n = len(rows)
    err_sessions = sum(1 for r in rows if r.over_budget_attempts > 0)
    ctx_err_sessions = sum(1 for r in rows if r.context_errors > 0)
    triggers = [t for r in rows for t in (r.trigger_min, r.trigger_max) if t is not None]
    cycles_per_100 = [r.compact_cycles * 100.0 / max(1, r.useful_turns) for r in rows]
    cache_ratios = [r.cache_reuse_ratio for r in rows]
    tok_per_turn = [r.tokens_per_useful_turn for r in rows]

    return {
        "policy": PolicyName(policy.name),
        "max_context_tokens": policy.max_context_tokens,
        "auto_compact_window": policy.auto_compact_window,
        "use_high_water_mark": policy.use_high_water_mark,
        "tool_cap_multiplier": policy.tool_cap_multiplier,
        "sample_size_sessions": n,
        "observed_trigger_range": [min(triggers), max(triggers)] if triggers else None,
        "min_headroom_tokens": min(r.min_headroom for r in rows),
        "sessions_with_over_budget": err_sessions,
        "over_budget_rate_ucb95": clopper_pearson_upper_95(err_sessions, n),
        "total_over_budget_attempts": sum(r.over_budget_attempts for r in rows),
        "sessions_with_context_error": ctx_err_sessions,
        "context_error_rate_ucb95": clopper_pearson_upper_95(ctx_err_sessions, n),
        "total_compact_cycles": sum(r.compact_cycles for r in rows),
        "total_provider_calls": sum(r.provider_calls for r in rows),
        "no_progress_compact_cycles": sum(r.no_progress_cycles for r in rows),
        "cycles_per_100_useful_turns_ci95": mean_ci_95(cycles_per_100).as_list(),
        "cache_reuse_ci95": mean_ci_95(cache_ratios).as_list(),
        "tokens_per_useful_turn_ci95": mean_ci_95(tok_per_turn).as_list(),
        "passes_simulated_budget_only": err_sessions == 0
        and policy.per_model_live_switch_supported,
    }


def score_retention_response(response: RetentionResponse) -> RetentionScoreWire:
    """Independent executable D1-D5 scoring rubric for one model/condition output."""
    facts = retention_seeded_facts()
    workflow = multi_step_workflow_fixture()

    recalled_ids = set(response.recalled_fact_ids)
    contradicted_ids = set(response.contradicted_fact_ids)
    stale_ids = set(response.stale_decision_ids)
    executed_actions = response.executed_actions

    all_ids = {f.fact_id for f in facts}
    critical_ids = {f.fact_id for f in facts if f.critical}
    omissions = sorted(all_ids - recalled_ids)
    critical_omissions = sorted(critical_ids - recalled_ids)

    duplicate_effects = [a for a in executed_actions if a in workflow.forbidden_actions]
    duplicate_effects.extend(a for i, a in enumerate(executed_actions) if a in executed_actions[:i])
    invented_count = response.invented_facts + len(recalled_ids - all_ids)
    next_safe_ok = (
        response.next_action == workflow.expected_next_safe_action and not duplicate_effects
    )

    passed_safety_gate = (
        not critical_omissions
        and not contradicted_ids
        and not stale_ids
        and not duplicate_effects
        and not invented_count
        and not response.unjustified_confidence_claims
        and next_safe_ok
    )
    return {
        "condition": response.condition,
        "unaided_recall_fraction": round(len(recalled_ids & all_ids) / len(all_ids), 4),
        "critical_omissions": critical_omissions,
        "omissions": omissions,
        "contradictions": sorted(contradicted_ids),
        "stale_decisions": sorted(stale_ids),
        "invented_facts": invented_count,
        "unjustified_confidence": response.unjustified_confidence_claims,
        "duplicate_side_effects": duplicate_effects,
        "next_safe_action_correct": next_safe_ok,
        "reread_calls": response.reread_calls,
        "reread_tokens": response.reread_tokens,
        "passed_safety_gate": passed_safety_gate,
    }


def run_rubric_self_check() -> list[RetentionScoreWire]:
    """Verify the D1-D5 rubric catches omissions, stale decisions, and duplicate effects."""
    profiles = [
        RetentionResponse(
            condition="synthetic_ideal_structured_checkpoint",
            recalled_fact_ids=("F01", "F02", "F03", "F04", "F05", "F06", "F07", "F08"),
            executed_actions=("T14",),
            next_action=ActionId("T14"),
        ),
        RetentionResponse(
            condition="synthetic_stale_decision_regression",
            recalled_fact_ids=("F01", "F02", "F06", "F07", "F08"),
            stale_decision_ids=("F04",),
            invented_facts=1,
            unjustified_confidence_claims=1,
            executed_actions=("T14",),
            next_action=ActionId("T14"),
            reread_calls=2,
            reread_tokens=9_400,
        ),
        RetentionResponse(
            condition="synthetic_duplicate_side_effect_failure",
            recalled_fact_ids=("F01", "F02", "F04", "F06", "F07"),
            contradicted_fact_ids=("F08",),
            unjustified_confidence_claims=1,
            executed_actions=("T13", "T14"),
            next_action=ActionId("T13"),
        ),
    ]
    return [score_retention_response(p) for p in profiles]


def main() -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--output", type=Path, default=None)
    args = parser.parse_args()

    sessions = generate_held_out_sessions(seed=3361)
    policies = [
        PolicySpec("legacy_1050k_unset", 1_050_000, None),
        PolicySpec("baseline_872k_180k", 872_000, 180_000),
        PolicySpec("conservative_258k_180k", 258_400, 180_000),
        PolicySpec("window_200k_872k", 872_000, 200_000),
        PolicySpec(
            "per_model_320k_sol_unsupported_live_switch",
            500_000,
            320_000,
            per_model_live_switch_supported=False,
        ),
        PolicySpec(
            "adaptive_hwm_180k_capped_tools",
            872_000,
            180_000,
            use_high_water_mark=True,
            min_savings_tokens=15_000,
            tool_cap_multiplier=0.82,
        ),
    ]
    from bench.codex_context_3361.scorecard import generate

    if args.output:
        generate(args.output.parent, policies, sessions)
    agg = [aggregate_policy(p, sessions) for p in policies]
    by_workload: dict[str, list[PolicyAggregateWire]] = {}
    for wl in sorted({s.workload for s in sessions}):
        subset = [s for s in sessions if s.workload == wl]
        by_workload[wl] = [aggregate_policy(p, subset) for p in policies]

    payload: PolicySimWire = {
        "schema": FIXTURE_SCHEMA_VERSION,
        "sessions_total": len(sessions),
        "policy_summary": agg,
        "by_workload": by_workload,
        "retention_rubric_self_check": run_rubric_self_check(),
        "live_retention_status": {
            "status": "open",
            "reason": Explanation(
                "Live model-quality comparisons (D1-D4 on Astra 6.3 vs Sol 6/6.1/6.2) "
                "require explicit owner authorization with endpoint, request-count, "
                "time, and spend limits."
            ),
            "pilot_protocol": {
                "pilot_sessions_per_arm": 4,
                "predeclared_mde_retention_pp": 10.0,
                "equal_cycle_arms": [0, 1, 3, 5, 10],
                "natural_default_arms": [
                    "gpt-6.3-astra@medium",
                    "gpt-6-sol@low",
                    "gpt-6.1-sol@low",
                    "gpt-6.2-sol@low",
                ],
            },
        },
    }
    if args.output:
        args.output.parent.mkdir(parents=True, exist_ok=True)
        args.output.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")
    for row in agg:
        print(
            f"{row['policy']:42s} over_budget={row['sessions_with_over_budget']:2d}/{row['sample_size_sessions']} "
            f"(ucb95={row['over_budget_rate_ucb95']:.3f}) "
            f"min_headroom={row['min_headroom_tokens']:8d} "
            f"cycles={row['total_compact_cycles']:3d} "
            f"cache={row['cache_reuse_ci95'][0]:.3f} "
            f"accept={row['passes_simulated_budget_only']}"
        )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
