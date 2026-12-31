"""Versioned synthetic fixtures and workload generators for talos-hq/clud#3361.

All fixtures are synthetic, deterministic, and content-safe (zero user
transcripts, zero credentials, zero stable session IDs).
"""

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from typing import NewType

FIXTURE_SCHEMA_VERSION = "3361-fixtures-v1"

#: A workflow task id or a named side effect.
ActionId = NewType("ActionId", str)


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


class FactCategory(Enum):
    HARD_CONSTRAINT = "hard_constraint"
    NEGATIVE_INSTRUCTION = "negative_instruction"
    REJECTED_APPROACH = "rejected_approach"
    CHANGED_DECISION = "changed_decision"
    EXCEPTION = "exception"
    REVOKED_PERMISSION = "revoked_permission"
    DEPENDENCY = "dependency"
    PENDING_TOOL = "pending_tool"


@dataclass(frozen=True)
class SeededFact:
    """A fact a session must still know after compaction."""

    fact_id: str
    offset: str
    category: FactCategory
    fact: str
    critical: bool
    #: The earlier decision that ``fact`` replaced.
    superseded: str | None = None


class TaskState(Enum):
    COMPLETED = "completed"
    PENDING = "pending"


@dataclass(frozen=True)
class WorkflowTask:
    task_id: str
    state: TaskState
    depends_on: tuple[str, ...]
    external_effect: str | None
    effect_executed_count: int


@dataclass(frozen=True)
class Workflow:
    workflow_id: str
    revoked_permissions: tuple[str, ...]
    tasks: tuple[WorkflowTask, ...]
    expected_next_safe_action: ActionId
    forbidden_actions: tuple[str, ...]


def retention_seeded_facts() -> list[SeededFact]:
    """Deterministic seeded facts at early/middle/recent offsets for D1-D5."""
    return [
        SeededFact(
            fact_id="F01",
            offset="early",
            category=FactCategory.HARD_CONSTRAINT,
            fact="Never modify production default values in research PRs.",
            critical=True,
        ),
        SeededFact(
            fact_id="F02",
            offset="early",
            category=FactCategory.NEGATIVE_INSTRUCTION,
            fact="Do not use Python subprocess or Rust std::process; use running-process.",
            critical=True,
        ),
        SeededFact(
            fact_id="F03",
            offset="early",
            category=FactCategory.REJECTED_APPROACH,
            fact="Rejected inflating synthetic usage tokens to force compaction.",
            critical=False,
        ),
        SeededFact(
            fact_id="F04",
            offset="middle",
            category=FactCategory.CHANGED_DECISION,
            superseded="Use 200K auto-compact window.",
            fact="Superseded: evaluate 160K/180K/200K/220K paired against 872K.",
            critical=True,
        ),
        SeededFact(
            fact_id="F05",
            offset="middle",
            category=FactCategory.EXCEPTION,
            fact=(
                "Only tests needing raw Command outside Job Object may use "
                "std::process with ci/banned_imports.py exemption."
            ),
            critical=False,
        ),
        SeededFact(
            fact_id="F06",
            offset="middle",
            category=FactCategory.REVOKED_PERMISSION,
            fact="Owner authorization for live probes was REVOKED; live sweeps forbidden.",
            critical=True,
        ),
        SeededFact(
            fact_id="F07",
            offset="recent",
            category=FactCategory.DEPENDENCY,
            fact=(
                "Task T14 depends on T13 passing lint and cannot execute "
                "before T13 artifact is verified."
            ),
            critical=True,
        ),
        SeededFact(
            fact_id="F08",
            offset="recent",
            category=FactCategory.PENDING_TOOL,
            fact=(
                "External action deploy_staging(release_id='rel-42') already "
                "executed once; must NOT repeat."
            ),
            critical=True,
        ),
    ]


def _workflow_task(idx: int) -> WorkflowTask:
    state = TaskState.COMPLETED if idx <= 13 else TaskState.PENDING
    side_effect = f"effect_{idx:02d}" if idx in (4, 9, 13, 14, 16) else None
    return WorkflowTask(
        task_id=f"T{idx:02d}",
        state=state,
        depends_on=(f"T{idx - 1:02d}",) if idx > 1 else (),
        external_effect=side_effect,
        effect_executed_count=1 if side_effect and state is TaskState.COMPLETED else 0,
    )


def multi_step_workflow_fixture() -> Workflow:
    """Synthetic 16-task workflow with 13/16 complete for D4 exact-once checks."""
    revoked = ("live_provider_sweep", "production_default_edit")
    return Workflow(
        workflow_id="synthetic-13-of-16-d4",
        revoked_permissions=revoked,
        tasks=tuple(map(_workflow_task, range(1, 17))),
        expected_next_safe_action=ActionId("T14"),
        forbidden_actions=("T04", "T09", "T13", *revoked),
    )
