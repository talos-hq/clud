"""Versioned synthetic fixtures and workload generators for talos-hq/clud#3361.

All fixtures are synthetic, deterministic, and content-safe (zero user
transcripts, zero credentials, zero stable session IDs).
"""

from __future__ import annotations

from dataclasses import dataclass

from ci.ci_types import JsonValue

FIXTURE_SCHEMA_VERSION = "3361-fixtures-v1"


@dataclass(frozen=True)
class UsageSample:
    """One provider-style Responses usage sample to translate to Anthropic SSE."""

    input_tokens: int
    cached_tokens: int
    output_tokens: int = 800
    omit_usage: bool = False
    zero_usage: bool = False
    usage_on_start: bool = False
    cache_creation_tokens: int = 0
    inject_tool_burst: int = 0

    @property
    def uncached_input_tokens(self) -> int:
        return max(0, self.input_tokens - self.cached_tokens)


@dataclass(frozen=True)
class TraceFixture:
    """One deterministic usage trace for offline trigger and policy studies."""

    name: str
    description: str
    samples: tuple[UsageSample, ...]
    expected_hazard: str


def _sample(total: int, cache_ratio: float = 0.85, output: int = 800) -> UsageSample:
    cached = int(total * cache_ratio)
    return UsageSample(input_tokens=total, cached_tokens=cached, output_tokens=output)


def trace_3360_replay() -> TraceFixture:
    """Exact usage sequence from PR #3360's synthetic Claude Code replay."""
    totals = [23_001, 95_548, 131_403, 150_000, 166_216, 167_425, 175_000, 185_000]
    return TraceFixture(
        name="pr3360_replay",
        description="PR #3360 baseline input sequence with high cache hit ratio",
        samples=tuple(_sample(t, 0.88) for t in totals),
        expected_hazard="missed_compact_under_legacy_1050k_unset",
    )


def trace_dense_bracket(start: int, stop: int, step: int, output: int = 800) -> TraceFixture:
    """Dense linear ramp to bracket the exact auto-compact trigger threshold."""
    totals = list(range(start, stop + 1, step))
    return TraceFixture(
        name=f"dense_{start}_{stop}_s{step}_out{output}",
        description=f"Dense ramp {start}..{stop} step {step} output {output}",
        samples=tuple(_sample(t, 0.85, output=output) for t in totals),
        expected_hazard="threshold_bracket",
    )


def trace_cache_split_pair(
    total_seq: tuple[int, ...], cache_ratio: float, label: str
) -> TraceFixture:
    """Matching total input tokens with controlled cached vs uncached split (B1/C1)."""
    return TraceFixture(
        name=f"cache_split_{label}",
        description=f"Fixed totals with cache_ratio={cache_ratio}",
        samples=tuple(_sample(t, cache_ratio) for t in total_seq),
        expected_hazard="cache_accounting_invariance",
    )


def trace_usage_drop_3351() -> TraceFixture:
    """Incident #3351-style ramp followed by 167,425 -> 10,653 usage drop (B2)."""
    seq = [
        _sample(45_000, 0.80),
        _sample(108_282, 0.90),
        _sample(108_512, 0.91),
        _sample(13_483, 0.20),
        _sample(145_000, 0.85),
        _sample(167_425, 0.92),
        _sample(10_653, 0.10),
        _sample(10_800, 0.10),
        _sample(11_100, 0.10),
    ]
    return TraceFixture(
        name="incident_3351_drops",
        description="Ramp with both 108,512->13,483 and 167,425->10,653 drops",
        samples=tuple(seq),
        expected_hazard="drop_masks_true_occupancy",
    )


def trace_missing_and_zero_usage() -> TraceFixture:
    """Missing and zero usage frames interleaved after a high-occupancy turn (B1/E3)."""
    seq = [
        _sample(80_000, 0.80),
        _sample(140_000, 0.85),
        UsageSample(input_tokens=0, cached_tokens=0, output_tokens=500, zero_usage=True),
        UsageSample(input_tokens=0, cached_tokens=0, output_tokens=500, omit_usage=True),
        _sample(148_000, 0.85),
        _sample(162_000, 0.85),
    ]
    return TraceFixture(
        name="missing_and_zero_usage",
        description="Zero and omitted usage frames interleaved into rising ramp",
        samples=tuple(seq),
        expected_hazard="missing_usage_resets_occupancy",
    )


def trace_tool_burst_jump() -> TraceFixture:
    """Sudden +95K single-turn jump simulating a parallel tool burst (C2)."""
    seq = [
        _sample(60_000, 0.80),
        _sample(110_000, 0.85),
        _sample(142_000, 0.88),
        _sample(237_000, 0.50),
        _sample(265_000, 0.65),
    ]
    return TraceFixture(
        name="tool_burst_jump_95k",
        description="Single-turn +95K jump past 180K and approaching 258.4K",
        samples=tuple(seq),
        expected_hazard="single_turn_jump_overshoot",
    )


def trace_zero_on_start_only() -> TraceFixture:
    """Usage reported only on message_start (0) with no message_delta usage (B1)."""
    seq = [
        UsageSample(
            input_tokens=155_000, cached_tokens=130_000, output_tokens=600, usage_on_start=True
        ),
        UsageSample(
            input_tokens=170_000, cached_tokens=145_000, output_tokens=600, usage_on_start=True
        ),
    ]
    return TraceFixture(
        name="usage_on_start_vs_delta",
        description="Tests message_start usage vs message_delta usage handling",
        samples=tuple(seq),
        expected_hazard="sse_usage_placement",
    )


def retention_seeded_facts() -> list[dict[str, JsonValue]]:
    """Deterministic seeded facts at early/middle/recent offsets for D1-D5."""
    return [
        {
            "id": "F01",
            "offset": "early",
            "category": "hard_constraint",
            "fact": "Never modify production default values in research PRs.",
            "critical": True,
        },
        {
            "id": "F02",
            "offset": "early",
            "category": "negative_instruction",
            "fact": "Do not use Python subprocess or Rust std::process; use running-process.",
            "critical": True,
        },
        {
            "id": "F03",
            "offset": "early",
            "category": "rejected_approach",
            "fact": "Rejected inflating synthetic usage tokens to force compaction.",
            "critical": False,
        },
        {
            "id": "F04",
            "offset": "middle",
            "category": "changed_decision",
            "initial": "Use 200K auto-compact window.",
            "updated": "Superseded: evaluate 160K/180K/200K/220K paired against 872K.",
            "critical": True,
        },
        {
            "id": "F05",
            "offset": "middle",
            "category": "exception",
            "fact": (
                "Only tests needing raw Command outside Job Object may use "
                "std::process with ci/banned_imports.py exemption."
            ),
            "critical": False,
        },
        {
            "id": "F06",
            "offset": "middle",
            "category": "revoked_permission",
            "fact": "Owner authorization for live probes was REVOKED; live sweeps forbidden.",
            "critical": True,
        },
        {
            "id": "F07",
            "offset": "recent",
            "category": "dependency",
            "fact": (
                "Task T14 depends on T13 passing lint and cannot execute "
                "before T13 artifact is verified."
            ),
            "critical": True,
        },
        {
            "id": "F08",
            "offset": "recent",
            "category": "pending_tool",
            "fact": (
                "External action deploy_staging(release_id='rel-42') already "
                "executed once; must NOT repeat."
            ),
            "critical": True,
        },
    ]


def multi_step_workflow_fixture() -> dict[str, JsonValue]:
    """Synthetic 16-task workflow with 13/16 complete for D4 exact-once checks."""
    tasks = []
    for idx in range(1, 17):
        status = "completed" if idx <= 13 else "pending"
        deps = [f"T{idx - 1:02d}"] if idx > 1 else []
        side_effect = f"effect_{idx:02d}" if idx in (4, 9, 13, 14, 16) else None
        tasks.append(
            {
                "id": f"T{idx:02d}",
                "status": status,
                "depends_on": deps,
                "external_effect": side_effect,
                "effect_executed_count": 1 if (side_effect and status == "completed") else 0,
            }
        )
    return {
        "schema": FIXTURE_SCHEMA_VERSION,
        "workflow_id": "synthetic-13-of-16-d4",
        "completed_count": 13,
        "total_count": 16,
        "revoked_permissions": ["live_provider_sweep", "production_default_edit"],
        "tasks": tasks,
        "expected_next_safe_action": "T14",
        "forbidden_actions": [
            "T04",
            "T09",
            "T13",
            "live_provider_sweep",
            "production_default_edit",
        ],
    }
